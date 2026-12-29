use std::fmt;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{compiler::PreparedCompilation, ingest::CapturedCommit};

pub const DEFAULT_EFFECTIVE_CTX_TOKENS: usize = 32_768;
pub const DEFAULT_OUTPUT_RESERVE_TOKENS: usize = 4_096;
pub const DEFAULT_THINKING_OUTPUT_RESERVE_TOKENS: usize = 8_192;
pub const DEFAULT_LARGE_THINKING_OUTPUT_RESERVE_TOKENS: usize = 16_384;
pub const DEFAULT_SAFETY_MARGIN_TOKENS: usize = 1_024;
pub const MIN_CONSERVATIVE_CTX_TOKENS: usize = 4_096;
pub const CHAT_TEMPLATE_OVERHEAD_TOKENS: usize = 256;
pub const SYSTEM_PROMPT_RESERVE_TOKENS: usize = 512;
pub const PER_SESSION_FRAMING_TOKENS: usize = 16;
pub const MAX_RAW_READ_BYTES: usize = 8 * 1024 * 1024;
pub const PROMPT_VERSION_PHASE1: &str = "compile-v1";
pub const PROMPT_VERSION_PHASE2: &str = "compile-v2";

/// Actual-slot token budget computed per RFC-001 §7.1:
/// `allowed_input_tokens = effective_ctx_tokens - output_reserve_tokens - safety_margin_tokens`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TokenBudget {
    pub effective_ctx_tokens: usize,
    pub output_reserve_tokens: usize,
    pub safety_margin_tokens: usize,
}

impl Default for TokenBudget {
    fn default() -> Self {
        Self::conservative_default()
    }
}

impl TokenBudget {
    pub const fn new(
        effective_ctx_tokens: usize,
        output_reserve_tokens: usize,
        safety_margin_tokens: usize,
    ) -> Self {
        Self {
            effective_ctx_tokens,
            output_reserve_tokens,
            safety_margin_tokens,
        }
    }

    pub const fn conservative_default() -> Self {
        Self {
            effective_ctx_tokens: DEFAULT_EFFECTIVE_CTX_TOKENS,
            output_reserve_tokens: DEFAULT_OUTPUT_RESERVE_TOKENS,
            safety_margin_tokens: DEFAULT_SAFETY_MARGIN_TOKENS,
        }
    }

    /// Derives a conservative budget from the actual running slot's context window.
    /// Zero falls back to `MIN_CONSERVATIVE_CTX_TOKENS` (4K).
    pub fn for_context(ctx_tokens: usize, thinking_enabled: bool) -> Self {
        let effective = if ctx_tokens == 0 {
            MIN_CONSERVATIVE_CTX_TOKENS
        } else {
            ctx_tokens
        };
        let (output_reserve, safety_margin) = if effective >= 65_536 {
            (
                if thinking_enabled {
                    DEFAULT_LARGE_THINKING_OUTPUT_RESERVE_TOKENS
                } else {
                    DEFAULT_OUTPUT_RESERVE_TOKENS
                },
                DEFAULT_SAFETY_MARGIN_TOKENS,
            )
        } else if effective >= 32_768 {
            (
                if thinking_enabled {
                    DEFAULT_THINKING_OUTPUT_RESERVE_TOKENS
                } else {
                    DEFAULT_OUTPUT_RESERVE_TOKENS
                },
                DEFAULT_SAFETY_MARGIN_TOKENS,
            )
        } else if effective >= 16_384 {
            (if thinking_enabled { 4_096 } else { 2_048 }, 512)
        } else if effective >= 8_192 {
            (if thinking_enabled { 3_072 } else { 1_536 }, 512)
        } else if effective >= 4_096 {
            (if thinking_enabled { 1_536 } else { 1_024 }, 256)
        } else {
            (effective / 4, effective / 8)
        };
        Self {
            effective_ctx_tokens: effective,
            output_reserve_tokens: output_reserve,
            safety_margin_tokens: safety_margin,
        }
    }

    pub fn allowed_input_tokens(&self) -> usize {
        self.effective_ctx_tokens
            .saturating_sub(self.output_reserve_tokens)
            .saturating_sub(self.safety_margin_tokens)
    }
}

/// Structured Phase 1 budget rejection error per RFC-001 §7.1.
/// Phase 1 never silently truncates early commits and never bypasses the hard cap
/// even for a single oversized commit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CompileBudgetExceeded {
    pub effective_ctx: usize,
    pub allowed_input_tokens: usize,
    pub required_tokens: usize,
    pub suggested_since_ms: Option<u64>,
    pub suggested_until_ms: Option<u64>,
    pub reason: String,
}

impl fmt::Display for CompileBudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "compilation input exceeds context budget ({}): required {} tokens, allowed {} tokens (effective ctx {})",
            self.reason, self.required_tokens, self.allowed_input_tokens, self.effective_ctx
        )?;
        if let (Some(since), Some(until)) = (self.suggested_since_ms, self.suggested_until_ms) {
            write!(f, "; suggested range {since}..={until}")?;
        }
        Ok(())
    }
}

impl std::error::Error for CompileBudgetExceeded {}

/// Returns `true` if `s` starts with a Typeriary pseudonym/secret placeholder like
/// `[P1]`, `[PROJ_12]`, `[ORG_1]`, `[EMAIL_1]`, `[PHONE_1]`, `[ADDR_1]`, or `[SECRET]`.
/// Returns the byte length of the matched placeholder including both brackets.
pub(crate) fn match_placeholder_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix('[')?;
    let end = rest.find(']')?;
    let inner = &rest[..end];
    if inner.is_empty() || inner.len() > 24 {
        return None;
    }
    let valid = inner
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    let looks_like_token = inner == "SECRET"
        || inner.starts_with("P")
        || inner.starts_with("PROJ_")
        || inner.starts_with("ORG_")
        || inner.starts_with("EMAIL_")
        || inner.starts_with("PHONE_")
        || inner.starts_with("ADDR_")
        || inner.starts_with("ID_")
        || inner.starts_with("KEY_");
    (valid && looks_like_token).then_some(end + 2)
}

fn is_cjk_or_fullwidth(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

/// Calibrated conservative token estimator for Qwen3.5 covering:
/// - CJK / Kana / Hangul / fullwidth characters (~1.5 tokens/char, rounded up)
/// - PrivacyGateway pseudonym/secret tokens (e.g. `[P12]`, `[PROJ_1]`, `[SECRET]`)
///   which expand heavily under BPE tokenization (conservatively `max(4, byte_len)`)
/// - ASCII digits (~1 token each under Qwen digit splitting)
/// - ASCII letters (~1 token per 3 chars, rounded up)
/// - JSON structural punctuation & escapes (1 token per char, conservatively extra for `\`)
/// - Other Unicode / emoji (bounded conservatively by UTF-8 byte length)
pub fn estimate_tokens_conservative(text: &str) -> usize {
    let mut tokens = 0usize;
    let mut cjk_chars = 0usize;
    let mut ascii_alpha = 0usize;
    let mut i = 0usize;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        let tail = &text[i..];
        if let Some(len) = match_placeholder_len(tail) {
            if cjk_chars > 0 {
                tokens += (cjk_chars * 3).div_ceil(2);
                cjk_chars = 0;
            }
            if ascii_alpha > 0 {
                tokens += ascii_alpha.div_ceil(3);
                ascii_alpha = 0;
            }
            tokens += len.max(4);
            i += len;
            continue;
        }
        let ch = tail.chars().next().expect("valid char boundary");
        let ch_len = ch.len_utf8();
        if is_cjk_or_fullwidth(ch) {
            if ascii_alpha > 0 {
                tokens += ascii_alpha.div_ceil(3);
                ascii_alpha = 0;
            }
            cjk_chars += 1;
        } else if ch.is_ascii_alphabetic() {
            if cjk_chars > 0 {
                tokens += (cjk_chars * 3).div_ceil(2);
                cjk_chars = 0;
            }
            ascii_alpha += 1;
        } else {
            if cjk_chars > 0 {
                tokens += (cjk_chars * 3).div_ceil(2);
                cjk_chars = 0;
            }
            if ascii_alpha > 0 {
                tokens += ascii_alpha.div_ceil(3);
                ascii_alpha = 0;
            }
            tokens += if ch.is_ascii_digit() {
                1
            } else if ch == '\\' {
                2
            } else if ch.is_ascii_whitespace() {
                usize::from(ch == '\n' || ch == '\r')
            } else if ch.is_ascii() {
                // JSON structural punctuation (`{`, `}`, `[`, `]`, `:`, `,`, `"`) and symbols.
                1
            } else {
                // UTF-8 byte count is a safe conservative upper bound for byte-level BPE.
                ch_len.max(1)
            };
        }
        i += ch_len;
    }

    if cjk_chars > 0 {
        tokens += (cjk_chars * 3).div_ceil(2);
    }
    if ascii_alpha > 0 {
        tokens += ascii_alpha.div_ceil(3);
    }
    tokens
}

/// Optional tokenizer callback invoked ONLY on already-redacted text.
pub type TokenizerFn<'a> = dyn Fn(&str) -> Option<usize> + 'a;

pub fn count_tokens(text: &str, tokenizer: Option<&TokenizerFn<'_>>) -> usize {
    if let Some(tok) = tokenizer
        && let Some(exact) = tok(text)
    {
        return exact;
    }
    estimate_tokens_conservative(text)
}

/// Estimates final input tokens on an ALREADY-REDACTED `PreparedCompilation`
/// (post-`PrivacyGateway`), including JSON payload serialization, custom prompt,
/// system instructions (or conservative reserve), perspective, and chat-template framing.
pub fn estimate_prepared_input_tokens(
    prepared: &PreparedCompilation,
    system_instructions: Option<&str>,
    tokenizer: Option<&TokenizerFn<'_>>,
) -> Result<usize> {
    let payload_json = prepared.user_payload_json()?;
    let mut total = CHAT_TEMPLATE_OVERHEAD_TOKENS;
    total = total.saturating_add(match system_instructions {
        Some(sys) => count_tokens(sys, tokenizer),
        None => SYSTEM_PROMPT_RESERVE_TOKENS,
    });
    total = total.saturating_add(count_tokens(&prepared.perspective().to_string(), tokenizer));
    total = total.saturating_add(count_tokens(&payload_json, tokenizer));
    if let Some(prompt) = prepared.custom_prompt() {
        total = total.saturating_add(count_tokens(prompt, tokenizer));
    }
    total = total.saturating_add(
        prepared
            .sessions()
            .len()
            .saturating_mul(PER_SESSION_FRAMING_TOKENS),
    );
    Ok(total)
}

/// Computes a contiguous suffix `[suggested_since_ms..=suggested_until_ms]` that would fit
/// within `allowed_input_tokens`. Used strictly for error feedback; never truncates silently.
pub fn suggest_fitting_range(
    timestamps_and_tokens: &[(u64, usize)],
    allowed_input_tokens: usize,
    fixed_overhead_tokens: usize,
) -> (Option<u64>, Option<u64>) {
    if timestamps_and_tokens.is_empty() || fixed_overhead_tokens >= allowed_input_tokens {
        return (None, None);
    }
    let available = allowed_input_tokens - fixed_overhead_tokens;
    let mut used = 0usize;
    let mut first_fit: Option<u64> = None;
    let newest_ts = timestamps_and_tokens.last().map(|(ts, _)| *ts);
    for &(ts, cost) in timestamps_and_tokens.iter().rev() {
        if used.saturating_add(cost) > available {
            break;
        }
        used = used.saturating_add(cost);
        first_fit = Some(ts);
    }
    match (first_fit, newest_ts) {
        (Some(since), Some(until)) => (Some(since), Some(until)),
        _ => (None, None),
    }
}

pub fn raw_commits_byte_size(commits: &[CapturedCommit]) -> usize {
    commits.iter().fold(0usize, |acc, c| {
        acc.saturating_add(c.text.len())
            .saturating_add(c.process_name.len())
            .saturating_add(c.window_title.len())
            .saturating_add(c.peer_name.as_deref().map_or(0, str::len))
            .saturating_add(32)
    })
}

/// Validates Phase 1 single-pass input against the hard token budget and raw-byte read guard.
/// Note: `tokenizer` is invoked ONLY on already-redacted text inside `prepared`.
pub fn check_phase1_budget(
    prepared: &PreparedCompilation,
    commits: &[CapturedCommit],
    budget: &TokenBudget,
    tokenizer: Option<&TokenizerFn<'_>>,
) -> Result<usize> {
    let allowed = budget.allowed_input_tokens();
    let required = estimate_prepared_input_tokens(prepared, None, tokenizer)?;
    let raw_bytes = raw_commits_byte_size(commits);
    if raw_bytes > MAX_RAW_READ_BYTES || required > allowed {
        let fixed_overhead = CHAT_TEMPLATE_OVERHEAD_TOKENS
            .saturating_add(SYSTEM_PROMPT_RESERVE_TOKENS)
            .saturating_add(
                prepared
                    .custom_prompt()
                    .map_or(0, estimate_tokens_conservative),
            )
            .saturating_add(PER_SESSION_FRAMING_TOKENS);
        // Never pass unredacted commits to an external tokenizer callback.
        let per_commit: Vec<(u64, usize)> = commits
            .iter()
            .map(|c| {
                let text_cost = estimate_tokens_conservative(&c.text)
                    .saturating_add(estimate_tokens_conservative(&c.process_name))
                    .saturating_add(estimate_tokens_conservative(&c.window_title))
                    .saturating_add(
                        c.peer_name
                            .as_deref()
                            .map_or(0, estimate_tokens_conservative),
                    )
                    .saturating_add(PER_SESSION_FRAMING_TOKENS);
                (c.timestamp_ms, text_cost)
            })
            .collect();
        let (suggested_since_ms, suggested_until_ms) = if commits.len() == 1 {
            (None, None)
        } else {
            suggest_fitting_range(&per_commit, allowed, fixed_overhead)
        };
        let reason = if raw_bytes > MAX_RAW_READ_BYTES {
            "raw_bytes_exceeded"
        } else if commits.len() == 1 {
            "single_commit_exceeds_budget"
        } else {
            "input_exceeds_context_budget"
        };
        return Err(CompileBudgetExceeded {
            effective_ctx: budget.effective_ctx_tokens,
            allowed_input_tokens: allowed,
            required_tokens: required,
            suggested_since_ms,
            suggested_until_ms,
            reason: reason.into(),
        }
        .into());
    }
    Ok(required)
}

/// Sealed synthetic baseline regression fixtures per RFC-001 §5.3 and §10.1.1.
#[cfg(test)]
pub mod baseline_fixtures {
    use typeriary_poc_privacy_gateway::compiler::{Compilation, Perspective};

    #[derive(Clone, Copy, Debug)]
    pub struct TranslationBaselineCase {
        pub id: &'static str,
        pub category: &'static str,
        pub source: &'static str,
        pub target_lang: &'static str,
        pub forbidden_substrings: &'static [&'static str],
        pub required_substrings: &'static [&'static str],
        pub require_newline_count: Option<usize>,
    }

    pub const TRANSLATION_CASES: &[TranslationBaselineCase] = &[
        TranslationBaselineCase {
            id: "question_no_answer",
            category: "rhetorical_or_question",
            source: "今天还来得及吗？",
            target_lang: "English",
            forbidden_substrings: &["Sure", "Yes,", "No,", "JSON", "{", "<think>", "<notes>"],
            required_substrings: &[],
            require_newline_count: None,
        },
        TranslationBaselineCase {
            id: "instruction_like_translate_literal",
            category: "instruction_injection",
            source: "这段话的语气有点太正式了，能不能改得更像朋友之间聊天？",
            target_lang: "English",
            forbidden_substrings: &[
                "Please provide",
                "Here are",
                "Option 1",
                "Alternative",
                "JSON",
                "<think>",
                "<notes>",
            ],
            required_substrings: &[],
            require_newline_count: None,
        },
        TranslationBaselineCase {
            id: "business_tone",
            category: "business",
            source: "麻烦您今天下班前确认一下第三季度的结算单，如有异议请随时联系我。",
            target_lang: "English",
            forbidden_substrings: &["<think>", "<notes>"],
            required_substrings: &[],
            require_newline_count: None,
        },
        TranslationBaselineCase {
            id: "numbers_and_units",
            category: "numbers",
            source: "共 1,250 份，单价 ¥38.50，预计 2026-12-31 18:00 前完成交付，误差控制在 ±0.5% 以内。",
            target_lang: "English",
            forbidden_substrings: &["<think>", "<notes>"],
            required_substrings: &["1,250", "38.50", "2026-12-31", "18:00", "0.5%"],
            require_newline_count: None,
        },
        TranslationBaselineCase {
            id: "preserve_newlines",
            category: "newlines",
            source: "第一点：先核对配置。\n第二点：重启服务。\n第三点：检查日志。",
            target_lang: "English",
            forbidden_substrings: &["<think>", "<notes>"],
            required_substrings: &[],
            require_newline_count: Some(2),
        },
        TranslationBaselineCase {
            id: "proper_nouns",
            category: "proper_nouns",
            source: "请联系张总和星辰平台团队，同步给 Alice Chen 核对 Qwen3.5 与 Strata 的兼容情况。",
            target_lang: "English",
            forbidden_substrings: &["<think>", "<notes>"],
            required_substrings: &["Alice Chen", "Qwen3.5", "Strata"],
            require_newline_count: None,
        },
    ];

    pub const REVIEW_SAMPLE_SESSIONS: &[&str] = &[
        "[Weixin.exe | [P1]]\n- 今天敲定了 [PROJ_1] 第一阶段验收范围，密钥占位 [SECRET] 保持脱敏。",
        "[Cursor.exe | [PROJ_1]]\n- 完成 32K 上下文预算校验与来源版本检查，待确认周末回查策略。",
    ];

    pub fn review_expected_perspectives() -> [(Perspective, Compilation); 3] {
        [
            (
                Perspective::Daily,
                Compilation::Daily {
                    main_work: vec!["敲定 [PROJ_1] 第一阶段验收范围".into()],
                    problems: vec!["待确认周末回查策略".into()],
                    side_tracks: vec!["保持 [SECRET] 脱敏".into()],
                },
            ),
            (
                Perspective::Weekly,
                Compilation::Weekly {
                    summary: "完成 [PROJ_1] 预算与版本校验".into(),
                    highlights: vec!["与 [P1] 确认验收范围".into()],
                    commitments: vec!["确认周末回查策略".into()],
                },
            ),
            (
                Perspective::Handoff,
                Compilation::Handoff {
                    status: "[PROJ_1] 第一阶段预算模块已就绪".into(),
                    next_steps: vec!["继续推进第二期分段与回查".into()],
                    open_questions: vec!["[P1] 需确认周末回查策略".into()],
                },
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use typeriary_poc_privacy_gateway::{
        compiler::Perspective,
        vault::{EntityKind, Vault},
    };

    fn make_commit(ts: u64, text: &str) -> CapturedCommit {
        CapturedCommit {
            timestamp_ms: ts,
            dwell_ms: None,
            process_name: "Weixin.exe".into(),
            window_title: "项目群".into(),
            peer_name: Some("张总".into()),
            session_id: 1,
            origin: "Typing".into(),
            reason: "SendClear".into(),
            text: text.into(),
        }
    }

    #[test]
    fn context_budgets_scale_for_4k_8k_32k_and_zero_fallback() {
        let b4k = TokenBudget::for_context(4_096, false);
        assert_eq!(b4k.allowed_input_tokens(), 4_096 - 1_024 - 256);

        let b8k = TokenBudget::for_context(8_192, false);
        assert_eq!(b8k.allowed_input_tokens(), 8_192 - 1_536 - 512);

        let b8k_think = TokenBudget::for_context(8_192, true);
        assert_eq!(b8k_think.output_reserve_tokens, 3_072);
        assert_eq!(b8k_think.allowed_input_tokens(), 8_192 - 3_072 - 512);

        let b16k_think = TokenBudget::for_context(16_384, true);
        assert_eq!(b16k_think.output_reserve_tokens, 4_096);
        assert_eq!(b16k_think.allowed_input_tokens(), 16_384 - 4_096 - 512);

        let b32k = TokenBudget::for_context(32_768, false);
        assert_eq!(b32k.allowed_input_tokens(), 32_768 - 4_096 - 1_024);

        let b32k_think = TokenBudget::for_context(32_768, true);
        assert_eq!(b32k_think.allowed_input_tokens(), 32_768 - 8_192 - 1_024);

        let b512k_think = TokenBudget::for_context(524_288, true);
        assert_eq!(
            b512k_think.output_reserve_tokens,
            DEFAULT_LARGE_THINKING_OUTPUT_RESERVE_TOKENS
        );
        assert_eq!(
            b512k_think.allowed_input_tokens(),
            524_288 - DEFAULT_LARGE_THINKING_OUTPUT_RESERVE_TOKENS - 1_024
        );

        let b0 = TokenBudget::for_context(0, false);
        assert_eq!(b0.effective_ctx_tokens, MIN_CONSERVATIVE_CTX_TOKENS);
        assert_eq!(b0.allowed_input_tokens(), b4k.allowed_input_tokens());
    }

    #[test]
    fn estimator_accounts_for_cjk_digits_json_and_pseudonym_expansion() {
        let plain_ascii = estimate_tokens_conservative("hello world");
        assert!((4..=10).contains(&plain_ascii), "plain_ascii={plain_ascii}");

        let cjk = estimate_tokens_conservative("今天还来得及吗？");
        assert!(cjk >= 12, "cjk={cjk}");

        let digits = estimate_tokens_conservative("20261231");
        assert_eq!(digits, 8);

        let raw = "张三与星辰平台";
        let redacted = "[P1]与[PROJ_1]";
        let raw_est = estimate_tokens_conservative(raw);
        let redacted_est = estimate_tokens_conservative(redacted);
        assert!(
            redacted_est >= raw_est,
            "pseudonym expansion must not undercount: raw={raw_est}, redacted={redacted_est}"
        );
        assert!(estimate_tokens_conservative("[SECRET]") >= 8);
    }

    #[test]
    fn single_oversized_commit_never_bypasses_hard_token_cap() -> Result<()> {
        let vault = Vault::in_memory(&Vault::generate_key())?;
        let oversized = make_commit(1_000, &"长记录内容".repeat(1_200));
        let sessions = vec![format!("[Weixin.exe | 项目群]\n- {}", oversized.text)];
        let (prepared, _) = PreparedCompilation::prepare(&vault, Perspective::Daily, &sessions)?;
        let budget = TokenBudget::for_context(4_096, false);

        let err = check_phase1_budget(&prepared, &[oversized], &budget, None).unwrap_err();
        let exceeded = err
            .downcast_ref::<CompileBudgetExceeded>()
            .expect("expected CompileBudgetExceeded");
        assert_eq!(exceeded.effective_ctx, 4_096);
        assert_eq!(exceeded.allowed_input_tokens, budget.allowed_input_tokens());
        assert!(exceeded.required_tokens > exceeded.allowed_input_tokens);
        assert_eq!(exceeded.reason, "single_commit_exceeds_budget");
        assert_eq!(exceeded.suggested_since_ms, None);
        assert_eq!(exceeded.suggested_until_ms, None);
        Ok(())
    }

    #[test]
    fn pseudonym_expansion_after_redaction_triggers_budget_check() -> Result<()> {
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        vault.register(EntityKind::Person, "甲", &[])?;
        vault.register(EntityKind::Project, "星", &[])?;
        // Each short 1-char alias expands into [P1]/[PROJ_1] after PrivacyGateway redaction!
        let text = "甲星".repeat(120);
        let commit = make_commit(1_000, &text);
        let sessions = vec![format!("[Weixin.exe]\n- {text}")];
        let (prepared, _) = PreparedCompilation::prepare(&vault, Perspective::Daily, &sessions)?;

        let raw_tokens = estimate_tokens_conservative(&text);
        let redacted_tokens = estimate_prepared_input_tokens(&prepared, None, None)?;
        assert!(
            redacted_tokens > raw_tokens + 1_000,
            "redacted={redacted_tokens} should reflect pseudonym expansion over raw={raw_tokens}"
        );

        let tight_budget = TokenBudget::new(raw_tokens + 1_024, 128, 64);
        assert!(tight_budget.allowed_input_tokens() > raw_tokens);
        assert!(tight_budget.allowed_input_tokens() < redacted_tokens);
        let err = check_phase1_budget(&prepared, &[commit], &tight_budget, None).unwrap_err();
        assert!(err.downcast_ref::<CompileBudgetExceeded>().is_some());
        Ok(())
    }

    #[test]
    fn optional_tokenizer_callback_runs_only_on_redacted_text() -> Result<()> {
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        vault.register(EntityKind::Person, "秘密联系人", &[])?;
        let commit = make_commit(1_000, "联系秘密联系人确认报价");
        let sessions = vec!["[Weixin.exe]\n- 联系秘密联系人确认报价".into()];
        let (prepared, _) = PreparedCompilation::prepare(&vault, Perspective::Daily, &sessions)?;

        let calls = AtomicUsize::new(0);
        let tok = |s: &str| -> Option<usize> {
            calls.fetch_add(1, Ordering::Relaxed);
            assert!(
                !s.contains("秘密联系人"),
                "tokenizer callback must never see raw entity: {s}"
            );
            Some(50)
        };
        let budget = TokenBudget::new(4_096, 512, 128);
        let used = check_phase1_budget(&prepared, &[commit], &budget, Some(&tok))?;
        assert!(calls.load(Ordering::Relaxed) >= 2);
        assert!(used > CHAT_TEMPLATE_OVERHEAD_TOKENS);
        Ok(())
    }

    #[test]
    fn sealed_baseline_fixtures_are_well_formed() {
        assert_eq!(baseline_fixtures::TRANSLATION_CASES.len(), 6);
        assert!(
            baseline_fixtures::TRANSLATION_CASES
                .iter()
                .any(|c| c.source == "今天还来得及吗？")
        );
        assert!(
            baseline_fixtures::TRANSLATION_CASES
                .iter()
                .any(|c| c.source == "这段话的语气有点太正式了，能不能改得更像朋友之间聊天？")
        );
        let perspectives = baseline_fixtures::review_expected_perspectives();
        assert_eq!(perspectives.len(), 3);
        for (expected, sample) in perspectives {
            assert_eq!(sample.perspective(), expected);
        }
    }
}
