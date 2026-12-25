use std::{ops::Range, sync::LazyLock};

use regex::Regex;
use serde::Serialize;
use zeroize::Zeroize;

pub const SECRET: &str = "[SECRET]";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RuleSource {
    RegexSecret,
    EntropySecret,
    EntityPerson,
    EntityProject,
}

impl RuleSource {
    pub fn is_secret(self) -> bool {
        matches!(self, Self::RegexSecret | Self::EntropySecret)
    }
}

/// Byte offsets refer to the original UTF-8 session. Keep this record local.
#[derive(Serialize)]
pub struct PrivacyDiff {
    pub start_byte: usize,
    pub end_byte: usize,
    pub original_span: String,
    pub masked_token: String,
    pub rule_source: RuleSource,
}

impl Drop for PrivacyDiff {
    fn drop(&mut self) {
        self.original_span.zeroize();
    }
}

pub struct Scrubbed {
    pub text: String,
    pub diff: Vec<PrivacyDiff>,
}

#[derive(Clone)]
pub(crate) struct Hit {
    pub(crate) range: Range<usize>,
    pub(crate) token: String,
    pub(crate) rule: RuleSource,
}

static CREDENTIALS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?s)-----BEGIN (?:[A-Z0-9]+[ -])*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END (?:[A-Z0-9]+[ -])*PRIVATE KEY(?: BLOCK)?-----|\z)",
        r"(?-u:\b)(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}(?-u:\b)",
        r"(?i)(?-u:\b)(?:bearer|basic)[ \t]+[a-z0-9~+/_-]+(?:\.[a-z0-9~+/_-]*)*=*",
        r"[A-Za-z][A-Za-z0-9+.-]*://[^\s/@:]*:[^\s/@]+@[^\s]+",
        r"(?-u:\b)eyJ[A-Za-z0-9_-]*(?:\.[A-Za-z0-9_-]+)\.[A-Za-z0-9_-]*|(?-u:\b)eyJ[A-Za-z0-9_-]{12,}",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("valid credential pattern"))
    .collect()
});

static PREFIXED_API_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[^A-Za-z0-9])(sk-[A-Za-z0-9_-]{4,}|gh[pousr]_[A-Za-z0-9_]{4,}|xox[baprs]-[A-Za-z0-9_-]{4,})",
    )
    .expect("valid prefixed API key pattern")
});

static PHONE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\+?86[ -]?)?1[3-9][0-9][ -]?[0-9]{4}[ -]?[0-9]{4}").unwrap());
static NATIONAL_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[1-9][0-9]{5}(?:18|19|20)[0-9]{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12][0-9]|3[01])[0-9]{3}[0-9Xx]").unwrap()
});
static CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9]{4}(?:[ -][0-9]{4}){2,3}(?:[ -][0-9]{1,4})?|[0-9]{13,19}").unwrap()
});
static ENTROPY_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[-A-Za-z0-9_+/]{20,}={0,2}").unwrap());
static STRONG_PASSWORD_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9!@#$%^&*()\-_=+\[\]{}|;:,.<>?/~]{16,}").unwrap());
static UUID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$").unwrap());
static ISO_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)?$",
    )
    .unwrap()
});

pub fn scrub(input: &str) -> Scrubbed {
    apply(input, secret_hits(input))
}

pub(crate) fn secret_hits(input: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut offset = 0;
    let gaps = crate::vault::TOKEN
        .find_iter(input)
        .map(|token| (token.start(), token.end()));
    for (end, next_offset) in gaps.chain(std::iter::once((input.len(), input.len()))) {
        if offset < end {
            collect_secret_hits(&input[offset..end], offset, &mut hits);
        }
        offset = next_offset;
    }
    hits
}

fn collect_secret_hits(input: &str, base: usize, hits: &mut Vec<Hit>) {
    let shift = |range: Range<usize>| (range.start + base)..(range.end + base);
    for regex in CREDENTIALS.iter() {
        for found in regex.find_iter(input) {
            hits.push(Hit {
                range: shift(found.range()),
                token: SECRET.to_owned(),
                rule: RuleSource::RegexSecret,
            });
        }
    }
    for cap in PREFIXED_API_KEY.captures_iter(input) {
        if let Some(secret_match) = cap.get(1) {
            hits.push(Hit {
                range: shift(secret_match.range()),
                token: SECRET.to_owned(),
                rule: RuleSource::RegexSecret,
            });
        }
    }
    for (regex, card) in [(&*PHONE, false), (&*NATIONAL_ID, false), (&*CARD, true)] {
        for found in regex.find_iter(input) {
            let range = found.range();
            let bytes = input.as_bytes();
            if range
                .start
                .checked_sub(1)
                .is_some_and(|i| bytes[i].is_ascii_digit())
                || bytes.get(range.end).is_some_and(u8::is_ascii_digit)
            {
                continue;
            }
            if !card || looks_like_card(found.as_str()) {
                hits.push(Hit {
                    range: shift(range),
                    token: SECRET.to_owned(),
                    rule: RuleSource::RegexSecret,
                });
            }
        }
    }
    for found in ENTROPY_TOKEN.find_iter(input) {
        let range = shift(found.range());
        let overlaps_regex_secret = hits.iter().any(|existing| {
            existing.rule == RuleSource::RegexSecret
                && existing.range.start < range.end
                && range.start < existing.range.end
        });
        if !overlaps_regex_secret && looks_random(found.as_str()) {
            hits.push(Hit {
                range,
                token: SECRET.to_owned(),
                rule: RuleSource::EntropySecret,
            });
        }
    }
    for found in STRONG_PASSWORD_TOKEN.find_iter(input) {
        let range = shift(found.range());
        let overlaps_regex_secret = hits.iter().any(|existing| {
            existing.rule == RuleSource::RegexSecret
                && existing.range.start < range.end
                && range.start < existing.range.end
        });
        if !overlaps_regex_secret && looks_like_strong_secret(found.as_str()) {
            hits.push(Hit {
                range,
                token: SECRET.to_owned(),
                rule: RuleSource::EntropySecret,
            });
        }
    }
}

fn looks_like_card(candidate: &str) -> bool {
    let digits: Vec<_> = candidate.bytes().filter(u8::is_ascii_digit).collect();
    match digits.len() {
        16..=19 => true,
        13..=15 => {
            let sum: u32 = digits
                .iter()
                .rev()
                .enumerate()
                .map(|(index, byte)| {
                    let digit = u32::from(byte - b'0');
                    let value = if index % 2 == 0 { digit } else { digit * 2 };
                    value / 10 + value % 10
                })
                .sum();
            sum.is_multiple_of(10)
        }
        _ => false,
    }
}

fn looks_random(token: &str) -> bool {
    let trimmed = token.trim_matches(['-', '/', '=']);
    if trimmed.len() < 20 || UUID.is_match(trimmed) {
        return false;
    }
    let digits = trimmed.bytes().filter(u8::is_ascii_digit).count();
    let upper = trimmed.bytes().filter(u8::is_ascii_uppercase).count();
    let lower = trimmed.bytes().filter(u8::is_ascii_lowercase).count();
    let entropy = shannon_entropy(trimmed);
    if trimmed.len() >= 32 && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return entropy >= 3.4;
    }
    if entropy < 4.1 {
        return false;
    }
    if lower == trimmed.len() && lower >= 24 {
        // Captures alphabet-only random keys while leaving ordinary long words alone.
        return trimmed
            .as_bytes()
            .windows(6)
            .any(|run| run.iter().all(|byte| !b"aeiouy".contains(byte)));
    }

    // Natural words and identifier segments rarely have this much case/digit mixing.
    let segments: Vec<_> = trimmed.split(['_', '-', '/']).collect();
    if segments.len() > 1
        && segments.iter().all(|part| {
            part.len() >= 2
                && (part.bytes().all(|byte| byte.is_ascii_lowercase())
                    || part.bytes().all(|byte| byte.is_ascii_uppercase()))
        })
    {
        return false;
    }
    let case_switches = trimmed
        .as_bytes()
        .windows(2)
        .filter(|pair| {
            (pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
                || (pair[0].is_ascii_uppercase() && pair[1].is_ascii_lowercase())
        })
        .count();
    let interior_digits = trimmed
        .trim_end_matches(|character: char| character.is_ascii_digit())
        .bytes()
        .filter(u8::is_ascii_digit)
        .count();
    (digits >= 4 && interior_digits >= 2) || (upper >= 5 && lower >= 5 && case_switches >= 8)
}

fn looks_like_strong_secret(token: &str) -> bool {
    const SYMBOLS: &[u8] = b"!@#$%^&*()-_=+[]{}|;:,.<>?/~";
    if token.len() < 16 || UUID.is_match(token) || ISO_TIMESTAMP.is_match(token) {
        return false;
    }
    if looks_like_url_path_or_structured(token) {
        return false;
    }
    let has_upper = token.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = token.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_symbol = token.bytes().any(|b| SYMBOLS.contains(&b));
    if !has_symbol {
        return false;
    }
    let classes =
        u8::from(has_upper) + u8::from(has_lower) + u8::from(has_digit) + u8::from(has_symbol);
    classes >= 3 && shannon_entropy(token) >= 3.6
}

fn looks_like_url_path_or_structured(token: &str) -> bool {
    let bytes = token.as_bytes();
    // Plain URLs (credentialed URIs are already caught by CREDENTIALS).
    if token.contains("://") || token.starts_with("www.") {
        return true;
    }
    // File paths (Unix, relative, home, Windows forward-slash drive, multi-segment).
    if token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("../")
        || token.starts_with("~/")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/')
        || token.matches('/').count() >= 2
        || (token.contains('/')
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b)))
    {
        return true;
    }
    // JSON / code punctuation and structured identifiers.
    let json_core = token
        .trim_start_matches([':', ','])
        .trim_end_matches([',', ';']);
    if ((json_core.starts_with('{') || json_core.starts_with('['))
        && (json_core.ends_with('}') || json_core.ends_with(']')))
        || ["::", "->", "=>", "\":", "\",", ",{", "},", "[{", "}]"]
            .iter()
            .any(|marker| token.contains(marker))
        || (token.matches(',').count() >= 2
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"{}[]:,._-".contains(&b)))
    {
        return true;
    }
    if token.ends_with(')')
        && let Some((callee, _)) = token.split_once('(')
        && !callee.is_empty()
        && callee
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return true;
    }
    if token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-.+/".contains(&b))
    {
        let segments: Vec<_> = token.split(['_', '-', '.', '/']).collect();
        if segments.len() > 1
            && segments.iter().all(|part| {
                !part.is_empty()
                    && (part.bytes().all(|b| b.is_ascii_alphabetic())
                        || part.bytes().all(|b| b.is_ascii_digit())
                        || is_structured_alnum_tag(part))
            })
        {
            return true;
        }
    }
    false
}

fn is_structured_alnum_tag(part: &str) -> bool {
    if part.len() > 10 {
        return false;
    }
    // Common version/platform/release tags such as v0, rc1, x64, 24H2, Windows11.
    let bytes = part.as_bytes();
    let transitions = bytes
        .windows(2)
        .filter(|pair| pair[0].is_ascii_digit() != pair[1].is_ascii_digit())
        .count();
    (transitions == 1 && bytes[0].is_ascii_alphabetic()) || (transitions <= 2 && part.len() <= 6)
}

fn shannon_entropy(token: &str) -> f64 {
    let mut counts = [0usize; 256];
    for byte in token.bytes() {
        counts[usize::from(byte)] += 1;
    }
    let length = token.len() as f64;
    counts
        .into_iter()
        .filter(|&count| count != 0)
        .map(|count| {
            let probability = count as f64 / length;
            -probability * probability.log2()
        })
        .sum()
}

pub(crate) fn apply(input: &str, mut hits: Vec<Hit>) -> Scrubbed {
    hits.sort_unstable_by_key(|hit| (hit.range.start, std::cmp::Reverse(hit.range.end)));
    let mut merged: Vec<Hit> = Vec::new();
    for hit in hits {
        if let Some(previous) = merged
            .last_mut()
            .filter(|last| hit.range.start < last.range.end)
        {
            // Entity matching already chose non-overlapping longest matches. Any
            // intersection here contains a secret, so suppress the entire union.
            previous.range.end = previous.range.end.max(hit.range.end);
            if hit.rule == RuleSource::RegexSecret || !previous.rule.is_secret() {
                previous.rule = hit.rule;
            }
            previous.token = SECRET.to_owned();
        } else {
            merged.push(hit);
        }
    }

    let mut text = String::with_capacity(input.len());
    let mut diff = Vec::with_capacity(merged.len());
    let mut cursor = 0;
    for hit in merged {
        text.push_str(&input[cursor..hit.range.start]);
        text.push_str(&hit.token);
        diff.push(PrivacyDiff {
            start_byte: hit.range.start,
            end_byte: hit.range.end,
            original_span: input[hit.range.clone()].to_owned(),
            masked_token: hit.token,
            rule_source: hit.rule,
        });
        cursor = hit.range.end;
    }
    text.push_str(&input[cursor..]);
    Scrubbed { text, diff }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_credentials_and_mainland_identifiers_with_byte_offsets() {
        for value in [
            "sk-fakeAnExample-57x",
            "ghp_fakeGitHubPersonalToken",
            "gho_fakeGitHubOAuthToken",
            "xoxb-12345-0123456-example",
            "AKIAIOSFODNN7EXAMPLE",
            "ASIA1234567890ABCDEF",
            "Bearer opaque.test_987",
            "Basic dXNlcjpwYXNz",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJmYWtlIn0.fakeSignature123",
            "postgres://appuser:s3cr3tP4ss@db.example.com:5432/prod",
            "redis://:topsecret@127.0.0.1:6379/0",
            "-----BEGIN OPENSSH PRIVATE KEY-----\r\nYWJjMTIz\r\n-----END OPENSSH PRIVATE KEY-----",
            "-----BEGIN EC PRIVATE KEY-----\ntruncated-private-material",
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG\nabc123\n-----END PGP PRIVATE KEY BLOCK-----",
            "13800138000",
            "+86 138-0013-8000",
            "11010519491231002X",
            "4111111111111111",
            "6222 0212 3456 7890 123",
            "4111-1111-1111-1111",
        ] {
            let input = format!("值：{value}");
            let result = scrub(&input);
            assert_eq!(result.text, "值：[SECRET]", "{value}");
            assert_eq!(result.diff.len(), 1);
            let hit = &result.diff[0];
            assert_eq!(hit.original_span, value);
            assert_eq!(&input[hit.start_byte..hit.end_byte], value);
            assert_eq!(hit.masked_token, SECRET);
            assert_eq!(hit.rule_source, RuleSource::RegexSecret);
        }
    }

    #[test]
    fn scrubs_prefix_adjacent_api_keys_while_preserving_delimiters() {
        for (input, expected, original) in [
            ("my_sk-1234567890", "my_[SECRET]", "sk-1234567890"),
            ("env_ghp_xxxx1234", "env_[SECRET]", "ghp_xxxx1234"),
            ("bot_xoxb-xxxx-1234", "bot_[SECRET]", "xoxb-xxxx-1234"),
            ("token=sk-abcd1234", "token=[SECRET]", "sk-abcd1234"),
            (
                "sk-abcd1234,sk-efgh5678",
                "[SECRET],[SECRET]",
                "sk-abcd1234",
            ),
        ] {
            let result = scrub(input);
            assert_eq!(result.text, expected, "{input}");
            assert_eq!(result.diff[0].original_span, original);
            assert_eq!(result.diff[0].rule_source, RuleSource::RegexSecret);
        }
        assert_eq!(scrub("task-12345678").text, "task-12345678");
    }

    #[test]
    fn scrubs_strong_mixed_symbol_passwords_and_spares_urls_paths_and_json() {
        let secret = "P@ssw0rd!9xK#2mQ$7v";
        let scrubbed = scrub(&format!("密码：{secret}，请妥善保存"));
        assert_eq!(scrubbed.text, "密码：[SECRET]，请妥善保存");
        assert_eq!(scrubbed.diff.len(), 1);
        assert_eq!(scrubbed.diff[0].original_span, secret);
        assert_eq!(scrubbed.diff[0].rule_source, RuleSource::EntropySecret);

        let spared = [
            "https://example.com/v1/chat/completions?model=qwen&limit=20",
            "http://127.0.0.1:11434/api/tags",
            "/usr/local/lib/python3.11/site-packages",
            "poc/privacy-gateway/src/scrubber.rs",
            "C:/Users/Alice/Documents/Report_2026.md",
            r#"{"perspective":"daily","main_work":["ok"],"nums":[123,456,789,true,false]}"#,
            "2026-12-10T02:13:41.123Z",
            "Vec::with_capacity(16)",
            "550e8400-e29b-41d4-a716-446655440000",
            "Typeriary_v0.2.1-rc1.zip",
            "Windows11_24H2_x64.iso",
            "[PROJ_1]-hotfix2",
            "[PROJ_1](phase2)",
            "[P1]:release_2",
        ];
        for text in spared {
            let result = scrub(text);
            assert_eq!(result.text, text, "should not scrub: {text}");
            assert!(result.diff.is_empty(), "unexpected diff for: {text}");
        }
    }

    #[test]
    fn shannon_entropy_masks_random_strings_and_spares_normal_text() {
        let normal = "internationalization Characteristically parseUtf8ConfigurationV2 \
            parse_application_configuration_value saveWeeklyCompilationReport HandoffCompilationDate2026 \
            550e8400-e29b-41d4-a716-446655440000 2026-12-04 中文普通句子保留";
        let random = "G7xkP9mQ4wVba6L3YtS2RfJ8";
        let hex = "7b4d12afed3580e9c2b3a1d6708fc49e";
        let alphabet = "frxdqzmkbpvnctsjhwglioaeu";
        let input = format!("{normal} 凭据{random}，{hex}，{alphabet}。");
        let result = scrub(&input);
        assert_eq!(
            result.text,
            format!("{normal} 凭据[SECRET]，[SECRET]，[SECRET]。")
        );
        assert_eq!(result.diff.len(), 3);
        assert!(
            result
                .diff
                .iter()
                .all(|hit| hit.rule_source == RuleSource::EntropySecret)
        );
        assert!((shannon_entropy("abcd") - 2.0).abs() < f64::EPSILON);
        assert_eq!(shannon_entropy("aaaa"), 0.0);
    }
}
