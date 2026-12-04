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
        r"(?s)-----BEGIN (?:[A-Z0-9]+[ -])*PRIVATE KEY-----.*?(?:-----END (?:[A-Z0-9]+[ -])*PRIVATE KEY-----|\z)",
        r"(?-u:\b)(?:sk-[A-Za-z0-9_-]{4,}|gh[pousr]_[A-Za-z0-9_]{4,}|xox[baprs]-[A-Za-z0-9_-]{4,})",
        r"(?i)(?-u:\b)bearer[ \t]+[a-z0-9~+/_-]+(?:\.[a-z0-9~+/_-]*)*=*",
        r"(?-u:\b)eyJ[A-Za-z0-9_-]*(?:\.[A-Za-z0-9_-]+)\.[A-Za-z0-9_-]*|(?-u:\b)eyJ[A-Za-z0-9_-]{12,}",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("valid credential pattern"))
    .collect()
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
static UUID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$").unwrap());

pub fn scrub(input: &str) -> Scrubbed {
    apply(input, secret_hits(input))
}

pub(crate) fn secret_hits(input: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut secret = |range, rule| {
        hits.push(Hit {
            range,
            token: SECRET.to_owned(),
            rule,
        });
    };
    for regex in CREDENTIALS.iter() {
        for found in regex.find_iter(input) {
            secret(found.range(), RuleSource::RegexSecret);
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
                secret(range, RuleSource::RegexSecret);
            }
        }
    }
    for found in ENTROPY_TOKEN.find_iter(input) {
        if looks_random(found.as_str()) {
            secret(found.range(), RuleSource::EntropySecret);
        }
    }
    hits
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
            "Bearer opaque.test_987",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJmYWtlIn0.fakeSignature123",
            "-----BEGIN OPENSSH PRIVATE KEY-----\r\nYWJjMTIz\r\n-----END OPENSSH PRIVATE KEY-----",
            "-----BEGIN EC PRIVATE KEY-----\ntruncated-private-material",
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
