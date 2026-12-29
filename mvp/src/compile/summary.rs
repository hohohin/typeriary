use std::{
    collections::BTreeSet,
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{
    compiler::{Compilation, Perspective, PreparedCompilation, SessionDiff},
    gateway::InferenceBackend,
    ingest::{self, CapturedCommit},
    queue::Queue,
    scrubber::RuleSource,
    vault::{EntityKind, Vault, contains_reserved_token},
};
use zeroize::Zeroizing;

use crate::{
    compile::{
        CompileRange,
        budget::{
            CHAT_TEMPLATE_OVERHEAD_TOKENS, PER_SESSION_FRAMING_TOKENS, PROMPT_VERSION_PHASE2,
            SYSTEM_PROMPT_RESERVE_TOKENS, TokenBudget, count_tokens,
            estimate_prepared_input_tokens, match_placeholder_len,
        },
        format_focus_dwells, resolve_local_date_label,
    },
    store::{
        CompilationProvenance, MemoryStore, StaleDestructiveRevision, StoredCommit,
        StoredCompilation, StoredFocusDwell,
    },
    unix_time_ms,
};

const MAX_BACK_CHECK_COMMITS: usize = 32;
const MAX_BACK_CHECK_DWELLS: usize = 16;
const MAX_REDUCE_ROUNDS: usize = 6;
const MIN_CHUNK_BODY_TOKENS: usize = 128;

/// Closed millisecond interval `[start_ms, end_ms]` per RFC-001 §8.4.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TimeInterval {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl TimeInterval {
    pub fn new(start_ms: u64, end_ms: u64) -> Result<Self> {
        ensure!(
            start_ms <= end_ms,
            "invalid interval: start_ms ({start_ms}) > end_ms ({end_ms})"
        );
        Ok(Self { start_ms, end_ms })
    }

    pub fn contains_ms(self, ts: u64) -> bool {
        ts >= self.start_ms && ts <= self.end_ms
    }
}

/// Request scope used for strict RFC-001 §8.4 summary reuse verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SummaryScope {
    pub range_start_ms: u64,
    pub range_end_ms: u64,
    pub tz_name: String,
    pub project_filter: Option<String>,
    pub perspective: Perspective,
    pub backend_kind: String,
    pub service_identity: Option<String>,
    pub model_id: Option<String>,
    pub prompt_version: String,
}

/// Current revision snapshot used to verify summary freshness and abort stale pipelines.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RevisionSnapshot {
    pub source_revision: u64,
    pub destructive_revision: u64,
    pub privacy_revision: u64,
}

/// Concrete reason a stored compilation was rejected for RFC-001 §8.4 summary reuse.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReuseRejection {
    BackendOfflineMock,
    BackendUnknown,
    BackendMismatch,
    UserEdited,
    Incomplete,
    MissingMetadata,
    OutOfRange,
    ScopeMismatch,
    PerspectiveMismatch,
    PromptVersionMismatch,
    PrivacyRevisionMismatch,
    ServiceIdentityMismatch,
    ModelIdMismatch,
    SourceRevisionStale,
    InvalidSourceRefs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryStage {
    Direct,
    Partitioning,
    ChunkSummary,
    GapFill,
    EvidenceBackCheck,
    Reduce,
    Synthesis,
    Complete,
    Cancelled,
    Invalidated,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SummaryProgress {
    pub chunk_index: usize,
    pub chunk_total: usize,
    pub stage: SummaryStage,
    pub coverage_gaps: Vec<TimeInterval>,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PartitionedChunk {
    pub index: usize,
    pub local_date: String,
    pub group_key: String,
    pub range_start_ms: u64,
    pub range_end_ms: u64,
    pub commit_ids: Vec<i64>,
    pub dwell_ids: Vec<i64>,
    pub sessions: Vec<String>,
    pub is_gap_fill: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CoverageReport {
    pub covered_intervals: Vec<TimeInterval>,
    pub coverage_gaps: Vec<TimeInterval>,
    pub reused_summary_ids: Vec<i64>,
    pub evidence_commit_ids: Vec<i64>,
    pub evidence_dwell_ids: Vec<i64>,
    pub is_complete: bool,
}

#[derive(Debug)]
pub struct LayeredSummaryResult {
    pub compilation: StoredCompilation,
    pub coverage: CoverageReport,
    pub chunk_count: usize,
    pub used_layered: bool,
}

/// Optional pre-verified summary slice supplied by callers (e.g. gap-fill orchestration).
#[derive(Clone, Debug)]
pub struct VerifiedSummarySlice {
    pub compilation_id: i64,
    pub interval: TimeInterval,
    pub redacted_text: String,
    pub commit_ids: Vec<i64>,
    pub dwell_ids: Vec<i64>,
}

pub struct LayeredSummaryOptions<'a> {
    pub perspective: Perspective,
    pub range: CompileRange,
    pub register_peers: bool,
    pub custom_prompt: Option<&'a str>,
    pub budget: TokenBudget,
    pub tokenizer: Option<&'a super::budget::TokenizerFn<'a>>,
    pub backend_kind: &'a str,
    pub service_identity: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub prompt_version: &'a str,
    pub tz_name: &'a str,
    pub tz_offset_ms: Option<i64>,
    pub project_filter: Option<&'a str>,
    pub privacy_revision: Option<u64>,
    pub expected_destructive_revision: Option<u64>,
    pub cancel_flag: Option<&'a AtomicBool>,
    pub allow_reuse: bool,
    pub lease_ms: Option<i64>,
}

impl Default for LayeredSummaryOptions<'_> {
    fn default() -> Self {
        Self {
            perspective: Perspective::Daily,
            range: CompileRange::all(),
            register_peers: false,
            custom_prompt: None,
            budget: TokenBudget::conservative_default(),
            tokenizer: None,
            backend_kind: "unknown",
            service_identity: None,
            model_id: None,
            prompt_version: PROMPT_VERSION_PHASE2,
            tz_name: "local",
            tz_offset_ms: None,
            project_filter: None,
            privacy_revision: None,
            expected_destructive_revision: None,
            cancel_flag: None,
            allow_reuse: true,
            lease_ms: None,
        }
    }
}

/// Error returned when a layered compilation is aborted due to a `privacy_revision` bump.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StalePrivacyRevision {
    pub expected: u64,
    pub actual: u64,
}

impl std::fmt::Display for StalePrivacyRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stale privacy_revision: expected {}, actual {} (vault rules changed during compilation)",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for StalePrivacyRevision {}

/// Error returned when cancellation is requested between layered compilation steps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SummaryCancelled;

impl std::fmt::Display for SummaryCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("layered compilation cancelled")
    }
}

impl std::error::Error for SummaryCancelled {}

/// Strict RFC-001 §8.4 reuse eligibility check for stored compilations.
/// Rejects `offline_mock`, `unknown` backend, `edited_markdown.is_some()`, incomplete reports,
/// missing provenance metadata, out-of-range intervals, scope/perspective/prompt/service/model
/// mismatches, stale `privacy_revision`, stale `source_revision`, and deleted source commit IDs.
pub fn can_reuse_summary(
    comp: &StoredCompilation,
    req_scope: &SummaryScope,
    current_revisions: RevisionSnapshot,
    valid_commit_ids: Option<&BTreeSet<i64>>,
) -> std::result::Result<(), ReuseRejection> {
    let backend = comp.backend_kind.trim();
    if backend.eq_ignore_ascii_case("offline_mock") {
        return Err(ReuseRejection::BackendOfflineMock);
    }
    if backend.is_empty() || backend.eq_ignore_ascii_case("unknown") {
        return Err(ReuseRejection::BackendUnknown);
    }
    if backend != req_scope.backend_kind.trim() {
        return Err(ReuseRejection::BackendMismatch);
    }
    if comp.edited_markdown.is_some() {
        return Err(ReuseRejection::UserEdited);
    }
    if !comp.is_complete {
        return Err(ReuseRejection::Incomplete);
    }
    let (Some(start), Some(end)) = (comp.range_start_ms, comp.range_end_ms) else {
        return Err(ReuseRejection::MissingMetadata);
    };
    let (
        Some(prompt_version),
        Some(privacy_revision),
        Some(source_revision),
        Some(tz_name),
        Some(service_identity),
        Some(model_id),
        Some(commit_ids_json),
    ) = (
        comp.prompt_version.as_deref(),
        comp.privacy_revision,
        comp.source_revision,
        comp.tz_name.as_deref(),
        comp.service_identity.as_deref(),
        comp.model_id.as_deref(),
        comp.source_commit_ids_json.as_deref(),
    )
    else {
        return Err(ReuseRejection::MissingMetadata);
    };
    if prompt_version.trim().is_empty()
        || tz_name.trim().is_empty()
        || service_identity.trim().is_empty()
        || model_id.trim().is_empty()
    {
        return Err(ReuseRejection::MissingMetadata);
    }
    if end < start || start < req_scope.range_start_ms || end > req_scope.range_end_ms {
        return Err(ReuseRejection::OutOfRange);
    }
    if tz_name != req_scope.tz_name || comp.project_filter != req_scope.project_filter {
        return Err(ReuseRejection::ScopeMismatch);
    }
    if comp.perspective != req_scope.perspective.to_string() {
        return Err(ReuseRejection::PerspectiveMismatch);
    }
    if prompt_version != req_scope.prompt_version {
        return Err(ReuseRejection::PromptVersionMismatch);
    }
    if req_scope.service_identity.as_deref() != Some(service_identity) {
        return Err(ReuseRejection::ServiceIdentityMismatch);
    }
    if req_scope.model_id.as_deref() != Some(model_id) {
        return Err(ReuseRejection::ModelIdMismatch);
    }
    if privacy_revision != current_revisions.privacy_revision {
        return Err(ReuseRejection::PrivacyRevisionMismatch);
    }
    if source_revision != current_revisions.source_revision {
        return Err(ReuseRejection::SourceRevisionStale);
    }
    let commit_ids: Vec<i64> =
        serde_json::from_str(commit_ids_json).map_err(|_| ReuseRejection::InvalidSourceRefs)?;
    if commit_ids.is_empty() {
        return Err(ReuseRejection::InvalidSourceRefs);
    }
    if let Some(valid_ids) = valid_commit_ids
        && commit_ids.iter().any(|id| !valid_ids.contains(id))
    {
        return Err(ReuseRejection::InvalidSourceRefs);
    }
    Ok(())
}

/// Computes uncovered sub-intervals within closed millisecond range `[range_start_ms, range_end_ms]`.
/// Merges overlapping and adjacent (`end_ms + 1 == next.start_ms`) covered intervals so boundary
/// milliseconds are never double-counted or reported as spurious 0-ms gaps.
pub fn compute_uncovered_intervals(
    range_start_ms: u64,
    range_end_ms: u64,
    covered: &[TimeInterval],
) -> Vec<TimeInterval> {
    if range_start_ms > range_end_ms {
        return Vec::new();
    }
    let mut clipped: Vec<TimeInterval> = covered
        .iter()
        .filter_map(|iv| {
            if iv.end_ms < iv.start_ms || iv.end_ms < range_start_ms || iv.start_ms > range_end_ms {
                return None;
            }
            Some(TimeInterval {
                start_ms: iv.start_ms.max(range_start_ms),
                end_ms: iv.end_ms.min(range_end_ms),
            })
        })
        .collect();
    if clipped.is_empty() {
        return vec![TimeInterval {
            start_ms: range_start_ms,
            end_ms: range_end_ms,
        }];
    }
    clipped.sort_by_key(|iv| (iv.start_ms, iv.end_ms));
    let mut merged: Vec<TimeInterval> = Vec::with_capacity(clipped.len());
    for iv in clipped {
        if let Some(last) = merged.last_mut()
            && iv.start_ms <= last.end_ms.saturating_add(1)
        {
            last.end_ms = last.end_ms.max(iv.end_ms);
        } else {
            merged.push(iv);
        }
    }
    let mut gaps = Vec::new();
    let mut cursor = range_start_ms;
    for iv in merged {
        if iv.start_ms > cursor {
            gaps.push(TimeInterval {
                start_ms: cursor,
                end_ms: iv.start_ms.saturating_sub(1),
            });
        }
        if iv.end_ms == u64::MAX || iv.end_ms >= range_end_ms {
            return gaps;
        }
        cursor = iv.end_ms.saturating_add(1);
    }
    if cursor <= range_end_ms {
        gaps.push(TimeInterval {
            start_ms: cursor,
            end_ms: range_end_ms,
        });
    }
    gaps
}

/// Tokenizes `text` into atomic units where PrivacyGateway placeholders (`[P1]`, `[PROJ_1]`,
/// `[SECRET]`, etc.) are indivisible spans and every split falls on a valid UTF-8 char boundary.
fn atomic_units(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < text.len() {
        let tail = &text[i..];
        if let Some(len) = match_placeholder_len(tail) {
            out.push(&tail[..len]);
            i += len;
            continue;
        }
        let ch = tail.chars().next().expect("valid UTF-8 char boundary");
        let ch_len = ch.len_utf8();
        out.push(&tail[..ch_len]);
        i += ch_len;
    }
    out
}

/// Splits `text` along semantic boundaries in priority order:
/// lines (`\n`) -> sentences (`。！？；. ! ? ;`) -> clauses/whitespace -> char boundaries.
/// NEVER splits inside a PrivacyGateway placeholder (`[P1]`, `[PROJ_1]`, `[SECRET]`) or UTF-8 char.
fn split_by_delimiters(text: &str, predicate: impl Fn(char, Option<char>) -> bool) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let tail = &text[i..];
        if let Some(len) = match_placeholder_len(tail) {
            i += len;
            continue;
        }
        let ch = tail.chars().next().expect("valid UTF-8 char boundary");
        let ch_len = ch.len_utf8();
        let next_ch = tail[ch_len..].chars().next();
        if predicate(ch, next_ch) {
            let end = i + ch_len;
            segments.push(&text[seg_start..end]);
            seg_start = end;
        }
        i += ch_len;
    }
    if seg_start < text.len() {
        segments.push(&text[seg_start..]);
    }
    segments
}

fn split_oversized_segment(
    seg: &str,
    max_tokens: usize,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
) -> Vec<String> {
    if count_tokens(seg, tokenizer) <= max_tokens {
        return vec![seg.to_owned()];
    }
    let level_fns: &[fn(char, Option<char>) -> bool] = &[
        |c, _| c == '\n',
        |c, next| {
            matches!(c, '。' | '！' | '？' | '；')
                || (matches!(c, '.' | '!' | '?' | ';') && next.is_none_or(|n| n.is_whitespace()))
        },
        |c, next| {
            matches!(c, '，' | '、' | '：' | '—')
                || (matches!(c, ',' | ':') && next.is_none_or(|n| n.is_whitespace()))
                || c.is_ascii_whitespace()
        },
    ];

    for pred in level_fns {
        let parts = split_by_delimiters(seg, *pred);
        if parts.len() > 1 {
            let mut result = Vec::new();
            let mut current = String::new();
            for part in parts {
                if part.is_empty() {
                    continue;
                }
                if count_tokens(part, tokenizer) > max_tokens {
                    if !current.trim().is_empty() {
                        result.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                    result.extend(split_oversized_segment_inner(part, max_tokens, tokenizer));
                    continue;
                }
                if current.is_empty() {
                    current.push_str(part);
                } else {
                    let mut candidate = String::with_capacity(current.len() + part.len());
                    candidate.push_str(&current);
                    candidate.push_str(part);
                    if count_tokens(&candidate, tokenizer) <= max_tokens {
                        current = candidate;
                    } else {
                        if !current.trim().is_empty() {
                            result.push(std::mem::take(&mut current));
                        } else {
                            current.clear();
                        }
                        current.push_str(part);
                    }
                }
            }
            if !current.trim().is_empty() {
                result.push(current);
            }
            if !result.is_empty() {
                return result;
            }
        }
    }

    split_by_atomic_units(seg, max_tokens, tokenizer)
}

fn split_oversized_segment_inner(
    seg: &str,
    max_tokens: usize,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
) -> Vec<String> {
    // Avoid infinite recursion if a delimiter produced a single huge piece.
    let sentence_parts = split_by_delimiters(seg, |c, next| {
        matches!(c, '。' | '！' | '？' | '；')
            || (matches!(c, '.' | '!' | '?' | ';') && next.is_none_or(|n| n.is_whitespace()))
    });
    if sentence_parts.len() > 1 {
        return pack_parts(&sentence_parts, max_tokens, tokenizer, true);
    }
    let clause_parts = split_by_delimiters(seg, |c, next| {
        matches!(c, '，' | '、' | '：')
            || (matches!(c, ',' | ':') && next.is_none_or(|n| n.is_whitespace()))
            || c.is_ascii_whitespace()
    });
    if clause_parts.len() > 1 {
        return pack_parts(&clause_parts, max_tokens, tokenizer, false);
    }
    split_by_atomic_units(seg, max_tokens, tokenizer)
}

fn pack_parts(
    parts: &[&str],
    max_tokens: usize,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
    recurse_clause: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for &part in parts {
        if part.is_empty() {
            continue;
        }
        if count_tokens(part, tokenizer) > max_tokens {
            if !current.trim().is_empty() {
                out.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            if recurse_clause {
                let clause_parts = split_by_delimiters(part, |c, next| {
                    matches!(c, '，' | '、' | '：')
                        || (matches!(c, ',' | ':') && next.is_none_or(|n| n.is_whitespace()))
                        || c.is_ascii_whitespace()
                });
                if clause_parts.len() > 1 {
                    out.extend(pack_parts(&clause_parts, max_tokens, tokenizer, false));
                } else {
                    out.extend(split_by_atomic_units(part, max_tokens, tokenizer));
                }
            } else {
                out.extend(split_by_atomic_units(part, max_tokens, tokenizer));
            }
            continue;
        }
        if current.is_empty() {
            current.push_str(part);
        } else {
            let mut candidate = String::with_capacity(current.len() + part.len());
            candidate.push_str(&current);
            candidate.push_str(part);
            if count_tokens(&candidate, tokenizer) <= max_tokens {
                current = candidate;
            } else {
                if !current.trim().is_empty() {
                    out.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
                current.push_str(part);
            }
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

fn split_by_atomic_units(
    text: &str,
    max_tokens: usize,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
) -> Vec<String> {
    let units = atomic_units(text);
    let mut out = Vec::new();
    let mut current = String::new();
    for unit in units {
        if current.is_empty() {
            current.push_str(unit);
            continue;
        }
        let mut candidate = String::with_capacity(current.len() + unit.len());
        candidate.push_str(&current);
        candidate.push_str(unit);
        if count_tokens(&candidate, tokenizer) <= max_tokens {
            current = candidate;
        } else {
            if !current.trim().is_empty() {
                out.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            current.push_str(unit);
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

/// Semantically splits `text` so every returned piece fits within `max_tokens` (except when a
/// single indivisible placeholder token such as `[PROJ_12]` or `[SECRET]` itself exceeds
/// `max_tokens`, in which case it is preserved intact).
pub fn split_text_preserving_tokens(
    text: &str,
    max_tokens: usize,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let cap = max_tokens.max(1);
    split_oversized_segment(text, cap, tokenizer)
}

/// Computes the usable body token budget for a single chunk request after accounting for
/// chat-template, system instructions, perspective, and custom prompt overhead.
pub fn chunk_body_token_budget(
    budget: &TokenBudget,
    custom_prompt: Option<&str>,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
) -> usize {
    let allowed = budget.allowed_input_tokens();
    let fixed = CHAT_TEMPLATE_OVERHEAD_TOKENS
        .saturating_add(SYSTEM_PROMPT_RESERVE_TOKENS)
        .saturating_add(custom_prompt.map_or(0, |p| count_tokens(p, tokenizer)))
        .saturating_add(PER_SESSION_FRAMING_TOKENS.saturating_mul(4));
    allowed.saturating_sub(fixed).max(MIN_CHUNK_BODY_TOKENS)
}

fn commit_group_key(commit: &StoredCommit) -> String {
    if let Some(peer) = commit
        .peer_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        peer.to_owned()
    } else if !commit.window_title.trim().is_empty() {
        commit.window_title.trim().to_owned()
    } else {
        commit.app.clone()
    }
}

/// Chronologically partitions redacted-ready commits and dwells by `(local_date, project/peer/app)`,
/// preserving early-week decisions before late-week revisions, and splitting oversized single
/// commits along semantic boundaries while keeping `[P1]` / `[PROJ_1]` / `[SECRET]` tokens intact.
pub fn partition_commits_chronologically(
    commits: &[StoredCommit],
    dwells: &[StoredFocusDwell],
    max_chunk_tokens: usize,
    tz_offset_ms: Option<i64>,
    tokenizer: Option<&super::budget::TokenizerFn<'_>>,
    is_gap_fill: bool,
) -> Vec<PartitionedChunk> {
    if commits.is_empty() {
        return Vec::new();
    }
    let cap = max_chunk_tokens.max(MIN_CHUNK_BODY_TOKENS);

    struct CommitPiece {
        commit_id: i64,
        timestamp_ms: u64,
        local_date: String,
        group_key: String,
        header: String,
        line: String,
        cost: usize,
    }

    let mut pieces: Vec<CommitPiece> = Vec::new();
    for c in commits {
        let local_date = resolve_local_date_label(c.timestamp_ms, tz_offset_ms);
        let group_key = commit_group_key(c);
        let header = format!("[{local_date} | {} | {group_key}]", c.app);
        let header_cost =
            count_tokens(&header, tokenizer).saturating_add(PER_SESSION_FRAMING_TOKENS);
        let line_budget = cap.saturating_sub(header_cost).max(32);
        let body_parts = split_text_preserving_tokens(&c.text, line_budget, tokenizer);
        let total_parts = body_parts.len();
        for (part_idx, part) in body_parts.into_iter().enumerate() {
            let line = if total_parts > 1 {
                format!("- ({}/{}) {}", part_idx + 1, total_parts, part.trim())
            } else {
                format!("- {}", part.trim())
            };
            let cost = count_tokens(&line, tokenizer).saturating_add(4);
            pieces.push(CommitPiece {
                commit_id: c.id,
                timestamp_ms: c.timestamp_ms,
                local_date: local_date.clone(),
                group_key: group_key.clone(),
                header: header.clone(),
                line,
                cost,
            });
        }
    }

    // Group sequentially by (local_date, group_key) while maintaining chronological order,
    // packing adjacent sessions into chunks up to `cap`.
    let mut chunks: Vec<PartitionedChunk> = Vec::new();
    let mut cur_sessions: Vec<String> = Vec::new();
    let mut cur_commit_ids: Vec<i64> = Vec::new();
    let mut cur_commit_set: BTreeSet<i64> = BTreeSet::new();
    let mut cur_start = 0u64;
    let mut cur_end = 0u64;
    let mut cur_date = String::new();
    let mut cur_group = String::new();
    let mut cur_header = String::new();
    let mut cur_session_text = String::new();
    let mut cur_tokens = 0usize;

    let flush_session =
        |cur_header: &mut String, cur_session_text: &mut String, cur_sessions: &mut Vec<String>| {
            if !cur_session_text.is_empty() {
                cur_sessions.push(format!("{cur_header}\n{cur_session_text}"));
                cur_session_text.clear();
                cur_header.clear();
            }
        };

    let flush_chunk = |chunks: &mut Vec<PartitionedChunk>,
                       cur_sessions: &mut Vec<String>,
                       cur_commit_ids: &mut Vec<i64>,
                       cur_commit_set: &mut BTreeSet<i64>,
                       cur_start: &mut u64,
                       cur_end: &mut u64,
                       cur_date: &mut String,
                       cur_group: &mut String,
                       cur_tokens: &mut usize| {
        if !cur_sessions.is_empty() {
            let idx = chunks.len();
            chunks.push(PartitionedChunk {
                index: idx,
                local_date: cur_date.clone(),
                group_key: cur_group.clone(),
                range_start_ms: *cur_start,
                range_end_ms: *cur_end,
                commit_ids: std::mem::take(cur_commit_ids),
                dwell_ids: Vec::new(),
                sessions: std::mem::take(cur_sessions),
                is_gap_fill,
            });
            cur_commit_set.clear();
            *cur_start = 0;
            *cur_end = 0;
            *cur_tokens = 0;
        }
    };

    for piece in pieces {
        let same_header = !cur_header.is_empty() && cur_header == piece.header;
        let extra_header = if same_header {
            0
        } else {
            count_tokens(&piece.header, tokenizer).saturating_add(PER_SESSION_FRAMING_TOKENS)
        };
        let would_exceed = !cur_sessions.is_empty() || !cur_session_text.is_empty();
        if would_exceed
            && cur_tokens
                .saturating_add(extra_header)
                .saturating_add(piece.cost)
                > cap
        {
            flush_session(&mut cur_header, &mut cur_session_text, &mut cur_sessions);
            flush_chunk(
                &mut chunks,
                &mut cur_sessions,
                &mut cur_commit_ids,
                &mut cur_commit_set,
                &mut cur_start,
                &mut cur_end,
                &mut cur_date,
                &mut cur_group,
                &mut cur_tokens,
            );
        }

        if cur_commit_ids.is_empty() {
            cur_start = piece.timestamp_ms;
            cur_end = piece.timestamp_ms;
            cur_date = piece.local_date.clone();
            cur_group = piece.group_key.clone();
        } else {
            cur_start = cur_start.min(piece.timestamp_ms);
            cur_end = cur_end.max(piece.timestamp_ms);
        }

        if cur_header != piece.header {
            flush_session(&mut cur_header, &mut cur_session_text, &mut cur_sessions);
            cur_header = piece.header;
            cur_tokens = cur_tokens
                .saturating_add(count_tokens(&cur_header, tokenizer))
                .saturating_add(PER_SESSION_FRAMING_TOKENS);
        }
        if !cur_session_text.is_empty() {
            cur_session_text.push('\n');
        }
        cur_session_text.push_str(&piece.line);
        cur_tokens = cur_tokens.saturating_add(piece.cost);
        if cur_commit_set.insert(piece.commit_id) {
            cur_commit_ids.push(piece.commit_id);
        }
    }

    flush_session(&mut cur_header, &mut cur_session_text, &mut cur_sessions);
    flush_chunk(
        &mut chunks,
        &mut cur_sessions,
        &mut cur_commit_ids,
        &mut cur_commit_set,
        &mut cur_start,
        &mut cur_end,
        &mut cur_date,
        &mut cur_group,
        &mut cur_tokens,
    );

    // Attach focus dwells to the matching chronological chunk (keeping them strictly inside scope).
    if !dwells.is_empty() && !chunks.is_empty() {
        for dwell in dwells {
            let target_idx = chunks
                .iter()
                .position(|ch| {
                    dwell.ended_at_ms >= ch.range_start_ms && dwell.ended_at_ms <= ch.range_end_ms
                })
                .or_else(|| {
                    chunks
                        .iter()
                        .position(|ch| dwell.ended_at_ms <= ch.range_end_ms)
                })
                .unwrap_or(chunks.len() - 1);
            chunks[target_idx].dwell_ids.push(dwell.id);
        }
    }

    chunks
}

fn compilation_text_lines(comp: &Compilation) -> Vec<String> {
    match comp {
        Compilation::Daily {
            main_work,
            problems,
            side_tracks,
        } => main_work
            .iter()
            .chain(problems.iter())
            .chain(side_tracks.iter())
            .cloned()
            .collect(),
        Compilation::Weekly {
            summary,
            highlights,
            commitments,
        } => std::iter::once(summary.clone())
            .chain(highlights.iter().cloned())
            .chain(commitments.iter().cloned())
            .collect(),
        Compilation::Handoff {
            status,
            next_steps,
            open_questions,
        } => std::iter::once(status.clone())
            .chain(next_steps.iter().cloned())
            .chain(open_questions.iter().cloned())
            .collect(),
    }
}

/// Locally extracts entities, pseudonym tokens, and topic keywords from intermediate summaries
/// to guide RFC-001 §7.2(4) evidence back-check against active in-scope raw records.
pub fn extract_evidence_clues(intermediates: &[Compilation]) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "that",
        "this",
        "from",
        "into",
        "about",
        "today",
        "weekly",
        "daily",
        "handoff",
        "summary",
        "none",
        "todo",
        "work",
        "done",
        "next",
        "open",
        "completed",
        "今天",
        "本周",
        "工作",
        "总结",
        "待办",
        "问题",
        "推进",
        "继续",
        "完成",
        "需要",
        "确认",
    ];
    let mut clues = BTreeSet::new();
    for comp in intermediates {
        for line in compilation_text_lines(comp) {
            let mut i = 0usize;
            while i < line.len() {
                let tail = &line[i..];
                if let Some(len) = match_placeholder_len(tail) {
                    clues.insert(tail[..len].to_owned());
                    i += len;
                    continue;
                }
                let ch = tail.chars().next().expect("valid char");
                i += ch.len_utf8();
            }
            for token in line.split(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ',' | '.'
                            | ';'
                            | ':'
                            | '!'
                            | '?'
                            | '，'
                            | '。'
                            | '；'
                            | '：'
                            | '！'
                            | '？'
                            | '、'
                            | '（'
                            | '）'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '"'
                            | '\''
                            | '`'
                            | '/'
                            | '|'
                    )
            }) {
                let t = token.trim();
                let char_len = t.chars().count();
                if char_len < 2 {
                    continue;
                }
                if t.is_ascii() && char_len < 3 {
                    continue;
                }
                let lower = t.to_ascii_lowercase();
                if STOP_WORDS.contains(&lower.as_str()) {
                    continue;
                }
                if clues.len() >= 32 {
                    break;
                }
                clues.insert(t.to_owned());
            }
        }
    }
    clues.into_iter().collect()
}

/// Retrieves supporting active commits and focus dwells strictly within `[range_start_ms, range_end_ms]`
/// matching any extracted clue, preserving chronological order.
pub fn retrieve_evidence_for_clues(
    store: &MemoryStore,
    clues: &[String],
    range_start_ms: u64,
    range_end_ms: u64,
    max_commits: usize,
    max_dwells: usize,
) -> Result<(Vec<StoredCommit>, Vec<StoredFocusDwell>)> {
    let commits = store.active_commits_in_range(Some(range_start_ms), Some(range_end_ms), None)?;
    let dwells = store.focus_dwells_in_range(Some(range_start_ms), Some(range_end_ms), None)?;
    if commits.is_empty() && dwells.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let lowered_clues: Vec<String> = clues
        .iter()
        .map(|c| c.trim().to_lowercase())
        .filter(|c| !c.is_empty() && !c.starts_with('['))
        .collect();

    let mut matched_commits: Vec<(usize, StoredCommit)> = Vec::new();
    for c in commits {
        let haystack = format!(
            "{} {} {} {}",
            c.text.to_lowercase(),
            c.peer_name.as_deref().unwrap_or("").to_lowercase(),
            c.window_title.to_lowercase(),
            c.app.to_lowercase()
        );
        let score = lowered_clues
            .iter()
            .filter(|clue| haystack.contains(clue.as_str()))
            .count();
        if score > 0 {
            matched_commits.push((score, c));
        }
    }
    // Select highest-scoring hits, ensuring early & late chronological anchors remain represented.
    matched_commits.sort_by_key(|(score, c)| (std::cmp::Reverse(*score), c.timestamp_ms, c.id));
    matched_commits.truncate(max_commits);
    let mut selected_commits: Vec<StoredCommit> =
        matched_commits.into_iter().map(|(_, c)| c).collect();
    selected_commits.sort_by_key(|c| (c.timestamp_ms, c.id));

    let mut matched_dwells: Vec<(usize, StoredFocusDwell)> = Vec::new();
    for d in dwells {
        let haystack = format!(
            "{} {} {}",
            d.peer_name.as_deref().unwrap_or("").to_lowercase(),
            d.window_title.to_lowercase(),
            d.app.to_lowercase()
        );
        let score = lowered_clues
            .iter()
            .filter(|clue| haystack.contains(clue.as_str()))
            .count();
        if score > 0 {
            matched_dwells.push((score, d));
        }
    }
    matched_dwells.sort_by_key(|(score, d)| {
        (
            std::cmp::Reverse(*score),
            std::cmp::Reverse(d.duration_ms),
            d.id,
        )
    });
    matched_dwells.truncate(max_dwells);
    let mut selected_dwells: Vec<StoredFocusDwell> =
        matched_dwells.into_iter().map(|(_, d)| d).collect();
    selected_dwells.sort_by_key(|d| (d.ended_at_ms, d.id));

    Ok((selected_commits, selected_dwells))
}

/// Pre-send and pre-save RFC-001 §8.4 validation check executed between EVERY layered step.
pub fn check_step_valid(
    store: &MemoryStore,
    vault: &Vault,
    cancel_flag: Option<&AtomicBool>,
    expected_destructive_revision: u64,
    expected_privacy_revision: u64,
) -> Result<()> {
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(SummaryCancelled.into());
    }
    let current_revs = store.revisions()?;
    if current_revs.destructive_revision != expected_destructive_revision {
        return Err(StaleDestructiveRevision {
            expected: expected_destructive_revision,
            actual: current_revs.destructive_revision,
        }
        .into());
    }
    let current_priv = vault.privacy_revision()?;
    if current_priv != expected_privacy_revision {
        return Err(StalePrivacyRevision {
            expected: expected_privacy_revision,
            actual: current_priv,
        }
        .into());
    }
    Ok(())
}

fn extract_segment_error_reason(err: &anyhow::Error) -> String {
    let raw = format!("{err:#}");
    let trimmed = raw.trim();
    // Unwrap `"layered compilation step <id> is <State> (<reason>)"` so callers see the
    // concise root failure reason rather than internal queue boilerplate.
    let inner = if let Some(rest) = trimmed.strip_prefix("layered compilation step ")
        && let Some(open) = rest.find('(')
        && let Some(reason) = rest[open + 1..].strip_suffix(')')
    {
        reason.trim()
    } else {
        trimmed
    };
    typeriary_poc_privacy_gateway::gateway::scrub_error_message(inner, None)
        .unwrap_or_else(|| "unknown segment error".to_owned())
}

fn summarize_segment_errors(errors: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for err in errors {
        let s = err.trim();
        if !s.is_empty() && !unique.contains(&s) {
            unique.push(s);
            if unique.len() >= 3 {
                break;
            }
        }
    }
    unique.join("; ")
}

fn is_abort_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<SummaryCancelled>().is_some()
        || err.downcast_ref::<StaleDestructiveRevision>().is_some()
        || err.downcast_ref::<StalePrivacyRevision>().is_some()
}

fn register_or_collect_anonymous_peers(
    vault: &mut Vault,
    commits: &[StoredCommit],
    dwells: &[StoredFocusDwell],
    register_peers: bool,
) -> Result<BTreeSet<String>> {
    let peers: BTreeSet<String> = commits
        .iter()
        .filter_map(|c| c.peer_name.as_deref())
        .chain(dwells.iter().filter_map(|d| d.peer_name.as_deref()))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    let mut anonymous_peers = BTreeSet::new();
    if register_peers {
        for peer in &peers {
            if contains_reserved_token(peer) {
                anonymous_peers.insert(peer.clone());
                continue;
            }
            let protected = vault.protect(peer)?;
            if protected.diff.iter().any(|hit| hit.rule_source.is_secret()) {
                anonymous_peers.insert(peer.clone());
                continue;
            }
            let already_registered = protected.diff.iter().any(|hit| {
                matches!(
                    hit.rule_source,
                    RuleSource::EntityPerson | RuleSource::EntityProject
                ) && hit.start_byte == 0
                    && hit.end_byte == peer.len()
            });
            if !already_registered {
                vault
                    .register(EntityKind::Person, peer, &[])
                    .context("register captured peer in vault")?;
            }
        }
    } else {
        anonymous_peers = peers;
    }
    Ok(anonymous_peers)
}

fn prepare_protected_request(
    vault: &Vault,
    perspective: Perspective,
    raw_sessions: &[String],
    anonymous_peers: &BTreeSet<String>,
    custom_prompt: Option<&str>,
) -> Result<(PreparedCompilation, Vec<SessionDiff>)> {
    let mut sessions = Zeroizing::new(raw_sessions.to_vec());
    let anon_refs: BTreeSet<&str> = anonymous_peers.iter().map(String::as_str).collect();
    let mut anon_diff = if !anon_refs.is_empty() {
        ingest::mask_unregistered_peers(vault, &mut sessions, &anon_refs)?
    } else {
        Vec::new()
    };
    let (prepared, mut diff) =
        PreparedCompilation::prepare_with_prompt(vault, perspective, &sessions, custom_prompt)?;
    if !anon_diff.is_empty() {
        diff.append(&mut anon_diff);
        diff.sort_by_key(|row| (row.session_index, row.hit.start_byte));
    }
    Ok((prepared, diff))
}

/// Runs a single request through `PrivacyGateway` + ephemeral `Queue::in_memory()` and returns
/// the **protected (redacted)** compilation text (NEVER rehydrated plaintext!) so intermediate
/// outputs can safely enter later synthesis steps without leaking raw entities or secrets.
fn run_redacted_step(
    vault: &Vault,
    backend: &dyn InferenceBackend,
    prepared: &PreparedCompilation,
    lease_ms: Option<i64>,
) -> Result<Compilation> {
    let mut queue = Queue::in_memory()?;
    let id = queue.enqueue(prepared)?;
    if let Some(lease_ms) = lease_ms {
        queue.drain_with_lease(vault, backend, lease_ms)?;
    } else {
        queue.drain(vault, backend)?;
    }
    // Load result via vault and immediately re-protect so NO plaintext can ever propagate
    // into intermediate synthesis prompts or logs (RFC-001 §7.2(5)).
    let Some(mut report) = queue.result(id, vault)? else {
        let job = queue
            .job(id)?
            .ok_or_else(|| anyhow!("layered compilation step {id} missing"))?;
        let reason = job.last_error.as_deref().unwrap_or("result is not ready");
        bail!(
            "layered compilation step {id} is {:?} ({reason})",
            job.state
        );
    };
    // Re-redact immediately using the Vault redactor so pseudonyms and [SECRET] stay masked.
    match &mut report {
        Compilation::Daily {
            main_work,
            problems,
            side_tracks,
        } => {
            for s in main_work
                .iter_mut()
                .chain(problems.iter_mut())
                .chain(side_tracks.iter_mut())
            {
                *s = vault.protect(s)?.text;
            }
        }
        Compilation::Weekly {
            summary,
            highlights,
            commitments,
        } => {
            *summary = vault.protect(summary)?.text;
            for s in highlights.iter_mut().chain(commitments.iter_mut()) {
                *s = vault.protect(s)?.text;
            }
        }
        Compilation::Handoff {
            status,
            next_steps,
            open_questions,
        } => {
            *status = vault.protect(status)?.text;
            for s in next_steps.iter_mut().chain(open_questions.iter_mut()) {
                *s = vault.protect(s)?.text;
            }
        }
    }
    Ok(report)
}

fn format_intermediate_summary(label: &str, comp: &Compilation) -> String {
    let mut out = format!("[{label}]");
    for line in compilation_text_lines(comp) {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let _ = write!(out, "\n- {trimmed}");
        }
    }
    out
}

/// Runs the final synthesis step through `PrivacyGateway` + `Queue::in_memory()` and returns
/// the rehydrated final `Compilation` ready to persist into `memory.sqlite3`.
fn run_final_step(
    vault: &Vault,
    backend: &dyn InferenceBackend,
    prepared: &PreparedCompilation,
    lease_ms: Option<i64>,
) -> Result<Compilation> {
    let mut queue = Queue::in_memory()?;
    let id = queue.enqueue(prepared)?;
    if let Some(lease_ms) = lease_ms {
        queue.drain_with_lease(vault, backend, lease_ms)?;
    } else {
        queue.drain(vault, backend)?;
    }
    let Some(report) = queue.result(id, vault)? else {
        let job = queue
            .job(id)?
            .ok_or_else(|| anyhow!("final compilation job {id} missing"))?;
        let reason = job.last_error.as_deref().unwrap_or("result is not ready");
        bail!("final compilation job {id} is {:?} ({reason})", job.state);
    };
    Ok(report)
}

/// Compiles memories in range using RFC-001 §7.2 layered summaries & evidence back-check:
/// - Fast path: single-pass when redacted input fits inside `TokenBudget`.
/// - Layered path: strict §8.4 reuse check, gap detection & temporary segment gap filling,
///   chronological partitioning + semantic oversized-commit splitting preserving intact
///   `[P1]` / `[PROJ_1]` / `[SECRET]` tokens, local evidence back-check, hierarchical reduce
///   if needed, and pre-send/pre-save cancellation + `destructive_revision` + `privacy_revision`
///   checks between EVERY step.
pub fn compile_layered_in_range(
    store: &MemoryStore,
    vault: &mut Vault,
    backend: &dyn InferenceBackend,
    options: LayeredSummaryOptions<'_>,
    audit: impl FnOnce(&[SessionDiff]) -> Result<()>,
    on_progress: impl FnMut(SummaryProgress),
) -> Result<LayeredSummaryResult> {
    compile_layered_with_slices(store, vault, backend, options, &[], audit, on_progress)
}

/// Same as [`compile_layered_in_range`], additionally accepting pre-validated covered sub-interval
/// slices (e.g. a verified 00:00..21:00 daily summary while filling a 21:01..23:59 gap for a
/// weekly report without publishing standalone daily reports).
pub fn compile_layered_with_slices(
    store: &MemoryStore,
    vault: &mut Vault,
    backend: &dyn InferenceBackend,
    options: LayeredSummaryOptions<'_>,
    preverified_slices: &[VerifiedSummarySlice],
    audit: impl FnOnce(&[SessionDiff]) -> Result<()>,
    mut on_progress: impl FnMut(SummaryProgress),
) -> Result<LayeredSummaryResult> {
    let revisions = store.revisions()?;
    let expected_destructive_revision = options
        .expected_destructive_revision
        .unwrap_or(revisions.destructive_revision);
    let expected_privacy_revision = match options.privacy_revision {
        Some(rev) => rev,
        None => vault.privacy_revision()?,
    };
    let current_revisions = RevisionSnapshot {
        source_revision: revisions.source_revision,
        destructive_revision: expected_destructive_revision,
        privacy_revision: expected_privacy_revision,
    };

    check_step_valid(
        store,
        vault,
        options.cancel_flag,
        expected_destructive_revision,
        expected_privacy_revision,
    )?;

    let stored_commits =
        store.active_commits_in_range(options.range.since_ms, options.range.until_ms, None)?;
    ensure!(!stored_commits.is_empty(), "no active memories to compile");
    let req_start_ms = options
        .range
        .since_ms
        .unwrap_or_else(|| stored_commits.first().unwrap().timestamp_ms);
    let req_end_ms = options
        .range
        .until_ms
        .unwrap_or_else(|| stored_commits.last().unwrap().timestamp_ms);
    ensure!(req_start_ms <= req_end_ms, "invalid compilation range");

    let stored_dwells = store.focus_dwells_in_range(Some(req_start_ms), Some(req_end_ms), None)?;
    let valid_commit_ids: BTreeSet<i64> = stored_commits.iter().map(|c| c.id).collect();
    let anonymous_peers = register_or_collect_anonymous_peers(
        vault,
        &stored_commits,
        &stored_dwells,
        options.register_peers,
    )?;
    // Re-snapshot privacy_revision AFTER any peer registration in this run so subsequent steps
    // catch external vault mutations made concurrently while compiling.
    let expected_privacy_revision = vault.privacy_revision()?;
    let current_revisions = RevisionSnapshot {
        privacy_revision: expected_privacy_revision,
        ..current_revisions
    };

    let req_scope = SummaryScope {
        range_start_ms: req_start_ms,
        range_end_ms: req_end_ms,
        tz_name: options.tz_name.to_owned(),
        project_filter: options.project_filter.map(str::to_owned),
        perspective: options.perspective,
        backend_kind: options.backend_kind.to_owned(),
        service_identity: options.service_identity.map(str::to_owned),
        model_id: options.model_id.map(str::to_owned),
        prompt_version: options.prompt_version.to_owned(),
    };

    // Fast path: direct single-pass compilation when redacted input fits inside TokenBudget.
    let captured: Vec<CapturedCommit> = stored_commits
        .iter()
        .map(|c| CapturedCommit {
            timestamp_ms: c.timestamp_ms,
            dwell_ms: c.dwell_ms,
            process_name: c.app.clone(),
            window_title: c.window_title.clone(),
            peer_name: c.peer_name.clone(),
            session_id: c.session_id,
            origin: c.origin.clone(),
            reason: c.reason.clone(),
            text: c.text.clone(),
        })
        .collect();
    let mut direct_sessions = ingest::format_sessions(&captured);
    if !stored_dwells.is_empty() {
        direct_sessions.push(format_focus_dwells(&stored_dwells));
    }
    let (direct_prepared, direct_diff) = prepare_protected_request(
        vault,
        options.perspective,
        &direct_sessions,
        &anonymous_peers,
        options.custom_prompt,
    )?;
    let direct_tokens = estimate_prepared_input_tokens(&direct_prepared, None, options.tokenizer)?;
    let allowed_tokens = options.budget.allowed_input_tokens();

    if direct_tokens <= allowed_tokens && preverified_slices.is_empty() {
        check_step_valid(
            store,
            vault,
            options.cancel_flag,
            expected_destructive_revision,
            expected_privacy_revision,
        )?;
        on_progress(SummaryProgress {
            chunk_index: 0,
            chunk_total: 1,
            stage: SummaryStage::Direct,
            coverage_gaps: Vec::new(),
            detail: "direct single-pass compilation".into(),
        });
        audit(&direct_diff)?;
        let report = run_final_step(vault, backend, &direct_prepared, options.lease_ms)?;
        check_step_valid(
            store,
            vault,
            options.cancel_flag,
            expected_destructive_revision,
            expected_privacy_revision,
        )?;
        let source_commit_ids: Vec<i64> = stored_commits.iter().map(|c| c.id).collect();
        let source_dwell_ids: Vec<i64> = stored_dwells.iter().map(|d| d.id).collect();
        let provenance = CompilationProvenance {
            range_start_ms: Some(req_start_ms),
            range_end_ms: Some(req_end_ms),
            tz_name: Some(options.tz_name.to_owned()),
            project_filter: options.project_filter.map(str::to_owned),
            is_complete: true,
            backend_kind: options.backend_kind.to_owned(),
            service_identity: options.service_identity.map(str::to_owned),
            model_id: options.model_id.map(str::to_owned),
            prompt_version: Some(options.prompt_version.to_owned()),
            privacy_revision: Some(expected_privacy_revision),
            source_revision: Some(revisions.source_revision),
            source_commit_ids: source_commit_ids.clone(),
            source_dwell_ids: source_dwell_ids.clone(),
            parent_summary_ids: Vec::new(),
        };
        let saved = store.save_compilation_with_provenance(
            unix_time_ms(),
            source_commit_ids.len(),
            &report,
            &provenance,
            Some(expected_destructive_revision),
        )?;
        on_progress(SummaryProgress {
            chunk_index: 1,
            chunk_total: 1,
            stage: SummaryStage::Complete,
            coverage_gaps: Vec::new(),
            detail: "completed direct compilation".into(),
        });
        return Ok(LayeredSummaryResult {
            compilation: saved,
            coverage: CoverageReport {
                covered_intervals: vec![TimeInterval {
                    start_ms: req_start_ms,
                    end_ms: req_end_ms,
                }],
                coverage_gaps: Vec::new(),
                reused_summary_ids: Vec::new(),
                evidence_commit_ids: source_commit_ids,
                evidence_dwell_ids: source_dwell_ids,
                is_complete: true,
            },
            chunk_count: 1,
            used_layered: false,
        });
    }

    // Layered path (RFC-001 §7.2).
    on_progress(SummaryProgress {
        chunk_index: 0,
        chunk_total: 1,
        stage: SummaryStage::Partitioning,
        coverage_gaps: Vec::new(),
        detail: "partitioning range and verifying reusable summaries".into(),
    });
    audit(&direct_diff)?;

    let mut reused_summary_ids: Vec<i64> = Vec::new();
    let mut covered_intervals: Vec<TimeInterval> = Vec::new();
    let mut intermediate_blocks: Vec<String> = Vec::new();
    let mut intermediate_compilations: Vec<Compilation> = Vec::new();
    let mut evidence_commit_ids: BTreeSet<i64> = BTreeSet::new();
    let mut evidence_dwell_ids: BTreeSet<i64> = BTreeSet::new();

    // 1. Accept strictly validated caller-provided summary slices (never out-of-range or empty).
    for slice in preverified_slices {
        if slice.interval.start_ms < req_start_ms
            || slice.interval.end_ms > req_end_ms
            || slice.interval.end_ms < slice.interval.start_ms
        {
            continue;
        }
        if slice
            .commit_ids
            .iter()
            .any(|id| !valid_commit_ids.contains(id))
        {
            continue;
        }
        let redacted = vault.protect(&slice.redacted_text)?.text;
        covered_intervals.push(slice.interval);
        reused_summary_ids.push(slice.compilation_id);
        evidence_commit_ids.extend(slice.commit_ids.iter().copied());
        evidence_dwell_ids.extend(slice.dwell_ids.iter().copied());
        intermediate_blocks.push(format!(
            "[已验证摘要 {}..{}]\n{}",
            slice.interval.start_ms, slice.interval.end_ms, redacted
        ));
    }

    // 2. Check stored compilations strictly via §8.4 `can_reuse_summary`.
    if options.allow_reuse {
        let candidates = store.compilations_in_range(
            Some(req_start_ms),
            Some(req_end_ms),
            Some(options.perspective),
        )?;
        for comp in candidates {
            if reused_summary_ids.contains(&comp.id) {
                continue;
            }
            if can_reuse_summary(
                &comp,
                &req_scope,
                current_revisions,
                Some(&valid_commit_ids),
            )
            .is_ok()
                && let (Some(s), Some(e)) = (comp.range_start_ms, comp.range_end_ms)
            {
                let iv = TimeInterval {
                    start_ms: s,
                    end_ms: e,
                };
                // Skip if interval is already fully covered.
                if compute_uncovered_intervals(iv.start_ms, iv.end_ms, &covered_intervals)
                    .is_empty()
                {
                    continue;
                }
                let protected_md = vault.protect(&comp.report_markdown)?.text;
                let cids: Vec<i64> = comp
                    .source_commit_ids_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default();
                let dids: Vec<i64> = comp
                    .source_dwell_ids_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default();
                covered_intervals.push(iv);
                reused_summary_ids.push(comp.id);
                evidence_commit_ids.extend(cids);
                evidence_dwell_ids.extend(dids);
                intermediate_blocks.push(format!(
                    "[复用摘要 #{}: {}..{}]\n{}",
                    comp.id, iv.start_ms, iv.end_ms, protected_md
                ));
            }
        }
    }

    // 3. Compute uncovered sub-intervals and partition raw commits strictly inside gaps.
    let gap_intervals = compute_uncovered_intervals(req_start_ms, req_end_ms, &covered_intervals);
    let is_gap_fill = !covered_intervals.is_empty();
    let gap_commits: Vec<StoredCommit> = stored_commits
        .into_iter()
        .filter(|c| {
            gap_intervals
                .iter()
                .any(|iv| iv.contains_ms(c.timestamp_ms))
        })
        .collect();
    let gap_dwells: Vec<StoredFocusDwell> = stored_dwells
        .into_iter()
        .filter(|d| gap_intervals.iter().any(|iv| iv.contains_ms(d.ended_at_ms)))
        .collect();

    let chunk_body_budget =
        chunk_body_token_budget(&options.budget, options.custom_prompt, options.tokenizer);
    let chunks = partition_commits_chronologically(
        &gap_commits,
        &gap_dwells,
        chunk_body_budget,
        options.tz_offset_ms,
        options.tokenizer,
        is_gap_fill,
    );
    let chunk_total = chunks.len();
    let mut coverage_gaps: Vec<TimeInterval> = Vec::new();
    let mut segment_errors: Vec<String> = Vec::new();
    let mut completed_chunks = 0usize;

    // 4. Execute each chunk as a temporary segment summary (NEVER saved as standalone report).
    for (idx, chunk) in chunks.iter().enumerate() {
        if let Err(err) = check_step_valid(
            store,
            vault,
            options.cancel_flag,
            expected_destructive_revision,
            expected_privacy_revision,
        ) {
            on_progress(SummaryProgress {
                chunk_index: idx,
                chunk_total,
                stage: if err.downcast_ref::<SummaryCancelled>().is_some() {
                    SummaryStage::Cancelled
                } else {
                    SummaryStage::Invalidated
                },
                coverage_gaps: coverage_gaps.clone(),
                detail: err.to_string(),
            });
            return Err(err);
        }
        on_progress(SummaryProgress {
            chunk_index: idx,
            chunk_total,
            stage: if chunk.is_gap_fill {
                SummaryStage::GapFill
            } else {
                SummaryStage::ChunkSummary
            },
            coverage_gaps: coverage_gaps.clone(),
            detail: format!(
                "summarizing segment {}/{} ({})",
                idx + 1,
                chunk_total,
                chunk.local_date
            ),
        });

        // Re-verify active commits for this chunk strictly from the store so deleted commits can
        // never re-enter the model via cached chunks.
        let live_ids: BTreeSet<i64> = store
            .active_commits_in_range(Some(chunk.range_start_ms), Some(chunk.range_end_ms), None)?
            .into_iter()
            .map(|c| c.id)
            .collect();
        if chunk.commit_ids.iter().any(|id| !live_ids.contains(id)) {
            on_progress(SummaryProgress {
                chunk_index: idx,
                chunk_total,
                stage: SummaryStage::Invalidated,
                coverage_gaps: coverage_gaps.clone(),
                detail: "chunk source commits changed before send".into(),
            });
            return Err(StaleDestructiveRevision {
                expected: expected_destructive_revision,
                actual: store.revisions()?.destructive_revision,
            }
            .into());
        }

        let (chunk_prepared, _) = prepare_protected_request(
            vault,
            options.perspective,
            &chunk.sessions,
            &anonymous_peers,
            options.custom_prompt,
        )?;
        let stage = if chunk.is_gap_fill {
            SummaryStage::GapFill
        } else {
            SummaryStage::ChunkSummary
        };
        match run_redacted_step(vault, backend, &chunk_prepared, options.lease_ms) {
            Ok(seg_comp) => {
                completed_chunks += 1;
                covered_intervals.push(TimeInterval {
                    start_ms: chunk.range_start_ms,
                    end_ms: chunk.range_end_ms,
                });
                evidence_commit_ids.extend(chunk.commit_ids.iter().copied());
                evidence_dwell_ids.extend(chunk.dwell_ids.iter().copied());
                let label = if chunk.is_gap_fill {
                    format!(
                        "缺口补齐段 {}/{} {} ({}..{})",
                        idx + 1,
                        chunk_total,
                        chunk.local_date,
                        chunk.range_start_ms,
                        chunk.range_end_ms
                    )
                } else {
                    format!(
                        "分段摘要 {}/{} {} ({}..{})",
                        idx + 1,
                        chunk_total,
                        chunk.local_date,
                        chunk.range_start_ms,
                        chunk.range_end_ms
                    )
                };
                intermediate_blocks.push(format_intermediate_summary(&label, &seg_comp));
                intermediate_compilations.push(seg_comp);
                on_progress(SummaryProgress {
                    chunk_index: idx + 1,
                    chunk_total,
                    stage,
                    coverage_gaps: coverage_gaps.clone(),
                    detail: format!(
                        "completed segment {}/{} ({})",
                        idx + 1,
                        chunk_total,
                        chunk.local_date
                    ),
                });
            }
            Err(err) => {
                if is_abort_error(&err) {
                    return Err(err);
                }
                if options
                    .cancel_flag
                    .is_some_and(|flag| flag.load(Ordering::Acquire))
                {
                    let cancel_err: anyhow::Error = SummaryCancelled.into();
                    on_progress(SummaryProgress {
                        chunk_index: idx,
                        chunk_total,
                        stage: SummaryStage::Cancelled,
                        coverage_gaps: coverage_gaps.clone(),
                        detail: cancel_err.to_string(),
                    });
                    return Err(cancel_err);
                }
                let reason = extract_segment_error_reason(&err);
                segment_errors.push(reason.clone());
                coverage_gaps.push(TimeInterval {
                    start_ms: chunk.range_start_ms,
                    end_ms: chunk.range_end_ms,
                });
                on_progress(SummaryProgress {
                    chunk_index: idx + 1,
                    chunk_total,
                    stage,
                    coverage_gaps: coverage_gaps.clone(),
                    detail: format!("segment {}/{} failed ({reason})", idx + 1, chunk_total),
                });
            }
        }
    }

    if completed_chunks == 0 && reused_summary_ids.is_empty() {
        let detail = summarize_segment_errors(&segment_errors);
        if detail.is_empty() {
            bail!("all layered summary segments failed; refusing to save empty report");
        }
        bail!("all layered summary segments failed ({detail}); refusing to save empty report");
    }

    // 5. Local evidence back-check strictly within [req_start_ms, req_end_ms].
    check_step_valid(
        store,
        vault,
        options.cancel_flag,
        expected_destructive_revision,
        expected_privacy_revision,
    )?;
    on_progress(SummaryProgress {
        chunk_index: chunk_total,
        chunk_total,
        stage: SummaryStage::EvidenceBackCheck,
        coverage_gaps: coverage_gaps.clone(),
        detail: "retrieving in-scope raw evidence for clues".into(),
    });
    let clues = extract_evidence_clues(&intermediate_compilations);
    let (back_commits, back_dwells) = retrieve_evidence_for_clues(
        store,
        &clues,
        req_start_ms,
        req_end_ms,
        MAX_BACK_CHECK_COMMITS,
        MAX_BACK_CHECK_DWELLS,
    )?;
    let mut back_check_blocks: Vec<String> = Vec::new();
    for bc in &back_commits {
        let local_date = resolve_local_date_label(bc.timestamp_ms, options.tz_offset_ms);
        let peer = bc.peer_name.as_deref().unwrap_or(&bc.app);
        back_check_blocks.push(format!(
            "[回查证据 #{} | {local_date} | {peer}]\n- {}",
            bc.id,
            bc.text.trim()
        ));
    }
    if !back_dwells.is_empty() {
        back_check_blocks.push(format_focus_dwells(&back_dwells));
    }
    evidence_commit_ids.extend(back_commits.iter().map(|c| c.id));
    evidence_dwell_ids.extend(back_dwells.iter().map(|d| d.id));

    // 6. Hierarchical reduce if intermediate summaries alone exceed synthesis budget.
    let mut reduce_round = 0usize;
    let mut current_blocks = intermediate_blocks;
    while reduce_round < MAX_REDUCE_ROUNDS {
        let (probe, _) = prepare_protected_request(
            vault,
            options.perspective,
            &current_blocks,
            &anonymous_peers,
            options.custom_prompt,
        )?;
        if estimate_prepared_input_tokens(&probe, None, options.tokenizer)? <= allowed_tokens
            || current_blocks.len() <= 1
        {
            break;
        }
        reduce_round += 1;
        let mut next_blocks = Vec::new();
        let mut group = Vec::new();
        let mut group_tokens = 0usize;
        let target_group_tokens = chunk_body_budget;
        for block in current_blocks {
            let cost =
                count_tokens(&block, options.tokenizer).saturating_add(PER_SESSION_FRAMING_TOKENS);
            if !group.is_empty() && group_tokens.saturating_add(cost) > target_group_tokens {
                check_step_valid(
                    store,
                    vault,
                    options.cancel_flag,
                    expected_destructive_revision,
                    expected_privacy_revision,
                )?;
                on_progress(SummaryProgress {
                    chunk_index: chunk_total,
                    chunk_total,
                    stage: SummaryStage::Reduce,
                    coverage_gaps: coverage_gaps.clone(),
                    detail: format!("reducing intermediate summaries (round {reduce_round})"),
                });
                let (rp, _) = prepare_protected_request(
                    vault,
                    options.perspective,
                    &group,
                    &anonymous_peers,
                    options.custom_prompt,
                )?;
                let rc = run_redacted_step(vault, backend, &rp, options.lease_ms)?;
                next_blocks.push(format_intermediate_summary(
                    &format!("归并摘要 R{reduce_round}-{}", next_blocks.len() + 1),
                    &rc,
                ));
                group.clear();
                group_tokens = 0;
            }
            group_tokens = group_tokens.saturating_add(cost);
            group.push(block);
        }
        if !group.is_empty() {
            if group.len() == 1 {
                next_blocks.push(group.pop().unwrap());
            } else {
                check_step_valid(
                    store,
                    vault,
                    options.cancel_flag,
                    expected_destructive_revision,
                    expected_privacy_revision,
                )?;
                let (rp, _) = prepare_protected_request(
                    vault,
                    options.perspective,
                    &group,
                    &anonymous_peers,
                    options.custom_prompt,
                )?;
                let rc = run_redacted_step(vault, backend, &rp, options.lease_ms)?;
                next_blocks.push(format_intermediate_summary(
                    &format!("归并摘要 R{reduce_round}-{}", next_blocks.len() + 1),
                    &rc,
                ));
            }
        }
        current_blocks = next_blocks;
    }

    // 7. Build final synthesis sessions: ALL intermediate summaries + fitting evidence back-check.
    let mut synthesis_sessions = current_blocks;
    for evidence_block in back_check_blocks {
        synthesis_sessions.push(evidence_block);
        let (probe, _) = prepare_protected_request(
            vault,
            options.perspective,
            &synthesis_sessions,
            &anonymous_peers,
            options.custom_prompt,
        )?;
        if estimate_prepared_input_tokens(&probe, None, options.tokenizer)? > allowed_tokens {
            synthesis_sessions.pop();
            break;
        }
    }

    check_step_valid(
        store,
        vault,
        options.cancel_flag,
        expected_destructive_revision,
        expected_privacy_revision,
    )?;
    on_progress(SummaryProgress {
        chunk_index: chunk_total,
        chunk_total,
        stage: SummaryStage::Synthesis,
        coverage_gaps: coverage_gaps.clone(),
        detail: "synthesizing final layered report".into(),
    });

    let (synth_prepared, _) = prepare_protected_request(
        vault,
        options.perspective,
        &synthesis_sessions,
        &anonymous_peers,
        options.custom_prompt,
    )?;
    let synth_tokens = estimate_prepared_input_tokens(&synth_prepared, None, options.tokenizer)?;
    ensure!(
        synth_tokens <= allowed_tokens,
        "layered synthesis input still exceeds hard token budget ({synth_tokens} > {allowed_tokens})"
    );

    let report = run_final_step(vault, backend, &synth_prepared, options.lease_ms)?;

    // Final pre-save invalidation & cancellation check (RFC-001 §8.4).
    check_step_valid(
        store,
        vault,
        options.cancel_flag,
        expected_destructive_revision,
        expected_privacy_revision,
    )?;

    // Merge contiguous covered intervals for clean provenance reporting.
    let final_remaining_gaps =
        compute_uncovered_intervals(req_start_ms, req_end_ms, &covered_intervals);
    // Note: gaps between sparse commit timestamps are NOT missing coverage unless a chunk failed.
    let is_complete = coverage_gaps.is_empty();
    let final_evidence_commits: Vec<i64> = evidence_commit_ids.into_iter().collect();
    let final_evidence_dwells: Vec<i64> = evidence_dwell_ids.into_iter().collect();

    let provenance = CompilationProvenance {
        range_start_ms: Some(req_start_ms),
        range_end_ms: Some(req_end_ms),
        tz_name: Some(options.tz_name.to_owned()),
        project_filter: options.project_filter.map(str::to_owned),
        is_complete,
        backend_kind: options.backend_kind.to_owned(),
        service_identity: options.service_identity.map(str::to_owned),
        model_id: options.model_id.map(str::to_owned),
        prompt_version: Some(options.prompt_version.to_owned()),
        privacy_revision: Some(expected_privacy_revision),
        source_revision: Some(revisions.source_revision),
        source_commit_ids: final_evidence_commits.clone(),
        source_dwell_ids: final_evidence_dwells.clone(),
        parent_summary_ids: reused_summary_ids.clone(),
    };
    let saved = store.save_compilation_with_provenance(
        unix_time_ms(),
        final_evidence_commits.len(),
        &report,
        &provenance,
        Some(expected_destructive_revision),
    )?;

    on_progress(SummaryProgress {
        chunk_index: chunk_total,
        chunk_total,
        stage: SummaryStage::Complete,
        coverage_gaps: coverage_gaps.clone(),
        detail: if is_complete {
            "completed layered summary".into()
        } else {
            format!("completed with {} coverage gap(s)", coverage_gaps.len())
        },
    });

    let _ = final_remaining_gaps;
    Ok(LayeredSummaryResult {
        compilation: saved,
        coverage: CoverageReport {
            covered_intervals,
            coverage_gaps,
            reused_summary_ids,
            evidence_commit_ids: final_evidence_commits,
            evidence_dwell_ids: final_evidence_dwells,
            is_complete,
        },
        chunk_count: chunk_total,
        used_layered: true,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::store::NewCommit;
    use typeriary_poc_privacy_gateway::gateway::{BackendError, BackendResult, MockBackend};

    fn make_commit(ts: u64, peer: Option<&str>, text: &str) -> NewCommit {
        NewCommit {
            timestamp_ms: ts,
            dwell_ms: None,
            app: "Weixin.exe".into(),
            window_title: "项目群".into(),
            peer_name: peer.map(str::to_owned),
            session_id: 1,
            origin: "Typing".into(),
            reason: "SendClear".into(),
            text: text.into(),
        }
    }

    #[test]
    fn oversized_single_commit_semantic_split_preserves_intact_tokens_and_utf8() {
        let mut text = String::new();
        for i in 0..40 {
            let _ = write!(
                text,
                "第{i}句：和[P1]确认[PROJ_12]方案，密钥[SECRET]不能泄露。"
            );
        }
        let parts = split_text_preserving_tokens(&text, 90, None);
        assert!(
            parts.len() > 2,
            "expected multiple split chunks, got {}",
            parts.len()
        );
        let rejoined = parts.concat();
        assert_eq!(rejoined, text, "split must not drop or alter characters");
        for part in &parts {
            // No broken bracket placeholders anywhere in any piece.
            assert_eq!(
                part.matches('[').count(),
                part.matches(']').count(),
                "placeholder split in piece: {part}"
            );
            assert!(
                !part.contains("[PR") || part.contains("[PROJ_12]"),
                "broken [PROJ_12] in piece: {part}"
            );
            assert!(
                !part.contains("[SEC") || part.contains("[SECRET]"),
                "broken [SECRET] in piece: {part}"
            );
        }
        // Indivisible token larger than max_tokens stays intact without panic.
        let tiny = split_text_preserving_tokens("[PROJ_999]", 2, None);
        assert_eq!(tiny, vec!["[PROJ_999]"]);
    }

    #[test]
    fn compute_uncovered_intervals_handles_adjacent_and_late_evening_gaps() {
        // 00:00..21:00 covered leaves exact 21:00+1..23:59:59.999 gap without double-counting endpoint.
        let day_start = 1_000_000u64;
        let twenty_one_h = day_start + 21 * 3_600_000;
        let day_end = day_start + 86_400_000 - 1;
        let gaps = compute_uncovered_intervals(
            day_start,
            day_end,
            &[TimeInterval {
                start_ms: day_start,
                end_ms: twenty_one_h,
            }],
        );
        assert_eq!(
            gaps,
            vec![TimeInterval {
                start_ms: twenty_one_h + 1,
                end_ms: day_end
            }]
        );

        // Adjacent intervals merge cleanly with zero gap.
        let none = compute_uncovered_intervals(
            10,
            30,
            &[
                TimeInterval {
                    start_ms: 10,
                    end_ms: 20,
                },
                TimeInterval {
                    start_ms: 21,
                    end_ms: 30,
                },
            ],
        );
        assert!(none.is_empty());

        // Out-of-range slices are ignored.
        let full = compute_uncovered_intervals(
            100,
            200,
            &[
                TimeInterval {
                    start_ms: 0,
                    end_ms: 99,
                },
                TimeInterval {
                    start_ms: 201,
                    end_ms: 300,
                },
            ],
        );
        assert_eq!(
            full,
            vec![TimeInterval {
                start_ms: 100,
                end_ms: 200
            }]
        );
    }

    #[test]
    fn can_reuse_summary_rejects_every_ineligible_case() -> Result<()> {
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        store.insert_commit(&make_commit(100, Some("甲"), "记录"))?;
        let revs = store.revisions()?;
        let vault = Vault::in_memory(&Vault::generate_key())?;
        let priv_rev = vault.privacy_revision()?;
        let snapshot = RevisionSnapshot {
            source_revision: revs.source_revision,
            destructive_revision: revs.destructive_revision,
            privacy_revision: priv_rev,
        };
        let valid_ids: BTreeSet<i64> = [1].into_iter().collect();
        let scope = SummaryScope {
            range_start_ms: 50,
            range_end_ms: 500,
            tz_name: "local".into(),
            project_filter: None,
            perspective: Perspective::Weekly,
            backend_kind: "builtin_local".into(),
            service_identity: Some("builtin:gen1".into()),
            model_id: Some("qwen3.5-9b".into()),
            prompt_version: PROMPT_VERSION_PHASE2.into(),
        };
        let good_prov = CompilationProvenance {
            range_start_ms: Some(100),
            range_end_ms: Some(400),
            tz_name: Some("local".into()),
            project_filter: None,
            is_complete: true,
            backend_kind: "builtin_local".into(),
            service_identity: Some("builtin:gen1".into()),
            model_id: Some("qwen3.5-9b".into()),
            prompt_version: Some(PROMPT_VERSION_PHASE2.into()),
            privacy_revision: Some(priv_rev),
            source_revision: Some(revs.source_revision),
            source_commit_ids: vec![1],
            source_dwell_ids: Vec::new(),
            parent_summary_ids: Vec::new(),
        };
        let sample = Compilation::Weekly {
            summary: "ok".into(),
            highlights: vec![],
            commitments: vec![],
        };
        let good = store.save_compilation_with_provenance(500, 1, &sample, &good_prov, None)?;
        assert_eq!(
            can_reuse_summary(&good, &scope, snapshot, Some(&valid_ids)),
            Ok(())
        );

        let check = |mutated: CompilationProvenance,
                     edit: Option<&str>,
                     persp: Perspective,
                     expected: ReuseRejection|
         -> Result<()> {
            let comp = match persp {
                Perspective::Daily => Compilation::Daily {
                    main_work: vec!["x".into()],
                    problems: vec![],
                    side_tracks: vec![],
                },
                Perspective::Weekly => Compilation::Weekly {
                    summary: "x".into(),
                    highlights: vec![],
                    commitments: vec![],
                },
                Perspective::Handoff => Compilation::Handoff {
                    status: "x".into(),
                    next_steps: vec![],
                    open_questions: vec![],
                },
            };
            let mut saved =
                store.save_compilation_with_provenance(500, 1, &comp, &mutated, None)?;
            if let Some(e) = edit {
                saved = store
                    .update_compilation_edited_markdown(saved.id, Some(e))?
                    .unwrap();
            }
            assert_eq!(
                can_reuse_summary(&saved, &scope, snapshot, Some(&valid_ids)),
                Err(expected),
                "case failed for {:?}",
                mutated.backend_kind
            );
            Ok(())
        };

        check(
            CompilationProvenance {
                backend_kind: "offline_mock".into(),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::BackendOfflineMock,
        )?;
        check(
            CompilationProvenance {
                backend_kind: "unknown".into(),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::BackendUnknown,
        )?;
        check(
            good_prov.clone(),
            Some("用户手改正文"),
            Perspective::Weekly,
            ReuseRejection::UserEdited,
        )?;
        check(
            CompilationProvenance {
                is_complete: false,
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::Incomplete,
        )?;
        check(
            CompilationProvenance {
                range_start_ms: Some(10),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::OutOfRange,
        )?;
        check(
            CompilationProvenance {
                range_end_ms: Some(900),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::OutOfRange,
        )?;
        check(
            CompilationProvenance {
                prompt_version: Some("old-v0".into()),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::PromptVersionMismatch,
        )?;
        check(
            CompilationProvenance {
                privacy_revision: Some(priv_rev + 1),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::PrivacyRevisionMismatch,
        )?;
        check(
            CompilationProvenance {
                source_revision: Some(revs.source_revision.saturating_sub(1)),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::SourceRevisionStale,
        )?;
        check(
            CompilationProvenance {
                service_identity: Some("other:service".into()),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::ServiceIdentityMismatch,
        )?;
        check(
            CompilationProvenance {
                model_id: Some("other-model".into()),
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::ModelIdMismatch,
        )?;
        check(
            good_prov.clone(),
            None,
            Perspective::Daily,
            ReuseRejection::PerspectiveMismatch,
        )?;
        check(
            CompilationProvenance {
                source_commit_ids: vec![999],
                ..good_prov.clone()
            },
            None,
            Perspective::Weekly,
            ReuseRejection::InvalidSourceRefs,
        )?;
        check(
            CompilationProvenance {
                prompt_version: None,
                ..good_prov
            },
            None,
            Perspective::Weekly,
            ReuseRejection::MissingMetadata,
        )?;
        Ok(())
    }

    #[test]
    fn layered_summary_preserves_early_week_decision_and_late_week_revision_without_plaintext_leak()
    -> Result<()> {
        struct RecordingBackend {
            seen_requests: Arc<Mutex<Vec<String>>>,
        }
        impl InferenceBackend for RecordingBackend {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                let joined = request.sessions().join("\n");
                self.seen_requests.lock().unwrap().push(joined.clone());
                let highlights: Vec<String> = request
                    .sessions()
                    .iter()
                    .flat_map(|s| s.lines())
                    .filter(|l| {
                        l.contains("DECISION_ALPHA")
                            || l.contains("REVISION_BETA")
                            || l.contains("分段摘要")
                            || l.contains("回查证据")
                    })
                    .take(8)
                    .map(str::to_owned)
                    .collect();
                Ok(Compilation::Weekly {
                    summary: format!("综合 {} 条线索", highlights.len()),
                    highlights,
                    commitments: vec!["同步 [P1] 跟进 [PROJ_1]".into()],
                })
            }
        }

        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let base = 1_766_534_400_000u64; // fixed Monday-like UTC epoch
        let day = 86_400_000u64;
        // Early-week decision with real person + project + secret.
        store.insert_commit(&make_commit(
            base + 1_000,
            Some("张三"),
            &format!(
                "周一 DECISION_ALPHA 决定采用星辰平台架构 sk-superSecretKey99 {}",
                "背景".repeat(80)
            ),
        ))?;
        for d in 1..5u64 {
            store.insert_commit(&make_commit(
                base + d * day,
                Some("张三"),
                &format!("周{}日常推进 {}", d + 1, "过程细节".repeat(80)),
            ))?;
        }
        // Late-week revision.
        store.insert_commit(&make_commit(
            base + 5 * day,
            Some("张三"),
            &format!(
                "周六 REVISION_BETA 将星辰平台切换为双阶段方案 {}",
                "变更".repeat(80)
            ),
        ))?;

        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        vault.register(EntityKind::Person, "张三", &[])?;
        vault.register(EntityKind::Project, "星辰平台", &[])?;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let backend = RecordingBackend {
            seen_requests: Arc::clone(&seen),
        };
        let mut progress_events = Vec::new();

        let result = compile_layered_in_range(
            &store,
            &mut vault,
            &backend,
            LayeredSummaryOptions {
                perspective: Perspective::Weekly,
                range: CompileRange {
                    since_ms: Some(base),
                    until_ms: Some(base + 6 * day),
                },
                register_peers: true,
                budget: TokenBudget::new(2_400, 384, 128),
                backend_kind: "builtin_local",
                service_identity: Some("builtin:gen1"),
                model_id: Some("qwen3.5-9b"),
                prompt_version: PROMPT_VERSION_PHASE2,
                tz_name: "UTC",
                tz_offset_ms: Some(0),
                allow_reuse: false,
                ..Default::default()
            },
            |_| Ok(()),
            |p| progress_events.push(p),
        )?;

        assert!(result.used_layered);
        assert!(result.chunk_count >= 2);
        assert!(result.coverage.is_complete);
        assert!(result.coverage.coverage_gaps.is_empty());
        assert!(
            progress_events
                .iter()
                .any(|p| p.stage == SummaryStage::EvidenceBackCheck)
        );
        assert!(
            progress_events
                .iter()
                .any(|p| p.stage == SummaryStage::Synthesis)
        );

        let all_seen = seen.lock().unwrap().join("\n---\n");
        // Both early-week decision and late-week revision reached the model.
        assert!(all_seen.contains("DECISION_ALPHA"));
        assert!(all_seen.contains("REVISION_BETA"));
        // NEVER leaked plaintext entities or raw secrets into ANY chunk or synthesis call.
        assert!(!all_seen.contains("张三"));
        assert!(!all_seen.contains("星辰平台"));
        assert!(!all_seen.contains("sk-superSecretKey99"));
        assert!(all_seen.contains("[SECRET]"));

        // Final synthesis input contains both early decision and late revision.
        let final_req = seen.lock().unwrap().last().cloned().unwrap();
        assert!(final_req.contains("DECISION_ALPHA"));
        assert!(final_req.contains("REVISION_BETA"));
        // Only the final compilation was saved (no standalone daily reports published).
        assert_eq!(store.list_compilations(None, 10)?.len(), 1);
        Ok(())
    }

    #[test]
    fn gap_filling_covers_late_evening_commits_and_marks_incomplete_on_unfilled_gap() -> Result<()>
    {
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let day_start = 1_766_534_400_000u64;
        let twenty_one_h = day_start + 21 * 3_600_000;
        let late_commit_ts = twenty_one_h + 45 * 60_000;
        let day_end = day_start + 86_400_000 - 1;
        store.insert_commit(&make_commit(day_start + 3_600_000, Some("甲"), "上午任务"))?;
        store.insert_commit(&make_commit(
            late_commit_ts,
            Some("甲"),
            "LATE_EVENING_COMMIT 晚间补充",
        ))?;

        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let slice = VerifiedSummarySlice {
            compilation_id: 42,
            interval: TimeInterval {
                start_ms: day_start,
                end_ms: twenty_one_h,
            },
            redacted_text: "上午到21点已完成核心任务".into(),
            commit_ids: vec![1],
            dwell_ids: vec![],
        };

        struct GapCheckBackend(Arc<Mutex<Vec<String>>>);
        impl InferenceBackend for GapCheckBackend {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                self.0.lock().unwrap().push(request.sessions().join("\n"));
                MockBackend::default().compile(request)
            }
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let res = compile_layered_with_slices(
            &store,
            &mut vault,
            &GapCheckBackend(Arc::clone(&seen)),
            LayeredSummaryOptions {
                perspective: Perspective::Weekly,
                range: CompileRange {
                    since_ms: Some(day_start),
                    until_ms: Some(day_end),
                },
                budget: TokenBudget::new(4_096, 512, 128),
                backend_kind: "builtin_local",
                service_identity: Some("builtin:gen1"),
                model_id: Some("qwen3.5-9b"),
                tz_name: "UTC",
                tz_offset_ms: Some(0),
                allow_reuse: false,
                ..Default::default()
            },
            std::slice::from_ref(&slice),
            |_| Ok(()),
            |_| {},
        )?;
        assert!(res.coverage.is_complete);
        assert!(res.coverage.reused_summary_ids.contains(&42));
        assert!(
            seen.lock()
                .unwrap()
                .join("\n")
                .contains("LATE_EVENING_COMMIT")
        );
        // Only the final weekly compilation is stored (no standalone daily report emitted).
        assert_eq!(store.list_compilations(None, 10)?.len(), 1);
        assert_eq!(
            store.list_compilations(Some(Perspective::Daily), 10)?.len(),
            0
        );

        // Now simulate a failing gap-fill chunk -> is_complete MUST be false & coverage_gaps populated!
        struct FailFirstGapBackend(AtomicUsize);
        impl InferenceBackend for FailFirstGapBackend {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Err(BackendError::Unavailable);
                }
                MockBackend::default().compile(request)
            }
        }
        let incomplete = compile_layered_with_slices(
            &store,
            &mut vault,
            &FailFirstGapBackend(AtomicUsize::new(0)),
            LayeredSummaryOptions {
                perspective: Perspective::Weekly,
                range: CompileRange {
                    since_ms: Some(day_start),
                    until_ms: Some(day_end),
                },
                budget: TokenBudget::new(4_096, 512, 128),
                backend_kind: "builtin_local",
                service_identity: Some("builtin:gen1"),
                model_id: Some("qwen3.5-9b"),
                tz_name: "UTC",
                tz_offset_ms: Some(0),
                allow_reuse: false,
                ..Default::default()
            },
            &[slice],
            |_| Ok(()),
            |_| {},
        )?;
        assert!(!incomplete.coverage.is_complete);
        assert!(!incomplete.compilation.is_complete);
        assert_eq!(incomplete.coverage.coverage_gaps.len(), 1);
        assert_eq!(
            incomplete.coverage.coverage_gaps[0].start_ms,
            late_commit_ts
        );
        Ok(())
    }

    #[test]
    fn cross_layer_invalidation_aborts_on_delete_and_privacy_bump_keeping_edited_markdown()
    -> Result<()> {
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let base = 1_766_534_400_000u64;
        for i in 0..4u64 {
            store.insert_commit(&make_commit(
                base + i * 86_400_000,
                Some("甲"),
                &format!("敏感条目-{i} {}", "正文内容".repeat(120)),
            ))?;
        }
        // Save a manually edited historical report — must stay untouched!
        let old = store.save_compilation_with_provenance(
            base,
            1,
            &Compilation::Daily {
                main_work: vec!["old".into()],
                problems: vec![],
                side_tracks: vec![],
            },
            &CompilationProvenance {
                backend_kind: "builtin_local".into(),
                is_complete: true,
                ..Default::default()
            },
            None,
        )?;
        store.update_compilation_edited_markdown(old.id, Some("用户手改内容-保持不变"))?;

        // Case A: commit deleted between chunk 1 and chunk 2.
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let calls = AtomicUsize::new(0);
        let store_path = dir.path().to_owned();
        struct DeleteAfterFirstChunk {
            calls: AtomicUsize,
            store_path: std::path::PathBuf,
        }
        impl InferenceBackend for DeleteAfterFirstChunk {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let mut s = MemoryStore::open(&self.store_path).unwrap();
                    let _ = s.delete_commit(4);
                }
                assert!(!request.sessions().join("\n").contains("敏感条目-3"));
                MockBackend::default().compile(request)
            }
        }
        let err = compile_layered_in_range(
            &store,
            &mut vault,
            &DeleteAfterFirstChunk { calls, store_path },
            LayeredSummaryOptions {
                perspective: Perspective::Weekly,
                range: CompileRange::all(),
                budget: TokenBudget::new(2_000, 300, 100),
                backend_kind: "builtin_local",
                service_identity: Some("builtin:gen1"),
                model_id: Some("qwen3.5-9b"),
                tz_offset_ms: Some(0),
                allow_reuse: false,
                ..Default::default()
            },
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(
            err.downcast_ref::<StaleDestructiveRevision>().is_some(),
            "expected StaleDestructiveRevision, got {err}"
        );
        // Old edited_markdown untouched and no new compilation saved!
        assert_eq!(store.list_compilations(None, 10)?.len(), 1);
        assert_eq!(
            store
                .compilation_by_id(old.id)?
                .unwrap()
                .edited_markdown
                .as_deref(),
            Some("用户手改内容-保持不变")
        );

        // Case B: privacy_revision bumped between chunk 1 and synthesis.
        let vault_path = dir.path().join("vault.sqlite3");
        let vault_key = Vault::generate_key();
        let mut vault2 = Vault::open(&vault_path, &vault_key)?;
        struct BumpPrivacyAfterFirst {
            calls: AtomicUsize,
            vault_path: std::path::PathBuf,
            key: [u8; 32],
        }
        impl InferenceBackend for BumpPrivacyAfterFirst {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, request: &PreparedCompilation) -> BackendResult<Compilation> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let mut v = Vault::open(&self.vault_path, &self.key).unwrap();
                    v.register(EntityKind::Person, "新隐私实体", &[]).unwrap();
                }
                MockBackend::default().compile(request)
            }
        }
        let err2 = compile_layered_in_range(
            &store,
            &mut vault2,
            &BumpPrivacyAfterFirst {
                calls: AtomicUsize::new(0),
                vault_path,
                key: *vault_key,
            },
            LayeredSummaryOptions {
                perspective: Perspective::Weekly,
                range: CompileRange::all(),
                budget: TokenBudget::new(2_000, 300, 100),
                backend_kind: "builtin_local",
                service_identity: Some("builtin:gen1"),
                model_id: Some("qwen3.5-9b"),
                tz_offset_ms: Some(0),
                allow_reuse: false,
                ..Default::default()
            },
            |_| Ok(()),
            |_| {},
        )
        .unwrap_err();
        assert!(
            err2.downcast_ref::<StalePrivacyRevision>().is_some(),
            "expected StalePrivacyRevision, got {err2}"
        );
        // No new compilation saved, edited_markdown still intact!
        assert_eq!(store.list_compilations(None, 10)?.len(), 1);
        assert_eq!(
            store
                .compilation_by_id(old.id)?
                .unwrap()
                .edited_markdown
                .as_deref(),
            Some("用户手改内容-保持不变")
        );
        Ok(())
    }

    #[test]
    fn all_failed_layered_segments_report_root_reason_and_all_gaps() -> Result<()> {
        struct AlwaysEmptyBackend;
        impl InferenceBackend for AlwaysEmptyBackend {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(&self, _request: &PreparedCompilation) -> BackendResult<Compilation> {
                Err(BackendError::EmptyResponse {
                    reasoning_only: false,
                })
            }
        }

        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let base = 1_798_506_000_000u64;
        for i in 0..4u64 {
            store.insert_commit(&make_commit(
                base + i * 3_600_000,
                Some("甲"),
                &format!("第{i}段工作记录 {}", "详细进展".repeat(160)),
            ))?;
        }

        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let mut progress_events = Vec::new();
        let err = compile_layered_in_range(
            &store,
            &mut vault,
            &AlwaysEmptyBackend,
            LayeredSummaryOptions {
                perspective: Perspective::Daily,
                range: CompileRange::all(),
                budget: TokenBudget::new(2_000, 300, 100),
                backend_kind: "external_local",
                service_identity: Some("strata:test"),
                model_id: Some("qwen3.5-512k"),
                tz_offset_ms: Some(0),
                allow_reuse: false,
                ..Default::default()
            },
            |_| Ok(()),
            |p| progress_events.push(p),
        )
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.contains("all layered summary segments failed"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains("empty response content"),
            "expected root segment error reason in message, got: {msg}"
        );
        let last = progress_events.last().expect("expected progress events");
        assert!(last.chunk_total >= 2);
        assert_eq!(
            last.chunk_index, last.chunk_total,
            "final progress must advance to chunk_total instead of stalling at chunk_total - 1"
        );
        assert_eq!(
            last.coverage_gaps.len(),
            last.chunk_total,
            "final progress must include every failed segment gap"
        );
        Ok(())
    }
}
