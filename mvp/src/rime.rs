use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    config::{RimeFuzzyConfig, RimeThemeMode},
    store::NewCommit,
    unix_time_ms,
};

pub const RIME_PIPE_NAME: &str = r"\\.\pipe\typeriary-rime-v1";
pub(crate) const MAX_EVENT_BYTES: usize = 64 * 1024;
pub(crate) const MAX_DRAFT_BYTES: usize = 32 * 1024;
const MAX_SUSPENDED: usize = 16;
const DRAFT_TTL: Duration = Duration::from_secs(30 * 60);
const DEDUP_WINDOW: Duration = Duration::from_secs(10);
const CLEAR_SUPPRESS_WINDOW: Duration = Duration::from_secs(2);
pub(crate) const PROCESSOR: &str = "lua_processor@*typeriary_capture";
pub(crate) const PROCESSOR_ASCII: &str = "lua_processor@*typeriary_capture_ascii";
pub(crate) const PATCH_MARKER: &str = "# typeriary-capture";
pub(crate) const FUZZY_PATCH_MARKER: &str = "# typeriary-fuzzy";
pub(crate) const CORRECTOR_TRANSLATOR: &str = "lua_translator@*typeriary_corrector";
pub(crate) const CORRECTOR_PATCH_MARKER: &str = "# typeriary-corrector";
pub(crate) const PUNCT_PATCH_MARKER: &str = "# typeriary-punct";
pub(crate) const WEASEL_STYLE_PATCH_MARKER: &str = "# typeriary-style";
pub(crate) const WEASEL_THEME_PATCH_MARKER: &str = "# typeriary-theme";
const WEASEL_THEME_BACKUP_PREFIX: &str = "# typeriary-theme-backup ";
pub(crate) const GRAMMAR_PATCH_MARKER: &str = "# typeriary-grammar";
pub(crate) const CANTONESE_DICT_NAME: &str = "typeriary_cantonese";
pub(crate) const CANTONESE_DICT_FILE: &str = "typeriary_cantonese.txt";
pub(crate) const CANTONESE_TRANSLATOR: &str = "table_translator@typeriary_cantonese";
pub(crate) const CANTONESE_PATCH_MARKER: &str = "# typeriary-cantonese";
pub(crate) const SYMBOLS_DICT_NAME: &str = "typeriary_symbols";
pub(crate) const SYMBOLS_DICT_FILE: &str = "typeriary_symbols.txt";
pub(crate) const SYMBOLS_TRANSLATOR: &str = "table_translator@typeriary_symbols";
pub(crate) const SYMBOLS_PATCH_MARKER: &str = "# typeriary-symbols";
pub(crate) const CONTEXT_FILTER: &str = "lua_filter@*typeriary_context";
pub(crate) const CONTEXT_PATCH_MARKER: &str = "# typeriary-context";
pub(crate) const ASCII_SWITCH_PATCH_MARKER: &str = "# typeriary-ascii";
pub(crate) const AUTO_PAIR_PATCH_MARKER: &str = "# typeriary-auto-pair";
pub(crate) const HALF_SHAPE_PATCH_MARKER: &str = "# typeriary-half-shape";
pub(crate) const UPPERCASE_PATCH_MARKER: &str = "# typeriary-uppercase";
pub(crate) const PREDICT_PATCH_MARKER: &str = "# typeriary-predict";
pub const WANXIANG_GRAMMAR_FILE: &str = "wanxiang-lts-zh-hans.gram";
pub const WANXIANG_GRAMMAR_NAME: &str = "wanxiang-lts-zh-hans";
const FUZZY_ALGEBRA_KEY: &str = "speller/algebra/+";
const NEXT: &str = "engine/processors/@next";
const AFTER_LAST: &str = "engine/processors/@after last";
const BEFORE_FIRST: &str = "engine/processors/@before 0";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RimeOp {
    Commit,
    Ascii,
    Pair,
    PairUpgrade,
    Paste,
    Backspace,
    Composing,
    Context,
    Enter,
    Clear,
    Cancel,
    Resync,
}

pub fn upgraded_pair_source(upgraded: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match upgraded {
        "『』" => Some(("「", "」", "「」")),
        "〈〉" => Some(("《", "》", "《》")),
        _ => None,
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RimePipeEvent {
    pub v: u8,
    pub op: RimeOp,
    #[serde(default)]
    pub text: String,
}

pub fn parse_rime_event(line: &str) -> Result<RimePipeEvent> {
    Ok(parse_wire_event(line)?.event)
}

#[derive(Deserialize)]
pub(crate) struct WireEvent {
    #[serde(flatten)]
    pub event: RimePipeEvent,
    #[serde(default)]
    pub reply: bool,
    // Optional ordering fields used by the shipped Lua client across separate connections.
    #[serde(flatten)]
    pub order: Option<WireOrder>,
}

#[derive(Deserialize)]
pub(crate) struct WireOrder {
    pub source: String,
    pub sequence: u64,
}

pub(crate) fn parse_wire_event(line: &str) -> Result<WireEvent> {
    ensure!(line.len() <= MAX_EVENT_BYTES, "RIME event exceeds 64 KiB");
    let mut wire: WireEvent = serde_json::from_str(line).context("invalid RIME event JSON")?;
    if wire
        .order
        .as_ref()
        .is_some_and(|order| order.source.is_empty() || order.source.len() > 64)
    {
        wire.order = None;
    }
    let event = &wire.event;
    ensure!(event.v == 1, "unsupported RIME event version");
    let valid = match event.op {
        RimeOp::Commit => {
            !event.text.is_empty()
                && event
                    .text
                    .chars()
                    .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        }
        RimeOp::Ascii => matches!(event.text.as_bytes(), [b' '..=b'~']),
        RimeOp::Pair => {
            event.text.chars().count() == 2 && event.text.chars().all(|ch| !ch.is_control())
        }
        RimeOp::PairUpgrade => upgraded_pair_source(&event.text).is_some(),
        RimeOp::Composing => matches!(event.text.as_str(), "0" | "1"),
        RimeOp::Paste
        | RimeOp::Backspace
        | RimeOp::Context
        | RimeOp::Enter
        | RimeOp::Clear
        | RimeOp::Cancel
        | RimeOp::Resync => event.text.is_empty(),
    };
    ensure!(valid, "invalid text for RIME event operation");
    Ok(wire)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RimeContext {
    pub window_id: u64,
    pub process_id: u32,
    pub app: String,
    pub window_title: String,
    pub peer_name: Option<String>,
}

impl RimeContext {
    pub(crate) fn same_scope(&self, other: &Self) -> bool {
        self.window_id == other.window_id
            && self.process_id == other.process_id
            && self.peer_name == other.peer_name
    }
}

#[derive(Default)]
pub struct RimeComposerEngine {
    draft: Option<Draft>,
    suspended: VecDeque<(DraftScopeKey, Instant, Draft)>,
}

type DraftScopeKey = (u64, u32, Option<usize>, Option<String>);

fn scope_key(context: &RimeContext, focus: Option<usize>) -> DraftScopeKey {
    (
        context.window_id,
        context.process_id,
        focus,
        context.peer_name.clone(),
    )
}

fn bounded_prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn reconcile_uia_with_commit(uia_text: &str, committed: &str) -> String {
    if uia_text.ends_with(committed) {
        uia_text.to_owned()
    } else {
        format!("{uia_text}{committed}")
    }
}

struct Draft {
    context: RimeContext,
    session_id: u64,
    buffer: String,
    caret_from_end: usize,
}

impl Draft {
    fn new(context: RimeContext) -> Self {
        Self {
            context,
            session_id: next_session_id(),
            buffer: String::new(),
            caret_from_end: 0,
        }
    }

    fn caret_byte_pos(&self) -> usize {
        let mut pos = self.buffer.len().saturating_sub(self.caret_from_end);
        while pos > 0 && !self.buffer.is_char_boundary(pos) {
            pos -= 1;
        }
        pos
    }

    fn insert_at_caret(&mut self, text: &str) -> usize {
        let remaining = MAX_DRAFT_BYTES.saturating_sub(self.buffer.len());
        let slice = bounded_prefix(text, remaining);
        if slice.is_empty() {
            return 0;
        }
        let pos = self.caret_byte_pos();
        self.buffer.insert_str(pos, slice);
        slice.len()
    }

    fn backspace_at_caret(&mut self) {
        let pos = self.caret_byte_pos();
        if pos == 0 {
            return;
        }
        if let Some((start, _)) = self.buffer[..pos].char_indices().next_back() {
            self.buffer.drain(start..pos);
        }
    }

    fn commit(&self, reason: &str) -> Option<NewCommit> {
        (!self.buffer.trim().is_empty()).then(|| NewCommit {
            timestamp_ms: unix_time_ms(),
            dwell_ms: None,
            app: self.context.app.clone(),
            window_title: self.context.window_title.clone(),
            peer_name: self.context.peer_name.clone(),
            session_id: self.session_id,
            origin: "RimeIme".into(),
            reason: reason.into(),
            text: self.buffer.clone(),
        })
    }
}

pub(crate) fn next_session_id() -> u64 {
    static NEXT_SESSION: AtomicU64 = AtomicU64::new(1 << 31);
    (u64::from(std::process::id()) << 32) + NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
}

impl RimeComposerEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn adopt_peer(&mut self, peer: String) -> bool {
        if let Some(draft) = &mut self.draft
            && draft.context.peer_name.is_none()
        {
            draft.context.peer_name = Some(peer);
            return true;
        }
        false
    }

    pub fn suspend(&mut self, focus: Option<usize>, now: Instant) {
        self.expire(now);
        if let Some(draft) = self.draft.take() {
            let key = scope_key(&draft.context, focus);
            self.suspended.retain(|(saved, _, _)| saved != &key);
            if !draft.buffer.is_empty() {
                self.suspended.push_back((key, now, draft));
                if self.suspended.len() > MAX_SUSPENDED {
                    self.suspended.pop_front();
                }
            }
        }
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        while self
            .suspended
            .front()
            .is_some_and(|(_, at, _)| now.saturating_duration_since(*at) >= DRAFT_TTL)
        {
            self.suspended.pop_front();
        }
    }

    pub fn restore_or_seed(
        &mut self,
        context: &RimeContext,
        focus: Option<usize>,
        uia_text: Option<&str>,
        now: Instant,
    ) {
        if self.draft.is_some() {
            return;
        }
        self.expire(now);
        if let Some(text) = uia_text {
            self.sync_from_uia_edit(context.clone(), text, focus);
        } else {
            // Never resurrect a suspended draft in blind mode (no live UIA text);
            // purge stale suspended entries for this window so old text cannot glue onto fresh typing.
            self.clear_window((context.window_id, context.process_id));
        }
    }

    pub fn sync_from_uia_edit(
        &mut self,
        context: RimeContext,
        text: &str,
        focus: Option<usize>,
    ) -> bool {
        let saved_count = self.suspended.len();
        let key = scope_key(&context, focus);
        self.suspended.retain(|(saved, _, _)| saved != &key);
        if text.trim().is_empty() {
            return self.draft.take().is_some() || self.suspended.len() != saved_count;
        }
        self.switch_context(&context);
        let text = bounded_prefix(text, MAX_DRAFT_BYTES);
        let draft = self
            .draft
            .get_or_insert_with(|| Draft::new(context.clone()));
        draft.context = context;
        if draft.buffer == text {
            return false;
        }
        draft.buffer.clear();
        draft.buffer.push_str(text);
        draft.caret_from_end = 0;
        true
    }

    pub fn clear_scope(&mut self, context: Option<&RimeContext>, focus: Option<usize>) {
        if let Some(context) = context.or_else(|| self.context()) {
            let key = scope_key(context, focus);
            self.suspended.retain(|(saved, _, _)| saved != &key);
        }
        self.draft = None;
    }

    pub fn clear_window(&mut self, window: (u64, u32)) {
        if self
            .draft
            .as_ref()
            .is_some_and(|draft| (draft.context.window_id, draft.context.process_id) == window)
        {
            self.draft = None;
        }
        self.suspended
            .retain(|((hwnd, pid, _, _), _, _)| (*hwnd, *pid) != window);
    }

    pub(crate) fn forget_suspended(&mut self, context: &RimeContext, focus: Option<usize>) {
        let key = scope_key(context, focus);
        self.suspended.retain(|(saved, _, _)| saved != &key);
    }

    pub(crate) fn suspended_text(
        &self,
        context: &RimeContext,
        focus: Option<usize>,
        now: Instant,
    ) -> Option<&str> {
        let key = scope_key(context, focus);
        self.suspended
            .iter()
            .find(|(saved, at, _)| *saved == key && now.saturating_duration_since(*at) < DRAFT_TTL)
            .map(|(_, _, draft)| draft.buffer.as_str())
    }

    // A denied inspection cannot supply a trustworthy peer name.
    pub(crate) fn reject_focus(&mut self, window: (u64, u32), focus: Option<usize>) {
        self.suspended
            .retain(|((hwnd, pid, saved_focus, _), _, _)| {
                (*hwnd, *pid) != window || (focus.is_some() && focus != *saved_focus)
            });
        self.draft = None;
    }

    pub fn ingest(
        &mut self,
        context: RimeContext,
        event: RimePipeEvent,
        now: Instant,
    ) -> Option<NewCommit> {
        self.ingest_focused(context, event, None, now)
    }

    pub(crate) fn ingest_focused(
        &mut self,
        context: RimeContext,
        event: RimePipeEvent,
        focus: Option<usize>,
        _now: Instant,
    ) -> Option<NewCommit> {
        if matches!(
            event.op,
            RimeOp::Composing | RimeOp::Context | RimeOp::Resync
        ) {
            return None;
        }
        self.switch_context(&context);
        if matches!(event.op, RimeOp::Enter | RimeOp::Clear | RimeOp::Cancel) {
            let commit = if event.op == RimeOp::Enter {
                self.draft.as_ref().and_then(|d| d.commit("EnterCommit"))
            } else {
                None
            };
            self.clear_scope(Some(&context), focus);
            return commit;
        }
        if event.op == RimeOp::Paste {
            // A wire hint has no payload. Only the approved pipe path can append a paste.
            return None;
        }
        let draft = self.draft.get_or_insert_with(|| Draft::new(context));
        match event.op {
            RimeOp::Commit | RimeOp::Ascii => {
                draft.insert_at_caret(&event.text);
            }
            RimeOp::Pair => {
                let inserted = draft.insert_at_caret(&event.text);
                if inserted == event.text.len() {
                    let close_len = event.text.chars().last().map_or(0, char::len_utf8);
                    draft.caret_from_end =
                        (draft.caret_from_end + close_len).min(draft.buffer.len());
                }
            }
            RimeOp::PairUpgrade => {
                if let Some((old_open, old_close, _)) = upgraded_pair_source(&event.text) {
                    let pos = draft.caret_byte_pos();
                    if draft.buffer[..pos].ends_with(old_open)
                        && draft.buffer[pos..].starts_with(old_close)
                    {
                        let start = pos - old_open.len();
                        let end = pos + old_close.len();
                        draft.buffer.replace_range(start..end, &event.text);
                        let new_open_len = event.text.chars().next().map_or(0, char::len_utf8);
                        draft.caret_from_end =
                            draft.buffer.len().saturating_sub(start + new_open_len);
                    } else {
                        let inserted = draft.insert_at_caret(&event.text);
                        if inserted == event.text.len() {
                            let close_len = event.text.chars().last().map_or(0, char::len_utf8);
                            draft.caret_from_end =
                                (draft.caret_from_end + close_len).min(draft.buffer.len());
                        }
                    }
                }
            }
            RimeOp::Backspace => {
                draft.backspace_at_caret();
            }
            RimeOp::Composing
            | RimeOp::Context
            | RimeOp::Resync
            | RimeOp::Paste
            | RimeOp::Enter
            | RimeOp::Clear
            | RimeOp::Cancel => {
                unreachable!()
            }
        }
        None
    }

    pub fn switch_context(&mut self, context: &RimeContext) {
        if self
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.context.same_scope(context))
        {
            self.draft = None;
        }
    }

    pub(crate) fn draft_text(&self) -> Option<&str> {
        self.draft.as_ref().map(|draft| draft.buffer.as_str())
    }

    pub(crate) fn caret_from_end(&self) -> usize {
        self.draft.as_ref().map_or(0, |draft| draft.caret_from_end)
    }

    pub(crate) fn can_upgrade_empty_pair(&self, upgraded: &str) -> bool {
        let Some((old_open, old_close, _)) = upgraded_pair_source(upgraded) else {
            return false;
        };
        let Some(draft) = self.draft.as_ref() else {
            return false;
        };
        let pos = draft.caret_byte_pos();
        draft.buffer[..pos].ends_with(old_open) && draft.buffer[pos..].starts_with(old_close)
    }

    pub(crate) fn reset_caret(&mut self) {
        if let Some(draft) = &mut self.draft {
            draft.caret_from_end = 0;
        }
    }

    pub(crate) fn context(&self) -> Option<&RimeContext> {
        self.draft.as_ref().map(|draft| &draft.context)
    }

    pub fn discard(&mut self) {
        self.draft = None;
        self.suspended.clear();
    }
}

#[derive(Default)]
pub struct RecentRimeDeduper {
    recent: VecDeque<(Instant, String, String)>,
    recent_clears: VecDeque<(Instant, String)>,
}

impl RecentRimeDeduper {
    pub fn record(&mut self, app: &str, text: &str, now: Instant) {
        self.expire(now);
        let text = normalize(text);
        if !text.is_empty() {
            self.recent.push_back((now, app.to_lowercase(), text));
        }
    }

    pub fn is_duplicate(&mut self, app: &str, text: &str, now: Instant) -> bool {
        self.expire(now);
        let text = normalize(text);
        let app = app.to_lowercase();
        !text.is_empty()
            && self
                .recent
                .iter()
                .any(|(_, source, committed)| source == &app && committed.contains(&text))
    }

    pub fn record_clear(&mut self, app: &str, now: Instant) {
        self.expire(now);
        let app = app.to_lowercase();
        if !app.is_empty() {
            self.recent_clears.push_back((now, app));
        }
    }

    pub fn should_suppress_voice(&mut self, app: &str, text: &str, now: Instant) -> bool {
        if self.is_duplicate(app, text, now) {
            return true;
        }
        let app = app.to_lowercase();
        self.recent_clears.iter().any(|(_, source)| source == &app)
    }

    fn expire(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|(at, _, _)| now.saturating_duration_since(*at) > DEDUP_WINDOW)
        {
            self.recent.pop_front();
        }
        while self
            .recent_clears
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > CLEAR_SUPPRESS_WINDOW)
        {
            self.recent_clears.pop_front();
        }
    }
}

pub(crate) fn effective_char(ch: char) -> bool {
    !ch.is_whitespace() && !matches!(ch, '\u{200b}' | '\u{feff}')
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|&ch| effective_char(ch))
        .flat_map(char::to_lowercase)
        .collect()
}

pub const RIME_LUA_SCRIPT: &str = include_str!("../assets/rime/typeriary_capture.lua");
pub const RIME_ASCII_LUA_SCRIPT: &str = include_str!("../assets/rime/typeriary_capture_ascii.lua");
pub const RIME_CONTEXT_LUA_SCRIPT: &str = include_str!("../assets/rime/typeriary_context.lua");
pub const RIME_CANTONESE_DICT: &str = include_str!("../assets/rime/typeriary_cantonese.txt");
pub const RIME_SYMBOLS_DICT: &str = include_str!("../assets/rime/typeriary_symbols.txt");
pub const RIME_CORRECTOR_LUA_SCRIPT: &str = include_str!("../assets/rime/typeriary_corrector.lua");

pub fn is_fuzzy_pinyin_schema(schema: &str) -> bool {
    schema == "rime_ice" || (schema.contains("pinyin") && !schema.contains("double_pinyin"))
}

pub fn fuzzy_algebra_rules(config: &RimeFuzzyConfig) -> Vec<&'static str> {
    let mut rules = Vec::new();
    if !config.enabled {
        return rules;
    }
    if config.zh_ch_sh {
        rules.extend(["derive/^([zcs])h/$1/", "derive/^([zcs])([^h])/$1h$2/"]);
    }
    if config.n_l {
        rules.extend(["derive/^n/l/", "derive/^l/n/"]);
    }
    if config.r_l {
        rules.extend(["derive/^r/l/", "derive/^l/r/"]);
    }
    if config.f_h {
        rules.extend([
            "derive/^f/h/",
            "derive/^h/f/",
            "derive/^hu$/fu/",
            "derive/^hong$/feng/",
            "derive/^hu([in])$/fe$1/",
            "derive/^hu([ao])/f$1/",
            "derive/^fu$/hu/",
            "derive/^feng$/hong/",
            "derive/^fe([in])$/hu$1/",
            "derive/^f([ao])/hu$1/",
        ]);
    }
    if config.an_ang {
        rules.extend(["derive/an$/ang/", "derive/ang$/an/"]);
    }
    if config.en_eng {
        rules.extend(["derive/en$/eng/", "derive/eng$/en/"]);
    }
    if config.in_ing {
        rules.extend(["derive/in$/ing/", "derive/ing$/in/"]);
    }
    if config.typo_correction {
        rules.extend([
            "derive/([aeiou])ng$/$1gn/",
            "derive/ao$/oa/",
            "derive/([iu])a(o|ng?)$/a$1$2/",
            "derive/ong$/on/",
            "derive/([dtngkhrzcs])o(u|ng)$/$1o/",
        ]);
    }
    if !rules.is_empty() {
        rules.extend(["abbrev/^([a-z]).+$/$1/", "abbrev/^([zcs]h).+$/$1/"]);
    }
    rules
}

pub fn patch_schema_fuzzy_yaml(
    existing: &str,
    schema: &str,
    fuzzy: &RimeFuzzyConfig,
) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[FUZZY_PATCH_MARKER]);
    let rules = fuzzy_algebra_rules(fuzzy);
    if is_fuzzy_pinyin_schema(schema) && !rules.is_empty() {
        let rules = serde_json::to_string(&rules).expect("serialize spelling rules");
        let entry = format!("\"{FUZZY_ALGEBRA_KEY}\": {rules} {FUZZY_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, Some(FUZZY_ALGEBRA_KEY)).0;
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_schema_custom_yaml(existing: Option<&str>) -> (String, bool) {
    let existing = existing.unwrap_or_default();
    let has_main = existing.contains(PROCESSOR);
    let has_ascii = existing.contains(PROCESSOR_ASCII);
    // Respect manual unmarked user configuration.
    if has_main && (!existing.contains(PATCH_MARKER) || has_ascii) {
        return (existing.to_owned(), false);
    }
    let mut yaml = existing.to_owned();
    let mut changed = false;
    if !has_main {
        let key = free_list_key(&yaml, NEXT, AFTER_LAST);
        let entry = format!("\"{key}\": {PROCESSOR} {PATCH_MARKER}");
        let (next, inserted) = insert_schema_patch(&yaml, &entry, None);
        if !inserted {
            return (existing.to_owned(), false);
        }
        yaml = next;
        changed = true;
    }
    if !has_ascii {
        let key = free_indexed_key(&yaml, BEFORE_FIRST);
        let entry = format!("\"{key}\": {PROCESSOR_ASCII} {PATCH_MARKER}");
        let (next, inserted) = insert_schema_patch(&yaml, &entry, None);
        if inserted {
            yaml = next;
            changed = true;
        }
    }
    (yaml, changed)
}

fn free_list_key(existing: &str, next: &str, after_last: &str) -> String {
    let mut key = next.to_owned();
    if patch_value_offset(existing, next).is_some() {
        if patch_value_offset(existing, after_last).is_none() {
            return after_last.to_owned();
        }
        // RIME accepts trailing spaces in the index. Keep YAML keys unique.
        key.push(' ');
        while patch_value_offset(existing, &key).is_some() {
            key.push(' ');
        }
    }
    key
}

// Locate an immediate child of the top-level patch mapping in block or flow style.
// Return the byte just after its colon, so callers can edit a value in place.
pub(crate) fn patch_value_offset(yaml: &str, key: &str) -> Option<usize> {
    let mut offset = 0;
    let mut in_patch = false;
    let mut child_indent = None;
    for line in yaml.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let line = line.trim_start_matches('\u{feff}');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_patch = false;
            if let Some(("patch", value)) = yaml_entry(trimmed) {
                if value.starts_with('{') {
                    let base = offset - line.len() + line.find(value)?;
                    return flow_mapping_end(&yaml[base..], Some(key))?
                        .2
                        .map(|pos| base + pos);
                }
                in_patch = value.is_empty() || value.starts_with('#');
                child_indent = None;
            }
        } else if in_patch
            && indent == *child_indent.get_or_insert(indent)
            && has_patch_key(trimmed, Some(key))
        {
            return Some(start + line.find(':')? + 1);
        }
    }
    None
}

pub fn patch_schema_corrector_yaml(existing: &str, schema: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[CORRECTOR_PATCH_MARKER]);
    if enabled && is_fuzzy_pinyin_schema(schema) && !yaml.contains(CORRECTOR_TRANSLATOR) {
        let key = free_list_key(
            &yaml,
            "engine/translators/@next",
            "engine/translators/@after last",
        );
        let entry = format!("\"{key}\": {CORRECTOR_TRANSLATOR} {CORRECTOR_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, None).0;
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_schema_punct_yaml(existing: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[PUNCT_PATCH_MARKER]);
    // A user-supplied punctuator mapping also owns its nested shapes.
    if enabled && patch_value_offset(&yaml, "punctuator").is_none() {
        let mut patched_any = false;
        for (key, full) in [
            ("punctuator/half_shape", false),
            ("punctuator/full_shape", true),
        ] {
            let mut mapping = serde_json::Map::new();
            for (ch, half, wide) in [
                ("!", "！", "！"),
                ("#", "#", "＃"),
                ("$", "￥", "￥"),
                ("%", "%", "％"),
                ("&", "&", "＆"),
                ("(", "（", "（"),
                (")", "）", "）"),
                ("*", "*", "＊"),
                ("+", "+", "＋"),
                (",", "，", "，"),
                ("-", "-", "－"),
                (".", "。", "。"),
                ("/", "/", "／"),
                (":", "：", "："),
                (";", "；", "；"),
                ("<", "《", "《"),
                ("=", "=", "＝"),
                (">", "》", "》"),
                ("?", "？", "？"),
                ("@", "@", "＠"),
                ("[", "【", "【"),
                ("\\", "、", "、"),
                ("]", "】", "】"),
                ("^", "……", "……"),
                ("_", "——", "——"),
                ("`", "·", "·"),
                ("{", "「", "「"),
                ("|", "|", "｜"),
                ("}", "」", "」"),
                ("~", "～", "～"),
            ] {
                mapping.insert(
                    ch.into(),
                    serde_json::json!({"commit": if full { wide } else { half }}),
                );
            }
            mapping.insert("'".into(), serde_json::json!({"pair": ["‘", "’"]}));
            mapping.insert("\"".into(), serde_json::json!({"pair": ["“", "”"]}));
            let entry = format!(
                "\"{key}\": {} {PUNCT_PATCH_MARKER}",
                serde_json::Value::Object(mapping)
            );
            let (next, inserted) = insert_schema_patch(&yaml, &entry, Some(key));
            patched_any |= inserted;
            yaml = next;
        }
        if patched_any {
            // Legacy presets can merge symbol lists into our commit mappings.
            for (key, value) in [
                ("punctuator/import_preset", "null"),
                ("punctuator/digit_separators", "\".:\""),
                ("punctuator/digit_separator_action", "commit"),
            ] {
                yaml = insert_schema_patch(
                    &yaml,
                    &format!("\"{key}\": {value} {PUNCT_PATCH_MARKER}"),
                    Some(key),
                )
                .0;
            }
        }
    }
    let changed = yaml != existing;
    (yaml, changed)
}

fn has_nested_style_horizontal(yaml: &str) -> bool {
    if patch_value_offset(yaml, "style/horizontal").is_some() {
        return true;
    }
    let mut in_patch = false;
    let mut patch_indent = None;
    let mut style_indent = None;
    for raw in yaml.split_inclusive('\n') {
        let line = raw.trim_start_matches('\u{feff}');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_patch = matches!(
                yaml_entry(trimmed),
                Some(("patch", value)) if value.is_empty() || value.starts_with('#')
            );
            patch_indent = None;
            style_indent = None;
            continue;
        }
        if !in_patch {
            continue;
        }
        let child_indent = *patch_indent.get_or_insert(indent);
        if indent == child_indent {
            style_indent = None;
            if let Some(("style", value)) = yaml_entry(trimmed) {
                if value.starts_with('{')
                    && flow_mapping_end(value, Some("horizontal"))
                        .is_some_and(|(_, _, pos)| pos.is_some())
                {
                    return true;
                }
                if value.is_empty() || value.starts_with('#') {
                    style_indent = Some(indent);
                }
            }
        } else if style_indent.is_some_and(|base| indent > base)
            && has_patch_key(trimmed, Some("horizontal"))
        {
            return true;
        }
    }
    false
}

fn is_empty_patch_doc(yaml: &str) -> bool {
    yaml.trim_start_matches('\u{feff}').lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line == "patch:"
    })
}

fn restore_weasel_theme_backups(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len());
    for line in yaml.split_inclusive('\n') {
        let trimmed_ws = line.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed_ws.strip_prefix(WEASEL_THEME_BACKUP_PREFIX) {
            let prefix_len = line.len() - trimmed_ws.len();
            out.push_str(&line[..prefix_len]);
            out.push_str(rest);
        } else {
            out.push_str(line);
        }
    }
    out
}

fn backup_conflicting_weasel_style(yaml: &str, keys: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(yaml.len() + 64);
    let mut in_patch = false;
    let mut patch_indent = None;
    let mut backup_block_indent: Option<usize> = None;
    for raw in yaml.split_inclusive('\n') {
        let line = raw.trim_start_matches('\u{feff}');
        let trimmed = line.trim();
        let indent = line.len() - line.trim_start().len();
        if let Some(block_indent) = backup_block_indent {
            if !trimmed.is_empty() && !trimmed.starts_with('#') && indent <= block_indent {
                backup_block_indent = None;
            } else {
                let prefix_len = raw.len() - raw.trim_start_matches([' ', '\t']).len();
                out.push_str(&raw[..prefix_len]);
                out.push_str(WEASEL_THEME_BACKUP_PREFIX);
                out.push_str(&raw[prefix_len..]);
                continue;
            }
        }
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            if indent == 0 {
                in_patch = matches!(
                    yaml_entry(trimmed),
                    Some(("patch", value)) if value.is_empty() || value.starts_with('#')
                );
                patch_indent = None;
            } else if in_patch {
                let child_indent = *patch_indent.get_or_insert(indent);
                if indent == child_indent
                    && let Some((key, value)) = yaml_entry(trimmed)
                {
                    let conflicts_nested = key == "style";
                    let conflicts_flat = keys.iter().any(|(target, _)| *target == key);
                    if conflicts_nested || conflicts_flat {
                        let prefix_len = raw.len() - raw.trim_start_matches([' ', '\t']).len();
                        out.push_str(&raw[..prefix_len]);
                        out.push_str(WEASEL_THEME_BACKUP_PREFIX);
                        out.push_str(&raw[prefix_len..]);
                        if conflicts_nested && (value.is_empty() || value.starts_with('#')) {
                            backup_block_indent = Some(indent);
                        }
                        continue;
                    }
                }
            }
        }
        out.push_str(raw);
    }
    out
}

pub fn patch_weasel_custom_yaml_with_theme(
    existing: Option<&str>,
    horizontal: bool,
    theme: RimeThemeMode,
) -> (Option<String>, bool) {
    let base = existing.unwrap_or("");
    let stripped = remove_patch_lines(
        base,
        &[WEASEL_STYLE_PATCH_MARKER, WEASEL_THEME_PATCH_MARKER],
    );
    let mut yaml = restore_weasel_theme_backups(&stripped);
    match theme {
        RimeThemeMode::Default => {
            if horizontal && !has_nested_style_horizontal(&yaml) {
                let entry = format!("\"style/horizontal\": true {WEASEL_STYLE_PATCH_MARKER}");
                yaml = insert_schema_patch(&yaml, &entry, Some("style/horizontal")).0;
            }
        }
        RimeThemeMode::FireflyInline | RimeThemeMode::FireflyStacked => {
            let inline = theme == RimeThemeMode::FireflyInline;
            let entries: &[(&str, &str)] = &[
                ("style/color_scheme", "firefly_glow_light"),
                ("style/color_scheme_dark", "firefly_glow_dark"),
                ("style/horizontal", "true"),
                (
                    "style/inline_preedit",
                    if inline { "true" } else { "false" },
                ),
                ("style/preedit_type", "composition"),
                ("style/antialias_mode", "default"),
                ("style/hover_type", "semi_light"),
                ("style/label_format", "\"%s\""),
                ("style/mark_text", "\"\""),
                (
                    "style/font_face",
                    "\"Segoe UI Variable, Noto Sans SC, Microsoft YaHei UI\"",
                ),
                (
                    "style/label_font_face",
                    "\"Segoe UI Variable, Noto Sans SC\"",
                ),
                (
                    "style/comment_font_face",
                    "\"Segoe UI Variable, Noto Sans SC\"",
                ),
                ("style/font_point", "13"),
                ("style/label_font_point", "11"),
                ("style/comment_font_point", "11"),
                ("style/layout/align_type", "center"),
                ("style/layout/border_width", "1"),
                ("style/layout/margin_x", "16"),
                ("style/layout/margin_y", if inline { "9" } else { "10" }),
                ("style/layout/spacing", "8"),
                ("style/layout/candidate_spacing", "14"),
                ("style/layout/hilite_spacing", "4"),
                ("style/layout/hilite_padding_x", "9"),
                ("style/layout/hilite_padding_y", "4"),
                (
                    "style/layout/corner_radius",
                    if inline { "20" } else { "18" },
                ),
                (
                    "style/layout/round_corner",
                    if inline { "15" } else { "14" },
                ),
                ("style/layout/shadow_radius", "8"),
                ("style/layout/shadow_offset_x", "0"),
                ("style/layout/shadow_offset_y", "4"),
                // firefly_glow_light (BGR / ABGR)
                (
                    "preset_color_schemes/firefly_glow_light/name",
                    "\"firefly 萤光派对 · 浅色\"",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/author",
                    "\"Typeriary × NIO firefly\"",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/back_color",
                    "0xFFEAEF",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/border_color",
                    "0xF5C1CB",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/shadow_color",
                    "0x24241C1B",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_back_color",
                    "0xE85C6D",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_text_color",
                    "0xFFFFFF",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/text_color",
                    "0xB82F3E",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/candidate_back_color",
                    "0xFFEAEF",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/candidate_text_color",
                    "0x241C1B",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/label_color",
                    "0xE85C6D",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/comment_text_color",
                    "0x96747D",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_candidate_back_color",
                    "0x241C1B",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_candidate_border_color",
                    "0x241C1B",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_candidate_text_color",
                    "0xFFFFFF",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_label_color",
                    "0x55F8D8",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/hilited_comment_text_color",
                    "0xFFB9C5",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/prevpage_color",
                    "0xE85C6D",
                ),
                (
                    "preset_color_schemes/firefly_glow_light/nextpage_color",
                    "0xE85C6D",
                ),
                // firefly_glow_dark (BGR / ABGR)
                (
                    "preset_color_schemes/firefly_glow_dark/name",
                    "\"firefly 萤光派对 · 深色\"",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/author",
                    "\"Typeriary × NIO firefly\"",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/back_color",
                    "0x221918",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/border_color",
                    "0x703F46",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/shadow_color",
                    "0x4C08080D",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_back_color",
                    "0xE85C6D",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_text_color",
                    "0xBAFFF3",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/text_color",
                    "0xFFC7CF",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/candidate_back_color",
                    "0x221918",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/candidate_text_color",
                    "0xFAF1F3",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/label_color",
                    "0xFF9BA8",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/comment_text_color",
                    "0xAA888E",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_candidate_back_color",
                    "0x42F5D4",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_candidate_border_color",
                    "0x42F5D4",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_candidate_text_color",
                    "0x1D1615",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_label_color",
                    "0x962B3A",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/hilited_comment_text_color",
                    "0x293D3A",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/prevpage_color",
                    "0xFF9BA8",
                ),
                (
                    "preset_color_schemes/firefly_glow_dark/nextpage_color",
                    "0xFF9BA8",
                ),
            ];
            yaml = backup_conflicting_weasel_style(&yaml, entries);
            for &(key, value) in entries {
                let entry = format!("\"{key}\": {value} {WEASEL_THEME_PATCH_MARKER}");
                yaml = insert_schema_patch(&yaml, &entry, Some(key)).0;
            }
        }
    }
    let result = (!is_empty_patch_doc(&yaml)).then_some(yaml);
    let changed = result.as_deref() != existing;
    (result, changed)
}

pub fn patch_weasel_custom_yaml(
    existing: Option<&str>,
    horizontal: bool,
) -> (Option<String>, bool) {
    patch_weasel_custom_yaml_with_theme(existing, horizontal, RimeThemeMode::Default)
}

pub fn unpatch_weasel_custom_yaml(existing: &str) -> (Option<String>, bool) {
    patch_weasel_custom_yaml_with_theme(Some(existing), false, RimeThemeMode::Default)
}

fn free_indexed_key(existing: &str, base: &str) -> String {
    let mut key = base.to_owned();
    while patch_value_offset(existing, &key).is_some() {
        key.push(' ');
    }
    key
}

pub fn patch_schema_grammar_yaml(existing: &str, schema: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[GRAMMAR_PATCH_MARKER]);
    if enabled
        && is_fuzzy_pinyin_schema(schema)
        && patch_value_offset(&yaml, "grammar").is_none()
        && patch_value_offset(&yaml, "grammar/language").is_none()
    {
        for (key, value) in [
            ("grammar/language", WANXIANG_GRAMMAR_NAME),
            ("grammar/collocation_max_length", "6"),
            ("grammar/collocation_min_length", "2"),
            ("grammar/collocation_penalty", "-12"),
            ("grammar/non_collocation_penalty", "-12"),
            ("grammar/weak_collocation_penalty", "-24"),
            ("grammar/rear_penalty", "-18"),
            ("translator/contextual_suggestions", "true"),
            ("translator/max_homophones", "8"),
            ("translator/max_homographs", "7"),
        ] {
            let entry = format!("\"{key}\": {value} {GRAMMAR_PATCH_MARKER}");
            yaml = insert_schema_patch(&yaml, &entry, Some(key)).0;
        }
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_schema_cantonese_yaml(existing: &str, schema: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[CANTONESE_PATCH_MARKER]);
    if enabled
        && is_fuzzy_pinyin_schema(schema)
        && !yaml.contains(CANTONESE_TRANSLATOR)
        && patch_value_offset(&yaml, CANTONESE_DICT_NAME).is_none()
        && patch_value_offset(&yaml, "typeriary_cantonese/user_dict").is_none()
    {
        let translator_key = free_list_key(
            &yaml,
            "engine/translators/@next",
            "engine/translators/@after last",
        );
        let translator_entry =
            format!("\"{translator_key}\": {CANTONESE_TRANSLATOR} {CANTONESE_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &translator_entry, None).0;
        for (key, value) in [
            ("typeriary_cantonese/dictionary", "\"\""),
            ("typeriary_cantonese/user_dict", CANTONESE_DICT_NAME),
            ("typeriary_cantonese/db_class", "stabledb"),
            ("typeriary_cantonese/enable_completion", "false"),
            ("typeriary_cantonese/enable_sentence", "false"),
            ("typeriary_cantonese/initial_quality", "1.0"),
            ("typeriary_cantonese/comment_format", "[\"xform/^.+$//\"]"),
        ] {
            let entry = format!("\"{key}\": {value} {CANTONESE_PATCH_MARKER}");
            yaml = insert_schema_patch(&yaml, &entry, Some(key)).0;
        }
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_schema_symbols_yaml(existing: &str, schema: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[SYMBOLS_PATCH_MARKER]);
    if enabled
        && is_fuzzy_pinyin_schema(schema)
        && !yaml.contains(SYMBOLS_TRANSLATOR)
        && patch_value_offset(&yaml, SYMBOLS_DICT_NAME).is_none()
        && patch_value_offset(&yaml, "typeriary_symbols/user_dict").is_none()
    {
        let translator_key = free_list_key(
            &yaml,
            "engine/translators/@next",
            "engine/translators/@after last",
        );
        let translator_entry =
            format!("\"{translator_key}\": {SYMBOLS_TRANSLATOR} {SYMBOLS_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &translator_entry, None).0;
        for (key, value) in [
            ("typeriary_symbols/dictionary", "\"\""),
            ("typeriary_symbols/user_dict", SYMBOLS_DICT_NAME),
            ("typeriary_symbols/db_class", "stabledb"),
            ("typeriary_symbols/enable_completion", "false"),
            ("typeriary_symbols/enable_sentence", "false"),
            ("typeriary_symbols/initial_quality", "1.05"),
            ("typeriary_symbols/comment_format", "[\"xform/^.+$//\"]"),
        ] {
            let entry = format!("\"{key}\": {value} {SYMBOLS_PATCH_MARKER}");
            yaml = insert_schema_patch(&yaml, &entry, Some(key)).0;
        }
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_schema_context_yaml(existing: &str, schema: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[CONTEXT_PATCH_MARKER, PREDICT_PATCH_MARKER]);
    if enabled && is_fuzzy_pinyin_schema(schema) && !yaml.contains(CONTEXT_FILTER) {
        let key = free_indexed_key(&yaml, "engine/filters/@before 0");
        let entry = format!("\"{key}\": {CONTEXT_FILTER} {CONTEXT_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, None).0;
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_default_ascii_yaml(
    existing: Option<&str>,
    commit_code: bool,
) -> (Option<String>, bool) {
    let base = existing.unwrap_or("");
    let mut yaml = remove_patch_lines(base, &[ASCII_SWITCH_PATCH_MARKER]);
    if commit_code
        && patch_value_offset(&yaml, "ascii_composer").is_none()
        && patch_value_offset(&yaml, "ascii_composer/switch_key").is_none()
    {
        for key in [
            "ascii_composer/switch_key/Shift_L",
            "ascii_composer/switch_key/Shift_R",
            "ascii_composer/switch_key/Caps_Lock",
        ] {
            let entry = format!("\"{key}\": commit_code {ASCII_SWITCH_PATCH_MARKER}");
            yaml = insert_schema_patch(&yaml, &entry, Some(key)).0;
        }
    }
    let result = (!is_empty_patch_doc(&yaml)).then_some(yaml);
    let changed = result.as_deref() != existing;
    (result, changed)
}

pub fn unpatch_default_ascii_yaml(existing: &str) -> (Option<String>, bool) {
    patch_default_ascii_yaml(Some(existing), false)
}

pub fn patch_schema_auto_pair_yaml(existing: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[AUTO_PAIR_PATCH_MARKER]);
    if enabled && patch_value_offset(&yaml, "typeriary/auto_pair_punct").is_none() {
        let entry = format!("\"typeriary/auto_pair_punct\": true {AUTO_PAIR_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, Some("typeriary/auto_pair_punct")).0;
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_schema_half_shape_yaml(existing: &str, enabled: bool) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[HALF_SHAPE_PATCH_MARKER]);
    if enabled && patch_value_offset(&yaml, "typeriary/lock_half_shape").is_none() {
        let entry = format!("\"typeriary/lock_half_shape\": true {HALF_SHAPE_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, Some("typeriary/lock_half_shape")).0;
    }
    let changed = yaml != existing;
    (yaml, changed)
}

fn yaml_scalar_str(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('"') {
        let mut escaped = false;
        for (idx, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some(&rest[..idx]);
            }
        }
        return None;
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(&rest[..end]);
    }
    let mut end = raw.len();
    for (idx, ch) in raw.char_indices() {
        if ch == '#' && idx > 0 && matches!(raw.as_bytes()[idx - 1], b' ' | b'\t') {
            end = idx;
            break;
        }
    }
    let val = raw[..end].trim_end();
    (!val.is_empty() && !val.starts_with('#')).then_some(val)
}

/// Returns `Some(true)` when the schema's `speller/alphabet` natively accepts ASCII uppercase
/// letters (`A-Z`) while reserving digits (`0-9`) for candidate selection (as in `rime_ice`,
/// `melt_eng`, and `rime-ice` `double_pinyin*`, excluding keypad schemas like `t9`).
/// In those schemas, Weasel's default `recognizer/patterns/uppercase` (`[A-Z][-_+.'0-9A-Za-z]*$`)
/// runs before `selector` and hijacks digits `1-9` into raw preedit instead of selecting candidates.
pub fn schema_speller_handles_uppercase(schema_yaml: &str) -> Option<bool> {
    let mut speller_indent: Option<usize> = None;
    for raw_line in schema_yaml.trim_start_matches('\u{feff}').lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        if let Some(base) = speller_indent {
            if indent <= base {
                speller_indent = None;
            } else if let Some(("alphabet", value)) = yaml_entry(trimmed)
                && let Some(alphabet) = yaml_scalar_str(value)
            {
                let has_upper = alphabet.bytes().any(|b| b.is_ascii_uppercase());
                let has_digit = alphabet.bytes().any(|b| b.is_ascii_digit());
                return Some(has_upper && !has_digit);
            }
        }
        if speller_indent.is_none()
            && indent == 0
            && let Some((key, value)) = yaml_entry(trimmed)
        {
            if key == "speller" && (value.is_empty() || value.starts_with('#')) {
                speller_indent = Some(indent);
            } else if key == "speller/alphabet"
                && let Some(alphabet) = yaml_scalar_str(value)
            {
                let has_upper = alphabet.bytes().any(|b| b.is_ascii_uppercase());
                let has_digit = alphabet.bytes().any(|b| b.is_ascii_digit());
                return Some(has_upper && !has_digit);
            }
        }
    }
    None
}

pub fn patch_schema_uppercase_yaml(
    existing: &str,
    clear_uppercase_recognizer: bool,
) -> (String, bool) {
    let mut yaml = remove_patch_lines(existing, &[UPPERCASE_PATCH_MARKER]);
    if clear_uppercase_recognizer
        && patch_value_offset(&yaml, "recognizer").is_none()
        && patch_value_offset(&yaml, "recognizer/patterns").is_none()
        && patch_value_offset(&yaml, "recognizer/patterns/uppercase").is_none()
    {
        let entry = format!("\"recognizer/patterns/uppercase\": \"\" {UPPERCASE_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, Some("recognizer/patterns/uppercase")).0;
    }
    let changed = yaml != existing;
    (yaml, changed)
}

pub fn patch_default_half_shape_yaml(
    existing: Option<&str>,
    enabled: bool,
) -> (Option<String>, bool) {
    let base = existing.unwrap_or("");
    let mut yaml = remove_patch_lines(base, &[HALF_SHAPE_PATCH_MARKER]);
    if enabled {
        let key = free_indexed_key(&yaml, "key_binder/bindings/@before 0");
        let entry = format!(
            "\"{key}\": {{when: always, accept: \"Shift+space\", send: space}} {HALF_SHAPE_PATCH_MARKER}"
        );
        yaml = insert_schema_patch(&yaml, &entry, None).0;
    }
    let result = (!is_empty_patch_doc(&yaml)).then_some(yaml);
    let changed = result.as_deref() != existing;
    (result, changed)
}

pub fn unpatch_default_half_shape_yaml(existing: &str) -> (Option<String>, bool) {
    patch_default_half_shape_yaml(Some(existing), false)
}

fn empty_flow_mapping_len(value: &str) -> Option<usize> {
    let inner = value.strip_prefix('{')?;
    let close_rel = inner.find('}')?;
    if !inner[..close_rel].trim().is_empty() {
        return None;
    }
    let tail = &inner[close_rel + 1..];
    (tail.trim().is_empty() || tail.trim_start().starts_with('#')).then_some(close_rel + 2)
}

pub(crate) fn insert_schema_patch(
    existing: &str,
    entry: &str,
    protected_key: Option<&str>,
) -> (String, bool) {
    if protected_key.is_some_and(|key| patch_value_offset(existing, key).is_some()) {
        return (existing.to_owned(), false);
    }
    let newline = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = existing.split_inclusive('\n');
    let mut offset = 0;
    let mut seen_mapping = false;
    while let Some(line) = lines.next() {
        let end = offset + line.len();
        let root_line = line.trim_start_matches('\u{feff}');
        let trimmed = root_line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            if !seen_mapping
                && (root_line.starts_with(['{', '['])
                    || root_line.starts_with("- ")
                    || trimmed == "-")
            {
                // Appending a block mapping to a flow document or top-level sequence would invalidate it.
                return (existing.to_owned(), false);
            }
            if !root_line.starts_with("- ")
                && trimmed != "---"
                && yaml_entry(root_line.trim_end()).is_some()
            {
                seen_mapping = true;
            }
        }
        if let Some(("patch", value)) = yaml_entry(root_line.trim_end()) {
            let mut yaml = existing.to_owned();
            let mut indent = None;
            let mut insertion = end;
            if value.is_empty() || value.starts_with('#') {
                let mut child_end = end;
                for child in lines {
                    child_end += child.len();
                    let trimmed = child.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        let spaces = child.len() - child.trim_start().len();
                        if spaces == 0 {
                            break;
                        }
                        indent = Some(spaces.min(indent.unwrap_or(spaces)));
                        insertion = child_end;
                    }
                }
            } else if let Some(empty_len) = empty_flow_mapping_len(value).or_else(|| {
                ["null", "~"].into_iter().find_map(|empty| {
                    value
                        .strip_prefix(empty)
                        .filter(|tail| tail.trim().is_empty() || tail.trim_start().starts_with('#'))
                        .map(|_| empty.len())
                })
            }) {
                let start = offset + line.find(value).unwrap();
                yaml.replace_range(start..start + empty_len, "");
                insertion -= empty_len;
            } else if value.starts_with('{') {
                let start = offset + line.find(value).unwrap();
                let Some((close, separator, _)) = flow_mapping_end(&existing[start..], None) else {
                    return (yaml, false);
                };
                let close = start + close;
                // Keep the separator on the managed line so removal also removes the comma.
                let line_start = existing[..close].rfind('\n').map_or(0, |pos| pos + 1);
                let (insertion, leading) = if existing[line_start..close].trim().is_empty() {
                    (line_start, "")
                } else {
                    (close, newline)
                };
                yaml.insert_str(
                    insertion,
                    &format!("{leading}  {separator}{entry}{newline}"),
                );
                return (yaml, true);
            } else {
                // An unexpected patch type must not turn the user's YAML into an invalid map.
                return (yaml, false);
            }
            let leading = if yaml[..insertion].ends_with('\n') {
                ""
            } else {
                newline
            };
            yaml.insert_str(
                insertion,
                &format!(
                    "{leading}{}{entry}{newline}",
                    " ".repeat(indent.unwrap_or(2))
                ),
            );
            return (yaml, true);
        }
        if line.trim() == "..." {
            break;
        }
        offset = end;
    }
    let leading = if offset == 0 || existing[..offset].ends_with('\n') {
        ""
    } else {
        newline
    };
    let mut yaml = existing.to_owned();
    yaml.insert_str(
        offset,
        &format!("{leading}patch:{newline}  {entry}{newline}"),
    );
    (yaml, true)
}

fn has_patch_key(entry: &str, key: Option<&str>) -> bool {
    key.is_some_and(|key| yaml_entry(entry).is_some_and(|(entry_key, _)| entry_key == key))
}

fn flow_mapping_end(
    value: &str,
    key: Option<&str>,
) -> Option<(usize, &'static str, Option<usize>)> {
    let mut closing = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let mut previous = ' ';
    let mut occupied = None;
    let mut chars = value.char_indices();
    while let Some((index, ch)) = chars.next() {
        if let Some(end) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' && end == '"' {
                escaped = true;
            } else if ch == end {
                quote = None;
            }
            continue;
        }
        if ch.is_whitespace() {
            continue;
        }
        if ch == '#' && value.as_bytes()[index - 1].is_ascii_whitespace() {
            chars.by_ref().find(|&(_, ch)| ch == '\n');
            continue;
        }
        if closing.len() == 1
            && matches!(previous, '{' | ',')
            && has_patch_key(&value[index..], key)
        {
            occupied = Some(index + value[index..].find(':')? + 1);
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '{' => closing.push('}'),
            '[' => closing.push(']'),
            '}' | ']' => {
                if closing.pop() != Some(ch) {
                    return None;
                }
                if closing.is_empty() {
                    let separator = if matches!(previous, '{' | ',') {
                        ""
                    } else {
                        ", "
                    };
                    return Some((index, separator, occupied));
                }
            }
            _ => {}
        }
        previous = ch;
    }
    None
}

fn remove_patch_lines(existing: &str, markers: &[&str]) -> String {
    let mut out = String::with_capacity(existing.len());
    let mut last_non_ws = None;
    let mut removed_after_open_brace = false;
    for line in existing.split_inclusive('\n') {
        if markers
            .iter()
            .any(|marker| line.trim_end().ends_with(marker))
        {
            if last_non_ws == Some('{') {
                removed_after_open_brace = true;
            }
            continue;
        }
        let kept = if removed_after_open_brace {
            let trimmed_ws = line.trim_start_matches([' ', '\t']);
            if let Some(after_comma) = trimmed_ws.strip_prefix(',') {
                removed_after_open_brace = false;
                let prefix_len = line.len() - trimmed_ws.len();
                let after_comma = after_comma.strip_prefix(' ').unwrap_or(after_comma);
                out.push_str(&line[..prefix_len]);
                after_comma
            } else {
                if !trimmed_ws.trim().is_empty() && !trimmed_ws.starts_with('#') {
                    removed_after_open_brace = false;
                }
                line
            }
        } else {
            line
        };
        out.push_str(kept);
        let code = kept.split('#').next().unwrap_or(kept);
        if let Some(ch) = code.trim_end().chars().rev().find(|c| !c.is_whitespace()) {
            last_non_ws = Some(ch);
        }
    }
    out
}

pub fn unpatch_schema_custom_yaml(existing: &str) -> (Option<String>, bool) {
    let yaml = remove_patch_lines(
        existing,
        &[
            PATCH_MARKER,
            FUZZY_PATCH_MARKER,
            CORRECTOR_PATCH_MARKER,
            PUNCT_PATCH_MARKER,
            GRAMMAR_PATCH_MARKER,
            CANTONESE_PATCH_MARKER,
            SYMBOLS_PATCH_MARKER,
            CONTEXT_PATCH_MARKER,
            PREDICT_PATCH_MARKER,
            AUTO_PAIR_PATCH_MARKER,
            HALF_SHAPE_PATCH_MARKER,
            UPPERCASE_PATCH_MARKER,
        ],
    );
    let changed = yaml.len() != existing.len();
    ((!is_empty_patch_doc(&yaml)).then_some(yaml), changed)
}

pub(crate) fn yaml_entry(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    Some((key.trim_end().trim_matches(['"', '\'']), value.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(op: RimeOp, text: &str) -> RimePipeEvent {
        RimePipeEvent {
            v: 1,
            op,
            text: text.into(),
        }
    }

    fn context(window_id: u64, peer: Option<&str>) -> RimeContext {
        RimeContext {
            window_id,
            process_id: 34,
            app: "example.exe".into(),
            window_title: "Example".into(),
            peer_name: peer.map(str::to_owned),
        }
    }

    #[test]
    fn parses_protocol_and_rejects_invalid_payloads() -> Result<()> {
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"commit","text":"中\u6587\n\"\\\t"}"#)?,
            event(RimeOp::Commit, "中文\n\"\\\t")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"ascii","text":" "}"#)?,
            event(RimeOp::Ascii, " ")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"enter"}"#)?,
            event(RimeOp::Enter, "")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"backspace"}"#)?,
            event(RimeOp::Backspace, "")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"clear"}"#)?,
            event(RimeOp::Clear, "")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"cancel"}"#)?,
            event(RimeOp::Cancel, "")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"resync"}"#)?,
            event(RimeOp::Resync, "")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"composing","text":"1"}"#)?,
            event(RimeOp::Composing, "1")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"composing","text":"0"}"#)?,
            event(RimeOp::Composing, "0")
        );
        for line in [
            r#"{"v":1,"op":"paste"}"#,
            r#"{"v":1,"op":"paste","text":""}"#,
        ] {
            assert_eq!(parse_rime_event(line)?, event(RimeOp::Paste, ""));
        }
        for line in [
            r#"{"v":1,"op":"context"}"#,
            r#"{"v":1,"op":"context","text":""}"#,
        ] {
            assert_eq!(parse_rime_event(line)?, event(RimeOp::Context, ""));
        }
        assert!(parse_wire_event(r#"{"v":1,"op":"context","reply":true}"#)?.reply);
        assert!(parse_wire_event(r#"{"v":1,"op":"enter","reply":true}"#)?.reply);
        assert!(!parse_wire_event(r#"{"v":1,"op":"enter"}"#)?.reply);
        for line in [
            r#"{"v":2,"op":"enter"}"#,
            r#"{"v":1,"op":"noop"}"#,
            r#"{"v":1,"op":"enter","text":"hello"}"#,
            r#"{"v":1,"op":"context","text":"hello"}"#,
            r#"{"v":1,"op":"clear","text":"x"}"#,
            r#"{"v":1,"op":"cancel","text":"x"}"#,
            r#"{"v":1,"op":"resync","text":"x"}"#,
            r#"{"v":1,"op":"paste","text":"x"}"#,
            r#"{"v":1,"op":"composing"}"#,
            r#"{"v":1,"op":"composing","text":"true"}"#,
            r#"{"v":1,"op":"composing","text":"2"}"#,
            r#"{"v":1,"op":"commit","text":""}"#,
            r#"{"v":1,"op":"commit","text":"\u0000"}"#,
            r#"{"v":1,"op":"ascii","text":"ab"}"#,
            r#"{"v":1,"op":"ascii","text":"字"}"#,
            r#"{"v":1,"op":"ascii","text":"\t"}"#,
            "{",
        ] {
            assert!(parse_rime_event(line).is_err(), "{line}");
        }
        let exact = r#"{"v":1,"op":"enter"}"#;
        let mut line = exact.to_owned();
        line.push_str(&" ".repeat(MAX_EVENT_BYTES - exact.len()));
        assert!(parse_rime_event(&line).is_ok());
        line.push(' ');
        assert!(parse_rime_event(&line).is_err());
        Ok(())
    }

    #[test]
    fn composes_unicode_backspace_ascii_and_enter() {
        let start = Instant::now();
        let scope = context(1, None);
        let mut engine = RimeComposerEngine::new();
        for (op, text) in [
            (RimeOp::Commit, "你界"),
            (RimeOp::Backspace, ""),
            (RimeOp::Ascii, "!"),
        ] {
            assert!(
                engine
                    .ingest(scope.clone(), event(op, text), start)
                    .is_none()
            );
        }
        let commit = engine
            .ingest(scope.clone(), event(RimeOp::Enter, ""), start)
            .unwrap();
        assert_eq!(commit.text, "你!");
        assert_eq!(commit.origin, "RimeIme");
        assert_eq!(commit.reason, "EnterCommit");
        assert!(
            engine
                .ingest(scope.clone(), event(RimeOp::Enter, ""), start)
                .is_none()
        );
        engine.ingest(scope.clone(), event(RimeOp::Ascii, " "), start);
        assert!(
            engine
                .ingest(scope, event(RimeOp::Enter, ""), start)
                .is_none()
        );
    }

    #[test]
    fn lua_notifies_paste_after_clearing_any_select_all() {
        let script = RIME_LUA_SCRIPT.replace("\r\n", "\n");
        let processor = script
            .split_once("local function handle_key_inner(key, env)")
            .unwrap()
            .1;
        assert!(
            processor.contains("if code == 0x61 or code == 0x41 then\n      select_all = true")
        );
        assert!(processor.contains(
            r#"if (key:ctrl() and (code == 0x76 or code == 0x56))
      or (key:shift() and code == 0xff63) then
    if select_all then
      select_all = false
      send("clear")
    end
    send("paste")
    return 2"#
        ));
        let ascii_script = RIME_ASCII_LUA_SCRIPT.replace("\r\n", "\n");
        assert!(ascii_script.contains("get_option(\"ascii_mode\")"));
        assert!(ascii_script.contains("return capture.handle_key(key, env)"));
    }

    #[test]
    fn suspended_drafts_are_not_resurrected_in_blind_mode_and_clear_window_purges_all_tuples() {
        let now = Instant::now();
        let original = context(11, Some("甲"));
        let focus = Some(12);
        let mut drafts = RimeComposerEngine::new();
        drafts.ingest(original.clone(), event(RimeOp::Commit, "旧稿"), now);
        drafts.suspend(focus, now);
        assert_eq!(drafts.suspended_text(&original, focus, now), Some("旧稿"));

        // Different window/pid/control/peer never match suspended_text.
        let mut other_pid = original.clone();
        other_pid.process_id += 1;
        for (other, hwnd) in [
            (context(11, Some("乙")), focus),
            (context(12, Some("甲")), focus),
            (other_pid, focus),
            (original.clone(), Some(14)),
        ] {
            assert_eq!(drafts.suspended_text(&other, hwnd, now), None);
        }

        // Blind restore_or_seed (uia_text == None) MUST NOT resurrect stale drafts,
        // and must purge suspended entries for that window so old text cannot glue onto fresh typing.
        let mut other_window = context(99, Some("丙"));
        other_window.window_title = "Other".into();
        drafts.ingest(other_window.clone(), event(RimeOp::Commit, "他窗"), now);
        drafts.suspend(Some(20), now);

        let mut updated = original.clone();
        updated.window_title = "新标题".into();
        drafts.restore_or_seed(&updated, focus, None, now);
        assert_eq!(drafts.draft_text(), None);
        assert_eq!(drafts.suspended_text(&original, focus, now), None);
        // Other window remains untouched.
        assert_eq!(
            drafts.suspended_text(&other_window, Some(20), now),
            Some("他窗")
        );

        // clear_window clears active draft AND all suspended tuples across peer/focus keys for that window.
        let w = (11, 34);
        drafts.ingest(context(11, Some("甲")), event(RimeOp::Commit, "甲稿"), now);
        drafts.suspend(Some(1), now);
        drafts.ingest(context(11, Some("乙")), event(RimeOp::Commit, "乙稿"), now);
        drafts.suspend(Some(2), now);
        drafts.ingest(context(11, None), event(RimeOp::Commit, "活跃"), now);
        drafts.clear_window(w);
        assert_eq!(drafts.draft_text(), None);
        assert_eq!(
            drafts.suspended_text(&context(11, Some("甲")), Some(1), now),
            None
        );
        assert_eq!(
            drafts.suspended_text(&context(11, Some("乙")), Some(2), now),
            None
        );
        assert_eq!(
            drafts.suspended_text(&other_window, Some(20), now),
            Some("他窗")
        );
    }

    #[test]
    fn live_uia_supersedes_saved_text_and_empty_or_terminal_events_destroy_it() {
        let now = Instant::now();
        let scope = context(12, None);
        let focus = Some(4);
        let mut drafts = RimeComposerEngine::new();
        for live in ["新的内容", "", " \n"] {
            drafts.ingest(scope.clone(), event(RimeOp::Commit, "旧内容"), now);
            drafts.suspend(focus, now);
            drafts.restore_or_seed(&scope, focus, Some(live), now);
            assert_eq!(
                drafts.draft_text(),
                (!live.trim().is_empty()).then_some(live)
            );
            drafts.restore_or_seed(&scope, focus, None, now);
            assert_eq!(
                drafts.draft_text(),
                (!live.trim().is_empty()).then_some(live)
            );
            drafts.clear_scope(Some(&scope), focus);
        }
        for op in [RimeOp::Enter, RimeOp::Clear, RimeOp::Cancel] {
            drafts.ingest(scope.clone(), event(RimeOp::Commit, "未发送"), now);
            drafts.suspend(focus, now);
            assert!(
                drafts
                    .ingest_focused(scope.clone(), event(op, ""), focus, now)
                    .is_none()
            );
            drafts.restore_or_seed(&scope, focus, None, now);
            assert!(drafts.draft_text().is_none());
        }
    }

    #[test]
    fn suspended_drafts_expire_and_evict_oldest_first() {
        let now = Instant::now();
        let mut drafts = RimeComposerEngine::new();
        for index in 0..=MAX_SUSPENDED {
            drafts.ingest(context(index as u64, None), event(RimeOp::Ascii, "a"), now);
            drafts.suspend(None, now);
        }
        assert_eq!(drafts.suspended.len(), MAX_SUSPENDED);
        assert_eq!(drafts.suspended_text(&context(0, None), None, now), None);
        assert_eq!(
            drafts.suspended_text(&context(1, None), None, now),
            Some("a")
        );
        drafts.restore_or_seed(&context(1, None), None, None, now + DRAFT_TTL);
        assert!(drafts.draft_text().is_none() && drafts.suspended.is_empty());
    }

    #[test]
    fn resync_is_ignored_by_composer_and_lua_emits_resync_and_clear_shortcuts() {
        let now = Instant::now();
        let scope = context(1, Some("A"));
        let mut engine = RimeComposerEngine::new();
        engine.ingest(scope.clone(), event(RimeOp::Commit, "你好"), now);
        assert!(
            engine
                .ingest_focused(scope, event(RimeOp::Resync, ""), None, now)
                .is_none()
        );
        assert_eq!(engine.draft_text(), Some("你好"));

        let script = RIME_LUA_SCRIPT.replace("\r\n", "\n");
        let processor = script
            .split_once("local function handle_key_inner(key, env)")
            .unwrap()
            .1;
        let composing_pos = processor
            .find("if env.engine.context:is_composing() then return 2 end")
            .expect("is_composing guard");
        let alt_s_pos = processor
            .find("if key:alt() and (code == 0x73 or code == 0x53) then")
            .expect("Alt+S handler");
        assert!(composing_pos < alt_s_pos);
        assert!(processor.contains(
            "if key:alt() and (code == 0x73 or code == 0x53) then\n    select_all = false\n    send(\"clear\")\n    return 2\n  end"
        ));
        assert!(processor.contains(
            "elseif code == 0xff0d or code == 0xff8d then\n      select_all = false\n      send(\"clear\")"
        ));
        assert!(processor.contains("send(\"resync\")"));
        assert!(processor.contains("code == 0x7a or code == 0x5a"));
        assert!(processor.contains("code == 0x79 or code == 0x59"));
        assert!(processor.contains("code == 0x78 or code == 0x58"));
        assert!(processor.contains("code == 0xffff or (code >= 0xff50 and code <= 0xff57)"));
    }

    #[test]
    fn reconciles_uia_observed_before_or_after_the_host_commit() {
        assert_eq!(reconcile_uia_with_commit("旧稿", "新字"), "旧稿新字");
        assert_eq!(reconcile_uia_with_commit("旧稿新字", "新字"), "旧稿新字");
    }

    #[test]
    fn caps_draft_at_a_utf8_boundary() {
        let start = Instant::now();
        let scope = context(1, None);
        let mut engine = RimeComposerEngine::new();
        engine.ingest(
            scope.clone(),
            event(RimeOp::Commit, &"中".repeat(MAX_DRAFT_BYTES)),
            start,
        );
        engine.ingest(scope.clone(), event(RimeOp::Ascii, "X"), start);
        let commit = engine
            .ingest(scope, event(RimeOp::Enter, ""), start)
            .unwrap();
        assert_eq!(commit.text.len(), MAX_DRAFT_BYTES - 1);
        assert!(commit.text.ends_with('X'));
    }

    #[test]
    fn enter_commits_only_the_remaining_draft() {
        let now = Instant::now();
        let scope = context(1, Some("A"));
        let mut engine = RimeComposerEngine::new();
        for (op, text) in [
            (RimeOp::Commit, "字"),
            (RimeOp::Backspace, ""),
            (RimeOp::Enter, ""),
            (RimeOp::Commit, "未发送"),
            (RimeOp::Clear, ""),
            (RimeOp::Enter, ""),
            (RimeOp::Commit, "旧草稿"),
            (RimeOp::Clear, ""),
            (RimeOp::Commit, "新草稿"),
            (RimeOp::Commit, "\n"),
            (RimeOp::Ascii, "X"),
        ] {
            assert!(
                engine.ingest(scope.clone(), event(op, text), now).is_none(),
                "{op:?}"
            );
        }
        assert_eq!(engine.draft_text(), Some("新草稿\nX"));
        let commit = engine.ingest(scope, event(RimeOp::Enter, ""), now).unwrap();
        assert_eq!(commit.text, "新草稿\nX");
        assert_eq!(commit.reason, "EnterCommit");
    }

    #[test]
    fn composing_events_are_ignored_by_composer_and_present_in_capture_lua() {
        let now = Instant::now();
        let scope = context(1, Some("A"));
        let mut engine = RimeComposerEngine::new();
        assert!(
            engine
                .ingest(scope.clone(), event(RimeOp::Composing, "1"), now)
                .is_none()
        );
        assert!(engine.draft_text().is_none());
        engine.ingest(scope.clone(), event(RimeOp::Commit, "你好"), now);
        assert!(
            engine
                .ingest(scope.clone(), event(RimeOp::Composing, "1"), now)
                .is_none()
        );
        assert_eq!(engine.draft_text(), Some("你好"));
        assert!(
            engine
                .ingest(scope.clone(), event(RimeOp::Composing, "0"), now)
                .is_none()
        );
        assert!(
            engine
                .ingest(scope, event(RimeOp::Context, ""), now)
                .is_none()
        );
        assert_eq!(engine.draft_text(), Some("你好"));
        assert!(RIME_LUA_SCRIPT.contains("update_notifier:connect"));
        assert!(RIME_LUA_SCRIPT.contains("ctx:is_composing()"));
        assert!(RIME_LUA_SCRIPT.contains("env.engine.context:is_composing()"));
        assert!(RIME_LUA_SCRIPT.contains(r#"send("composing""#));
        assert!(!RIME_LUA_SCRIPT.contains("prediction"));
    }

    #[test]
    fn switching_peer_window_and_pid_discards_the_previous_scope() {
        let now = Instant::now();
        let mut engine = RimeComposerEngine::new();
        let original = context(1, Some("A"));
        let mut reused = original.clone();
        reused.process_id += 1;
        for changed in [context(1, Some("B")), context(2, Some("A")), reused] {
            engine.ingest(original.clone(), event(RimeOp::Commit, "draft"), now);
            engine.switch_context(&changed);
            assert!(engine.draft_text().is_none());
            assert!(
                engine
                    .ingest(changed.clone(), event(RimeOp::Enter, ""), now)
                    .is_none()
            );

            engine.ingest(original.clone(), event(RimeOp::Commit, "draft"), now);
            assert!(
                engine
                    .ingest(changed, event(RimeOp::Enter, ""), now)
                    .is_none()
            );
        }
    }

    #[test]
    fn dedup_matches_contained_normalized_text_only_within_app_and_window() {
        let now = Instant::now();
        let mut deduper = RecentRimeDeduper::default();
        deduper.record("Editor.EXE", "你好  RIME\u{200b}！", now);
        assert!(deduper.is_duplicate("editor.exe", "你好 Rime！", now));
        assert!(deduper.is_duplicate("EDITOR.EXE", " RIME ", now + DEDUP_WINDOW));
        assert!(!deduper.is_duplicate("editor.exe", "Rime！正文", now));
        assert!(!deduper.is_duplicate("other.exe", "Rime", now));
        assert!(!deduper.is_duplicate("editor.exe", " \u{feff}", now));
        assert!(!deduper.is_duplicate(
            "editor.exe",
            "Rime",
            now + DEDUP_WINDOW + Duration::from_millis(1)
        ));
    }

    #[test]
    fn voice_suppression_checks_recent_clears_and_duplicate_text() {
        let now = Instant::now();
        let mut deduper = RecentRimeDeduper::default();
        deduper.record("Editor.EXE", "RIME text", now);
        deduper.record_clear("Editor.EXE", now);
        assert!(deduper.should_suppress_voice("editor.exe", "voice text", now));
        assert!(!deduper.should_suppress_voice("other.exe", "voice text", now));

        let boundary = now + CLEAR_SUPPRESS_WINDOW;
        assert!(deduper.should_suppress_voice("EDITOR.EXE", "voice text", boundary));
        let expired = boundary + Duration::from_millis(1);
        assert!(!deduper.should_suppress_voice("editor.exe", "voice text", expired));
        assert!(deduper.should_suppress_voice("editor.exe", "RIME text", expired));
    }

    #[test]
    fn patches_empty_and_existing_yaml_without_changing_user_entries() {
        let (fresh, changed) = patch_schema_custom_yaml(None);
        assert!(changed && fresh.contains(NEXT));
        assert_eq!(
            patch_schema_custom_yaml(Some(&fresh)),
            (fresh.clone(), false)
        );
        assert_eq!(unpatch_schema_custom_yaml(&fresh), (None, true));
        let original =
            "\u{feff}# settings\r\npatch:\r\n    menu/page_size: 7\r\n# note\r\nother: yes\r\n";
        let (patched, changed) = patch_schema_custom_yaml(Some(original));
        assert!(changed && patched.contains("\r\n    \"engine/processors/@next\":"));
        assert_eq!(
            unpatch_schema_custom_yaml(&patched),
            (Some(original.into()), true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(original),
            (Some(original.into()), false)
        );
    }

    #[test]
    fn occupied_next_uses_after_last_and_preserves_an_unmarked_user_processor() {
        let original = "patch:\n  'engine/processors/@next': lua_processor@other\n";
        let (yaml, changed) = patch_schema_custom_yaml(Some(original));
        assert!(changed && yaml.contains(AFTER_LAST));
        assert_eq!(
            unpatch_schema_custom_yaml(&yaml),
            (Some(original.into()), true)
        );
        let manual = format!("patch:\n  \"{NEXT}\": {PROCESSOR}\n");
        assert_eq!(
            patch_schema_custom_yaml(Some(&manual)),
            (manual.clone(), false)
        );
        assert_eq!(unpatch_schema_custom_yaml(&manual), (Some(manual), false));
    }

    #[test]
    fn inline_and_doubly_occupied_patches_keep_user_entries() {
        let inline = "patch: {menu/page_size: 9}\n";
        let (patched, changed) = patch_schema_custom_yaml(Some(inline));
        assert!(changed && patched.contains("{menu/page_size: 9"));
        assert!(patched.contains(PATCH_MARKER));
        assert_eq!(
            unpatch_schema_custom_yaml(&patched),
            (Some("patch: {menu/page_size: 9\n}\n".into()), true)
        );
        let occupied = format!("patch:\n  \"{NEXT}\": user_1\n  \"{AFTER_LAST}\": user_2\n");
        let (patched, changed) = patch_schema_custom_yaml(Some(&occupied));
        assert!(changed && patched.contains(&format!("\"{NEXT} \": {PROCESSOR}")));
        assert_eq!(unpatch_schema_custom_yaml(&patched), (Some(occupied), true));
    }

    #[test]
    fn fuzzy_rules_respect_enabled_groups_and_recompute_abbreviations() {
        let mut config = RimeFuzzyConfig {
            enabled: true,
            n_l: true,
            r_l: true,
            f_h: true,
            typo_correction: true,
            ..Default::default()
        };
        let rules = fuzzy_algebra_rules(&config);
        for rule in [
            "derive/^([zcs])h/$1/",
            "derive/^n/l/",
            "derive/^r/l/",
            "derive/^hong$/feng/",
            "derive/an$/ang/",
            "derive/en$/eng/",
            "derive/in$/ing/",
            "derive/([aeiou])ng$/$1gn/",
            "derive/ong$/on/",
        ] {
            assert!(rules.contains(&rule), "{rule}");
        }
        assert!(rules.ends_with(&["abbrev/^([a-z]).+$/$1/", "abbrev/^([zcs]h).+$/$1/"]));
        let without_typos = fuzzy_algebra_rules(&RimeFuzzyConfig {
            typo_correction: false,
            ..config
        });
        assert_eq!(
            rules
                .iter()
                .copied()
                .filter(|r| !without_typos.contains(r))
                .collect::<Vec<_>>(),
            [
                "derive/([aeiou])ng$/$1gn/",
                "derive/ao$/oa/",
                "derive/([iu])a(o|ng?)$/a$1$2/",
                "derive/ong$/on/",
                "derive/([dtngkhrzcs])o(u|ng)$/$1o/"
            ]
        );
        config.n_l = false;
        config.typo_correction = false;
        let selected = fuzzy_algebra_rules(&config);
        assert!(!selected.contains(&"derive/^n/l/"));
        assert!(!selected.contains(&"derive/ong$/on/"));
        assert!(selected.contains(&"derive/^r/l/"));
        config.enabled = false;
        assert!(fuzzy_algebra_rules(&config).is_empty());
    }

    #[test]
    fn fuzzy_patch_is_one_line_idempotent_and_removable() {
        let config = RimeFuzzyConfig {
            enabled: true,
            ..Default::default()
        };
        let disabled = RimeFuzzyConfig {
            enabled: false,
            ..config
        };
        for original in [
            "",
            "patch: {} # settings\r\n",
            "patch: { }",
            "patch: {menu/page_size: 9, nested: [a, {b: c}]}\r\n",
            "patch: {\n  menu/page_size: 9, # user note\n}\n",
            "patch:\r\n    menu/page_size: 9",
        ] {
            let (capture, _) = patch_schema_custom_yaml(Some(original));
            let (patched, changed) = patch_schema_fuzzy_yaml(&capture, "luna_pinyin", &config);
            assert!(changed, "{original:?}");
            let mut entries = patched
                .lines()
                .filter(|line| line.ends_with(FUZZY_PATCH_MARKER));
            let entry = entries
                .next()
                .unwrap()
                .trim_start()
                .trim_start_matches(", ");
            assert!(entries.next().is_none());
            let (key, value) = yaml_entry(entry).unwrap();
            assert_eq!(key, FUZZY_ALGEBRA_KEY);
            let rules: Vec<&str> =
                serde_json::from_str(value.strip_suffix(FUZZY_PATCH_MARKER).unwrap()).unwrap();
            assert_eq!(rules, fuzzy_algebra_rules(&config));
            if original.contains("\r\n") {
                assert!(!patched.replace("\r\n", "").contains('\n'));
            }
            assert_eq!(
                patch_schema_fuzzy_yaml(&patched, "luna_pinyin", &config),
                (patched.clone(), false)
            );
            assert_eq!(
                patch_schema_fuzzy_yaml(&patched, "luna_pinyin", &disabled),
                (capture.clone(), true)
            );
            assert_eq!(
                unpatch_schema_custom_yaml(&patched),
                (unpatch_schema_custom_yaml(&capture).0, true)
            );
            for schema in ["double_pinyin", "double_pinyin_flypy", "wubi86"] {
                assert_eq!(
                    patch_schema_fuzzy_yaml(&capture, schema, &config),
                    (capture.clone(), false)
                );
                assert_eq!(
                    patch_schema_fuzzy_yaml(&patched, schema, &config),
                    (capture.clone(), true)
                );
            }
        }
        let (fuzzy_only, _) = patch_schema_fuzzy_yaml("", "rime_ice", &config);
        assert_eq!(
            patch_schema_fuzzy_yaml(&fuzzy_only, "rime_ice", &disabled),
            ("patch:\n".into(), true)
        );
        assert_eq!(unpatch_schema_custom_yaml(&fuzzy_only), (None, true));
    }

    #[test]
    fn fuzzy_patch_preserves_user_algebra() {
        let config = RimeFuzzyConfig {
            enabled: true,
            ..Default::default()
        };
        for original in [
            "patch:\n  speller/algebra/+: [user_rule]\n",
            "patch:\n  'speller/algebra/+':\n    - user_rule\n",
            "patch: {menu/page_size: 9, speller/algebra/+: [user_rule]}\n",
            "patch: {\n  menu/page_size: 9, # comment\n  \"speller/algebra/+\": [user_rule]\n}\n",
        ] {
            let (capture, _) = patch_schema_custom_yaml(Some(original));
            assert_eq!(
                patch_schema_fuzzy_yaml(&capture, "rime_ice", &config),
                (capture, false)
            );
        }
    }

    #[test]
    fn corrector_uses_free_slots_and_preserves_manual_translators() {
        for (original, key) in [
            ("patch:\r\n", "engine/translators/@next"),
            (
                "patch: {engine/translators/@next: user}\n",
                "engine/translators/@after last",
            ),
            (
                "patch:\n  'engine/translators/@next': user\n  \"engine/translators/@after last\": another\n  \"engine/translators/@next \": third\n",
                "engine/translators/@next  ",
            ),
        ] {
            let (yaml, changed) = patch_schema_corrector_yaml(original, "rime_ice", true);
            assert!(
                changed
                    && yaml.contains(&format!(
                        "\"{key}\": {CORRECTOR_TRANSLATOR} {CORRECTOR_PATCH_MARKER}"
                    ))
            );
            assert_eq!(
                patch_schema_corrector_yaml(&yaml, "rime_ice", true),
                (yaml.clone(), false)
            );
            for (schema, enabled) in [
                ("luna_pinyin_simp", false),
                ("double_pinyin", true),
                ("wubi86", true),
            ] {
                let (clean, changed) = patch_schema_corrector_yaml(&yaml, schema, enabled);
                assert!(changed && !clean.contains(CORRECTOR_TRANSLATOR));
                assert_eq!(clean.replace("\n}", "}"), original);
            }
        }
        let manual = format!("patch:\n  \"engine/translators/@next\": {CORRECTOR_TRANSLATOR}\n");
        for enabled in [true, false] {
            assert_eq!(
                patch_schema_corrector_yaml(&manual, "rime_ice", enabled),
                (manual.clone(), false)
            );
        }
    }

    #[test]
    fn punctuation_covers_ascii_with_commit_or_pair_and_unpatches_cleanly() {
        let original = "patch:\r\n    menu/page_size: 9\r\n";
        let (yaml, changed) = patch_schema_punct_yaml(original, true);
        assert!(changed);
        assert!(yaml.contains("\"punctuator/import_preset\": null # typeriary-punct"));
        assert!(yaml.contains("\"punctuator/digit_separators\": \".:\" # typeriary-punct"));
        assert!(yaml.contains("\"punctuator/digit_separator_action\": commit # typeriary-punct"));
        assert_eq!(yaml.matches(PUNCT_PATCH_MARKER).count(), 5);
        let maps: Vec<_> = yaml
            .lines()
            .filter_map(|line| {
                let (key, value) = yaml_entry(line.trim_start().strip_suffix(PUNCT_PATCH_MARKER)?)?;
                if matches!(
                    key,
                    "punctuator/import_preset"
                        | "punctuator/digit_separators"
                        | "punctuator/digit_separator_action"
                ) {
                    return None;
                }
                let map: serde_json::Value = serde_json::from_str(value).unwrap();
                assert_eq!(map.as_object().unwrap().len(), 32);
                for ch in (33u8..=126).filter(u8::is_ascii_punctuation) {
                    let value = &map[char::from(ch).to_string()];
                    assert_eq!(value.as_object().unwrap().len(), 1);
                    match ch {
                        b'"' => assert_eq!(value["pair"], serde_json::json!(["“", "”"])),
                        b'\'' => assert_eq!(value["pair"], serde_json::json!(["‘", "’"])),
                        _ => assert!(value["commit"].is_string()),
                    }
                }
                assert_eq!(map["\\"]["commit"], "、");
                assert_eq!(map["["]["commit"], "【");
                assert_eq!(map["]"]["commit"], "】");
                assert_eq!(map["{"]["commit"], "「");
                assert_eq!(map["}"]["commit"], "」");
                assert_eq!(map["`"]["commit"], "·");
                assert_eq!(
                    map["#"]["commit"],
                    if key.ends_with("half_shape") {
                        "#"
                    } else {
                        "＃"
                    }
                );
                Some(key)
            })
            .collect();
        assert_eq!(maps, ["punctuator/half_shape", "punctuator/full_shape"]);
        assert_eq!(patch_schema_punct_yaml(&yaml, true), (yaml.clone(), false));
        assert_eq!(
            patch_schema_punct_yaml(&yaml, false),
            (original.into(), true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(&yaml),
            (Some(original.into()), true)
        );
    }

    #[test]
    fn manual_punctuation_is_protected_independently_for_each_shape() {
        for original in [
            "patch:\n  'punctuator/half_shape':\n    '.': [a,b]\n",
            "patch: {punctuator/half_shape: {'.': [a,b]}}\n",
        ] {
            let (yaml, _) = patch_schema_punct_yaml(original, true);
            assert_eq!(yaml.matches(PUNCT_PATCH_MARKER).count(), 4);
            assert_eq!(yaml.matches("punctuator/half_shape").count(), 1);
            assert!(yaml.contains("punctuator/full_shape"));
            assert!(yaml.contains("\"punctuator/import_preset\": null # typeriary-punct"));
            assert!(yaml.contains("\"punctuator/digit_separators\": \".:\" # typeriary-punct"));
            assert!(
                yaml.contains("\"punctuator/digit_separator_action\": commit # typeriary-punct")
            );
            assert_eq!(patch_schema_punct_yaml(&yaml, true), (yaml.clone(), false));
            let (unpatched, _) = unpatch_schema_custom_yaml(&yaml);
            assert_eq!(unpatched.unwrap().replace("\n}", "}"), original);
        }

        let manual_preset = "patch:\n  punctuator/import_preset: symbols\n  punctuator/digit_separators: \",\"\n  punctuator/digit_separator_action: default\n";
        let (yaml, changed) = patch_schema_punct_yaml(manual_preset, true);
        assert!(changed);
        assert!(yaml.contains("punctuator/half_shape") && yaml.contains("punctuator/full_shape"));
        assert!(yaml.contains("punctuator/import_preset: symbols"));
        assert!(yaml.contains("punctuator/digit_separators: \",\""));
        assert!(yaml.contains("punctuator/digit_separator_action: default"));
        assert_eq!(yaml.matches("punctuator/import_preset").count(), 1);
        assert_eq!(yaml.matches("punctuator/digit_separators").count(), 1);
        assert_eq!(yaml.matches("punctuator/digit_separator_action").count(), 1);

        let both_shapes =
            "patch:\n  punctuator/half_shape: {'.': a}\n  punctuator/full_shape: {'.': b}\n";
        assert_eq!(
            patch_schema_punct_yaml(both_shapes, true),
            (both_shapes.into(), false)
        );
    }

    #[test]
    fn weasel_horizontal_patch_preserves_user_style_and_unpatches_cleanly() {
        let (created, changed) = patch_weasel_custom_yaml(None, true);
        assert!(changed);
        let created = created.unwrap();
        assert!(created.contains(&format!(
            "\"style/horizontal\": true {WEASEL_STYLE_PATCH_MARKER}"
        )));
        assert_eq!(
            patch_weasel_custom_yaml(Some(&created), true),
            (Some(created.clone()), false)
        );
        assert_eq!(unpatch_weasel_custom_yaml(&created), (None, true));

        let with_font = "patch:\n  style/font_face: Microsoft YaHei\n";
        let (merged, changed) = patch_weasel_custom_yaml(Some(with_font), true);
        assert!(changed);
        let merged = merged.unwrap();
        assert!(merged.contains("style/font_face: Microsoft YaHei"));
        assert!(merged.contains("style/horizontal"));
        assert_eq!(
            unpatch_weasel_custom_yaml(&merged),
            (Some(with_font.into()), true)
        );

        for manual in [
            "patch:\n  style/horizontal: false\n",
            "patch:\n  style:\n    horizontal: false\n",
            "patch:\n  style: {horizontal: false}\n",
        ] {
            assert_eq!(
                patch_weasel_custom_yaml(Some(manual), true),
                (Some(manual.into()), false)
            );
        }

        let (inline, changed) =
            patch_weasel_custom_yaml_with_theme(None, true, RimeThemeMode::FireflyInline);
        assert!(changed);
        let inline = inline.unwrap();
        assert!(inline.contains("\"style/color_scheme\": firefly_glow_light"));
        assert!(inline.contains("\"style/color_scheme_dark\": firefly_glow_dark"));
        assert!(inline.contains("\"style/inline_preedit\": true"));
        assert!(inline.contains("\"style/mark_text\": \"\""));
        assert!(inline.contains("\"style/layout/border_width\": 1"));
        assert!(inline.contains("\"style/layout/margin_x\": 16"));
        assert!(inline.contains("\"style/layout/margin_y\": 9"));
        assert!(inline.contains("\"style/layout/hilite_padding_x\": 9"));
        assert!(inline.contains("\"style/layout/corner_radius\": 20"));
        assert!(inline.contains("\"style/layout/round_corner\": 15"));
        assert!(
            inline.contains("\"preset_color_schemes/firefly_glow_light/border_color\": 0xF5C1CB")
        );
        assert!(inline.contains(
            "\"preset_color_schemes/firefly_glow_dark/hilited_candidate_back_color\": 0x42F5D4"
        ));
        assert_eq!(
            patch_weasel_custom_yaml_with_theme(Some(&inline), true, RimeThemeMode::FireflyInline),
            (Some(inline.clone()), false)
        );

        let (stacked, changed) =
            patch_weasel_custom_yaml_with_theme(Some(&inline), true, RimeThemeMode::FireflyStacked);
        assert!(changed);
        let stacked = stacked.unwrap();
        assert!(stacked.contains("\"style/inline_preedit\": false"));
        assert!(stacked.contains("\"style/layout/corner_radius\": 18"));
        assert!(stacked.contains("\"style/layout/round_corner\": 14"));
        assert!(stacked.contains("\"style/layout/margin_y\": 10"));
        assert_eq!(unpatch_weasel_custom_yaml(&stacked), (None, true));

        // WeaselSetup.exe writes flat style/color_scheme & nested style: blocks; Firefly must override and restore cleanly.
        let weasel_setup = "customization:\n  distribution_code_name: Weasel\npatch:\n  \"style/color_scheme\": aqua\n  \"style/font_face\": Consolas\n  \"style/horizontal\": false\n";
        let (overridden, changed) = patch_weasel_custom_yaml_with_theme(
            Some(weasel_setup),
            true,
            RimeThemeMode::FireflyInline,
        );
        assert!(changed);
        let overridden = overridden.unwrap();
        assert!(overridden.contains("\"style/color_scheme\": firefly_glow_light"));
        assert!(overridden.contains("\"style/font_face\": \"Segoe UI Variable"));
        assert!(overridden.contains("# typeriary-theme-backup \"style/color_scheme\": aqua"));
        assert_eq!(
            patch_weasel_custom_yaml_with_theme(
                Some(&overridden),
                true,
                RimeThemeMode::FireflyInline,
            ),
            (Some(overridden.clone()), false)
        );
        assert_eq!(
            patch_weasel_custom_yaml_with_theme(Some(&overridden), true, RimeThemeMode::Default),
            (Some(weasel_setup.into()), true)
        );
        assert_eq!(
            unpatch_weasel_custom_yaml(&overridden),
            (Some(weasel_setup.into()), true)
        );
    }

    #[test]
    fn grammar_patch_targets_pinyin_preserves_manual_and_unpatches_cleanly() {
        let original = "patch:\n  menu/page_size: 5\n";
        let (yaml, changed) = patch_schema_grammar_yaml(original, "rime_ice", true);
        assert!(changed);
        for (key, val) in [
            ("grammar/language", WANXIANG_GRAMMAR_NAME),
            ("grammar/collocation_max_length", "6"),
            ("grammar/collocation_min_length", "2"),
            ("grammar/collocation_penalty", "-12"),
            ("grammar/non_collocation_penalty", "-12"),
            ("grammar/weak_collocation_penalty", "-24"),
            ("grammar/rear_penalty", "-18"),
            ("translator/contextual_suggestions", "true"),
            ("translator/max_homophones", "8"),
            ("translator/max_homographs", "7"),
        ] {
            assert!(
                yaml.contains(&format!("\"{key}\": {val} {GRAMMAR_PATCH_MARKER}")),
                "missing {key}: {val}"
            );
        }
        assert_eq!(
            patch_schema_grammar_yaml(&yaml, "rime_ice", true),
            (yaml.clone(), false)
        );
        assert_eq!(
            patch_schema_grammar_yaml(&yaml, "rime_ice", false),
            (original.into(), true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(&yaml),
            (Some(original.into()), true)
        );

        assert_eq!(
            patch_schema_grammar_yaml(original, "double_pinyin", true),
            (original.into(), false)
        );

        let manual = "patch:\n  grammar/language: custom_gram\n";
        assert_eq!(
            patch_schema_grammar_yaml(manual, "rime_ice", true),
            (manual.into(), false)
        );
    }

    #[test]
    fn cantonese_dict_is_well_formed_and_patch_coexists_with_corrector() {
        let mut lines = RIME_CANTONESE_DICT.lines();
        assert_eq!(lines.next(), Some("# Rime table"));
        let marker_pos = RIME_CANTONESE_DICT
            .lines()
            .position(|line| line == "# 此行之后不能写注释")
            .unwrap();
        let mut seen = std::collections::HashSet::new();
        for (idx, line) in RIME_CANTONESE_DICT.lines().enumerate().skip(marker_pos + 1) {
            assert!(
                !line.is_empty() && !line.starts_with('#'),
                "line {idx}: {line}"
            );
            let cols: Vec<_> = line.split('\t').collect();
            assert!((2..=3).contains(&cols.len()), "line {idx}: {line}");
            assert!(!cols[0].trim().is_empty(), "empty text on line {idx}");
            assert!(
                !cols[1].is_empty() && cols[1].bytes().all(|b| b.is_ascii_lowercase()),
                "invalid code on line {idx}: {line}"
            );
            assert!(
                seen.insert((cols[0], cols[1])),
                "duplicate entry on line {idx}: {line}"
            );
        }
        assert!(seen.contains(&("唔该", "wugai")));
        assert!(seen.contains(&("冇问题", "maowenti")));
        assert!(seen.contains(&("嘢", "ye")));

        let original = "patch:\n  menu/page_size: 5\n";
        let (with_corrector, _) = patch_schema_corrector_yaml(original, "rime_ice", true);
        let (yaml, changed) = patch_schema_cantonese_yaml(&with_corrector, "rime_ice", true);
        assert!(changed);
        assert!(yaml.contains(CORRECTOR_TRANSLATOR));
        assert!(yaml.contains(CANTONESE_TRANSLATOR));
        assert!(
            yaml.contains(
                "\"engine/translators/@after last\": table_translator@typeriary_cantonese"
            )
        );
        assert!(yaml.contains("\"typeriary_cantonese/user_dict\": typeriary_cantonese"));
        assert_eq!(
            patch_schema_cantonese_yaml(&yaml, "rime_ice", true),
            (yaml.clone(), false)
        );
        assert_eq!(
            patch_schema_cantonese_yaml(&yaml, "rime_ice", false),
            (with_corrector, true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(&yaml),
            (Some(original.into()), true)
        );
        assert_eq!(
            patch_schema_cantonese_yaml(original, "double_pinyin", true),
            (original.into(), false)
        );
        let manual = "patch:\n  typeriary_cantonese/user_dict: custom_cantonese\n";
        assert_eq!(
            patch_schema_cantonese_yaml(manual, "rime_ice", true),
            (manual.into(), false)
        );
    }

    #[test]
    fn context_patch_targets_pinyin_strips_legacy_predict_and_unpatches_cleanly() {
        let original = "patch:\n  menu/page_size: 5\n";
        let (yaml, changed) = patch_schema_context_yaml(original, "rime_ice", true);
        assert!(changed);
        assert!(yaml.contains(&format!(
            "\"engine/filters/@before 0\": {CONTEXT_FILTER} {CONTEXT_PATCH_MARKER}"
        )));
        assert_eq!(
            patch_schema_context_yaml(&yaml, "rime_ice", true),
            (yaml.clone(), false)
        );
        assert_eq!(
            patch_schema_context_yaml(&yaml, "rime_ice", false),
            (original.into(), true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(&yaml),
            (Some(original.into()), true)
        );
        assert_eq!(
            patch_schema_context_yaml(original, "double_pinyin", true),
            (original.into(), false)
        );

        let occupied = "patch:\n  \"engine/filters/@before 0\": custom_filter\n";
        let (yaml_occ, changed) = patch_schema_context_yaml(occupied, "rime_ice", true);
        assert!(changed);
        assert!(yaml_occ.contains(&format!(
            "\"engine/filters/@before 0 \": {CONTEXT_FILTER} {CONTEXT_PATCH_MARKER}"
        )));
        assert_eq!(
            unpatch_schema_custom_yaml(&yaml_occ),
            (Some(occupied.into()), true)
        );

        let manual = format!("patch:\n  \"engine/filters/@before 0\": {CONTEXT_FILTER}\n");
        assert_eq!(
            patch_schema_context_yaml(&manual, "rime_ice", true),
            (manual.clone(), false)
        );

        let with_legacy_predict = format!(
            "patch:\n  menu/page_size: 5\n  \"predictor/db\": predict-zhs.db {PREDICT_PATCH_MARKER}\n"
        );
        let (cleaned_disabled, changed) =
            patch_schema_context_yaml(&with_legacy_predict, "rime_ice", false);
        assert!(changed);
        assert_eq!(cleaned_disabled, original);
        let (cleaned_enabled, changed) =
            patch_schema_context_yaml(&with_legacy_predict, "rime_ice", true);
        assert!(changed);
        assert!(!cleaned_enabled.contains(PREDICT_PATCH_MARKER));
        assert!(cleaned_enabled.contains(CONTEXT_FILTER));
        assert_eq!(
            unpatch_schema_custom_yaml(&with_legacy_predict),
            (Some(original.into()), true)
        );

        assert!(RIME_CONTEXT_LUA_SCRIPT.contains(r#""op":"context","reply":true"#));
        assert!(RIME_CONTEXT_LUA_SCRIPT.contains(r#"pipe:read("*l")"#));
        assert!(RIME_CONTEXT_LUA_SCRIPT.contains(r#"line:gmatch("([^\t]+)\t(%d+)")"#));
        assert!(RIME_CONTEXT_LUA_SCRIPT.contains("max_scan = 24"));
        assert!(RIME_CONTEXT_LUA_SCRIPT.contains(r#"cand.type == "punct""#));
        assert!(RIME_CONTEXT_LUA_SCRIPT.contains("cand._end == first_end"));
    }

    #[test]
    fn default_ascii_patch_preserves_manual_overrides_and_unpatches_cleanly() {
        assert_eq!(patch_default_ascii_yaml(None, false), (None, false));

        let (created, changed) = patch_default_ascii_yaml(None, true);
        assert!(changed);
        let created = created.unwrap();
        for key in [
            "ascii_composer/switch_key/Shift_L",
            "ascii_composer/switch_key/Shift_R",
            "ascii_composer/switch_key/Caps_Lock",
        ] {
            assert!(
                created.contains(&format!(
                    "\"{key}\": commit_code {ASCII_SWITCH_PATCH_MARKER}"
                )),
                "missing {key}"
            );
        }
        assert_eq!(
            patch_default_ascii_yaml(Some(&created), true),
            (Some(created.clone()), false)
        );
        assert_eq!(unpatch_default_ascii_yaml(&created), (None, true));

        let with_schemas = "patch:\n  schema_list:\n    - schema: rime_ice\n";
        let (merged, changed) = patch_default_ascii_yaml(Some(with_schemas), true);
        assert!(changed);
        let merged = merged.unwrap();
        assert!(merged.contains("schema_list:"));
        assert_eq!(merged.matches(ASCII_SWITCH_PATCH_MARKER).count(), 3);
        assert_eq!(
            unpatch_default_ascii_yaml(&merged),
            (Some(with_schemas.into()), true)
        );

        for manual in [
            "patch:\n  ascii_composer:\n    switch_key:\n      Shift_L: noop\n",
            "patch:\n  ascii_composer/switch_key:\n    Shift_L: noop\n",
        ] {
            assert_eq!(
                patch_default_ascii_yaml(Some(manual), true),
                (Some(manual.into()), false)
            );
        }

        let partial_manual = "patch:\n  ascii_composer/switch_key/Shift_L: noop\n";
        let (partial, changed) = patch_default_ascii_yaml(Some(partial_manual), true);
        assert!(changed);
        let partial = partial.unwrap();
        assert!(partial.contains("ascii_composer/switch_key/Shift_L: noop"));
        assert!(!partial.contains(&format!(
            "\"ascii_composer/switch_key/Shift_L\": commit_code {ASCII_SWITCH_PATCH_MARKER}"
        )));
        assert!(partial.contains(&format!(
            "\"ascii_composer/switch_key/Shift_R\": commit_code {ASCII_SWITCH_PATCH_MARKER}"
        )));
        assert!(partial.contains(&format!(
            "\"ascii_composer/switch_key/Caps_Lock\": commit_code {ASCII_SWITCH_PATCH_MARKER}"
        )));
        assert_eq!(
            unpatch_default_ascii_yaml(&partial),
            (Some(partial_manual.into()), true)
        );
    }

    #[test]
    fn corrector_script_includes_extra_key_deletion_and_full_ok_ranking() {
        assert!(RIME_CORRECTOR_LUA_SCRIPT.contains("input:sub(i,i) == input:sub(i+1,i+1)"));
        assert!(RIME_CORRECTOR_LUA_SCRIPT.contains("local penalty = full_ok and 0.5 or 0"));
    }

    #[test]
    fn sequence_under_preceding_key_patches_cleanly_while_top_level_sequence_is_rejected() {
        let before_patch = "menu:\n- a\n- b\npatch:\n  menu/page_size: 7\n";
        let (patched, changed) = patch_schema_custom_yaml(Some(before_patch));
        assert!(changed && patched.contains(PROCESSOR));
        assert!(patched.contains("menu:\n- a\n- b\n"));

        let without_patch = "---\nswitches:\n- name: ascii_mode\n";
        let (patched, changed) = patch_schema_custom_yaml(Some(without_patch));
        assert!(changed && patched.contains("patch:\n") && patched.contains(PROCESSOR));

        for top_level_seq in ["- a\n- b\n", "---\n- a\n", "[a, b]\n", "{a: 1}\n"] {
            assert_eq!(
                patch_schema_custom_yaml(Some(top_level_seq)),
                (top_level_seq.into(), false),
                "{top_level_seq:?}"
            );
        }
    }

    #[test]
    fn space_padded_flow_mapping_and_first_entry_deletion_never_leave_leading_comma() {
        let padded = "patch: { }\n";
        let (step1, changed1) = patch_schema_custom_yaml(Some(padded));
        assert!(changed1 && !step1.contains("{ ,"));
        let (step2, changed2) = patch_schema_fuzzy_yaml(
            &step1,
            "rime_ice",
            &RimeFuzzyConfig {
                enabled: true,
                ..Default::default()
            },
        );
        assert!(changed2 && !step2.contains("{ ,"));
        let after_remove_first = remove_patch_lines(&step2, &[PATCH_MARKER]);
        assert!(!after_remove_first.contains("{ ,") && !after_remove_first.contains("{\n  ,"));

        let pre_padded_flow = format!(
            "patch: {{ \n  \"engine/processors/@next\": {PROCESSOR} {PATCH_MARKER}\n  , \"speller/algebra/+\": [\"derive/a/b/\"] {FUZZY_PATCH_MARKER}\n}}\n"
        );
        let cleaned = remove_patch_lines(&pre_padded_flow, &[PATCH_MARKER]);
        assert!(!cleaned.contains("{ ,") && !cleaned.contains(", \"speller"));
        assert!(cleaned.contains("  \"speller/algebra/+\":"));
    }

    #[test]
    fn parses_pair_event_and_composes_nested_pairs_at_caret() -> Result<()> {
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"pair","text":"【】"}"#)?,
            event(RimeOp::Pair, "【】")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"pair","text":"“”"}"#)?,
            event(RimeOp::Pair, "“”")
        );
        for bad in [
            r#"{"v":1,"op":"pair"}"#,
            r#"{"v":1,"op":"pair","text":""}"#,
            r#"{"v":1,"op":"pair","text":"【"}"#,
            r#"{"v":1,"op":"pair","text":"【】!"}"#,
            r#"{"v":1,"op":"pair","text":"a\n"}"#,
        ] {
            assert!(parse_rime_event(bad).is_err(), "{bad}");
        }

        let now = Instant::now();
        let scope = context(1, None);
        let mut engine = RimeComposerEngine::new();
        engine.ingest(scope.clone(), event(RimeOp::Pair, "【】"), now);
        assert_eq!(engine.draft_text(), Some("【】"));
        assert_eq!(engine.caret_from_end(), "】".len());

        engine.ingest(scope.clone(), event(RimeOp::Pair, "“”"), now);
        assert_eq!(engine.draft_text(), Some("【“”】"));
        assert_eq!(engine.caret_from_end(), "”】".len());

        engine.ingest(scope.clone(), event(RimeOp::Commit, "你界"), now);
        engine.ingest(scope.clone(), event(RimeOp::Backspace, ""), now);
        engine.ingest(scope.clone(), event(RimeOp::Commit, "好"), now);
        engine.ingest(scope.clone(), event(RimeOp::Ascii, "!"), now);
        assert_eq!(engine.draft_text(), Some("【“你好!”】"));

        // sync_from_uia_edit with identical text preserves caret_from_end.
        assert!(!engine.sync_from_uia_edit(scope.clone(), "【“你好!”】", None));
        assert_eq!(engine.caret_from_end(), "”】".len());

        let committed = engine.ingest(scope, event(RimeOp::Enter, ""), now).unwrap();
        assert_eq!(committed.text, "【“你好!”】");
        Ok(())
    }

    #[test]
    fn auto_pair_and_half_shape_patches_round_trip_cleanly() {
        let base = "patch:\n  schema_list:\n    - schema: rime_ice\n";
        let (schema_yaml, changed) = patch_schema_auto_pair_yaml(base, true);
        assert!(changed);
        assert!(schema_yaml.contains("\"typeriary/auto_pair_punct\": true # typeriary-auto-pair"));
        let (schema_yaml, changed) = patch_schema_half_shape_yaml(&schema_yaml, true);
        assert!(changed);
        assert!(schema_yaml.contains("\"typeriary/lock_half_shape\": true # typeriary-half-shape"));
        let (unpatched, changed) = unpatch_schema_custom_yaml(&schema_yaml);
        assert!(changed);
        assert_eq!(unpatched.as_deref(), Some(base));

        let (default_yaml, changed) = patch_default_half_shape_yaml(Some(base), true);
        assert!(changed);
        let default_yaml = default_yaml.unwrap();
        assert!(default_yaml.contains("Shift+space"));
        assert!(default_yaml.contains(HALF_SHAPE_PATCH_MARKER));
        let (default_yaml, changed) = unpatch_default_half_shape_yaml(&default_yaml);
        assert!(changed);
        assert_eq!(default_yaml.as_deref(), Some(base));

        let (only_hs, changed) = patch_default_half_shape_yaml(None, true);
        assert!(changed);
        assert_eq!(
            unpatch_default_half_shape_yaml(&only_hs.unwrap()),
            (None, true)
        );
    }

    #[test]
    fn uppercase_recognizer_patch_clears_only_uppercase_speller_schemas_and_preserves_overrides() {
        assert_eq!(
            schema_speller_handles_uppercase(
                "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA`\n"
            ),
            Some(true)
        );
        assert_eq!(
            schema_speller_handles_uppercase(
                "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcba # Built for Rime 1.13\n"
            ),
            Some(false)
        );
        assert_eq!(
            schema_speller_handles_uppercase(
                "speller:\n  alphabet: \"abcdefghijklmnopqrstuvwxyz;\" # comment\n"
            ),
            Some(false)
        );
        assert_eq!(
            schema_speller_handles_uppercase(
                "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA9876543210=\n"
            ),
            Some(false)
        );
        assert_eq!(
            schema_speller_handles_uppercase(
                "\"speller/alphabet\": 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ'\n"
            ),
            Some(true)
        );
        assert_eq!(
            schema_speller_handles_uppercase("schema:\n  name: demo\n"),
            None
        );

        let base = "patch:\n  menu/page_size: 5\n";
        let (patched, changed) = patch_schema_uppercase_yaml(base, true);
        assert!(changed);
        assert!(patched.contains("\"recognizer/patterns/uppercase\": \"\" # typeriary-uppercase"));
        assert_eq!(
            patch_schema_uppercase_yaml(&patched, true),
            (patched.clone(), false)
        );
        assert_eq!(
            patch_schema_uppercase_yaml(&patched, false),
            (base.to_owned(), true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(&patched),
            (Some(base.to_owned()), true)
        );

        for manual in [
            "patch:\n  recognizer:\n    patterns:\n      uppercase: \"^[A-Z]+$\"\n",
            "patch:\n  recognizer/patterns:\n    uppercase: \"^[A-Z]+$\"\n",
            "patch:\n  \"recognizer/patterns/uppercase\": \"^[A-Z]+$\"\n",
        ] {
            assert_eq!(
                patch_schema_uppercase_yaml(manual, true),
                (manual.to_owned(), false),
                "{manual}"
            );
        }
    }

    #[test]
    fn pair_upgrade_and_natural_pinyin_symbols_dict_round_trip_cleanly() -> Result<()> {
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"pair_upgrade","text":"『』"}"#)?,
            event(RimeOp::PairUpgrade, "『』")
        );
        assert_eq!(
            parse_rime_event(r#"{"v":1,"op":"pair_upgrade","text":"〈〉"}"#)?,
            event(RimeOp::PairUpgrade, "〈〉")
        );
        for bad in [
            r#"{"v":1,"op":"pair_upgrade","text":""}"#,
            r#"{"v":1,"op":"pair_upgrade","text":"【】"}"#,
            r#"{"v":1,"op":"pair_upgrade","text":"“”"}"#,
        ] {
            assert!(parse_rime_event(bad).is_err(), "{bad}");
        }

        let now = Instant::now();
        let scope = context(1, None);
        let mut engine = RimeComposerEngine::new();
        engine.ingest(scope.clone(), event(RimeOp::Commit, "引用"), now);
        engine.ingest(scope.clone(), event(RimeOp::Pair, "「」"), now);
        assert_eq!(engine.draft_text(), Some("引用「」"));
        assert!(engine.can_upgrade_empty_pair("『』"));
        assert!(!engine.can_upgrade_empty_pair("〈〉"));

        // Immediate second `{` upgrades `「|」` -> `『|』` keeping caret centered.
        engine.ingest(scope.clone(), event(RimeOp::PairUpgrade, "『』"), now);
        assert_eq!(engine.draft_text(), Some("引用『』"));
        assert_eq!(engine.caret_from_end(), "』".len());
        assert!(!engine.can_upgrade_empty_pair("『』"));

        // Nested `<` twice inside `『|』` produces `『〈|〉』`.
        engine.ingest(scope.clone(), event(RimeOp::Pair, "《》"), now);
        assert!(engine.can_upgrade_empty_pair("〈〉"));
        engine.ingest(scope.clone(), event(RimeOp::PairUpgrade, "〈〉"), now);
        engine.ingest(scope.clone(), event(RimeOp::Commit, "卷一"), now);
        assert_eq!(engine.draft_text(), Some("引用『〈卷一〉』"));

        // Validate typeriary_symbols.txt Rime table format and patch round-trip.
        let mut seen = std::collections::BTreeSet::new();
        let mut after_header = false;
        for (idx, line) in RIME_SYMBOLS_DICT.lines().enumerate() {
            if line.starts_with('#') {
                assert!(
                    !after_header,
                    "comment not allowed after table header on line {idx}"
                );
                continue;
            }
            if line.trim().is_empty() {
                continue;
            }
            after_header = true;
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(
                cols.len(),
                3,
                "expected 3 tab columns on line {idx}: {line}"
            );
            assert!(!cols[0].is_empty() && !cols[1].is_empty());
            assert!(
                cols[1].bytes().all(|b| b.is_ascii_lowercase()),
                "invalid pinyin code on line {idx}: {line}"
            );
            assert!(cols[2].parse::<u32>().is_ok_and(|w| w > 0));
            assert!(
                seen.insert((cols[0], cols[1])),
                "duplicate symbol entry on line {idx}: {line}"
            );
        }
        for expected in [
            ("「」", "yinhao"),
            ("『』", "shuangzhijiao"),
            ("·", "jiangehao"),
            ("℃", "sheshidu"),
            ("×", "chenghao"),
            ("÷", "chuhao"),
            ("±", "zhengfu"),
            ("→", "jiantou"),
        ] {
            assert!(seen.contains(&expected), "missing {expected:?}");
        }

        let base = "patch:\n  menu/page_size: 5\n";
        let (patched, changed) = patch_schema_symbols_yaml(base, "rime_ice", true);
        assert!(changed && patched.contains(SYMBOLS_TRANSLATOR));
        assert_eq!(
            patch_schema_symbols_yaml(&patched, "rime_ice", true),
            (patched.clone(), false)
        );
        assert_eq!(
            patch_schema_symbols_yaml(&patched, "rime_ice", false),
            (base.to_owned(), true)
        );
        assert_eq!(
            unpatch_schema_custom_yaml(&patched),
            (Some(base.to_owned()), true)
        );
        Ok(())
    }

    #[test]
    fn shift_combo_guard_runs_before_release_early_return_and_blocks_combo_toggles() {
        let guard_pos = RIME_ASCII_LUA_SCRIPT
            .find("capture.handle_shift_guard")
            .expect("typeriary_capture_ascii.lua must call capture.handle_shift_guard");
        let release_pos = RIME_ASCII_LUA_SCRIPT
            .find("if key:release() then")
            .expect("typeriary_capture_ascii.lua must check key:release()");
        assert!(
            guard_pos < release_pos,
            "Shift combo guard must inspect Shift release events before early-returning on key:release()"
        );

        for snippet in [
            "function M.handle_shift_guard(key, env)",
            "local XK_SHIFT_L = 0xffe1",
            "local XK_SHIFT_R = 0xffe2",
            "local function make_shift_press_event(code)",
            "s.combo = true",
            "s.replaying = true",
            "env.engine:process_key(press_ev)",
            "sg.suppress_until = os.clock() + SHIFT_PAIR_SUPPRESS_SEC",
        ] {
            assert!(
                RIME_LUA_SCRIPT.contains(snippet),
                "missing Shift guard logic in typeriary_capture.lua: {snippet}"
            );
        }
    }
}
