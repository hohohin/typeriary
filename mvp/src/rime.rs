use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{store::NewCommit, unix_time_ms};

pub const RIME_PIPE_NAME: &str = r"\\.\pipe\typeriary-rime-v1";
pub(crate) const MAX_EVENT_BYTES: usize = 64 * 1024;
const MAX_DRAFT_BYTES: usize = 32 * 1024;
const DEDUP_WINDOW: Duration = Duration::from_secs(10);
const CLEAR_SUPPRESS_WINDOW: Duration = Duration::from_secs(2);
pub(crate) const PROCESSOR: &str = "lua_processor@*typeriary_capture";
pub(crate) const PATCH_MARKER: &str = "# typeriary-capture";
const NEXT: &str = "engine/processors/@next";
const AFTER_LAST: &str = "engine/processors/@after last";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RimeOp {
    Commit,
    Ascii,
    Backspace,
    Enter,
    Clear,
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
        RimeOp::Backspace | RimeOp::Enter | RimeOp::Clear => event.text.is_empty(),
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
    fn same_scope(&self, other: &Self) -> bool {
        self.window_id == other.window_id
            && self.process_id == other.process_id
            && self.peer_name == other.peer_name
    }
}

#[derive(Default)]
pub struct RimeComposerEngine {
    draft: Option<Draft>,
}

struct Draft {
    context: RimeContext,
    session_id: u64,
    buffer: String,
}

impl Draft {
    fn new(context: RimeContext) -> Self {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1 << 31);
        Self {
            context,
            session_id: (u64::from(std::process::id()) << 32)
                + NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
            buffer: String::new(),
        }
    }

    fn commit(&self, reason: &str) -> Option<NewCommit> {
        (!self.buffer.trim().is_empty()).then(|| NewCommit {
            timestamp_ms: unix_time_ms(),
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

impl RimeComposerEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ingest(
        &mut self,
        context: RimeContext,
        event: RimePipeEvent,
        _now: Instant,
    ) -> Option<NewCommit> {
        self.switch_context(&context);
        if event.op == RimeOp::Enter {
            return self.flush("EnterCommit");
        }
        if event.op == RimeOp::Clear {
            self.discard();
            return None;
        }
        let draft = self.draft.get_or_insert_with(|| Draft::new(context));
        match event.op {
            RimeOp::Commit | RimeOp::Ascii => {
                let remaining = MAX_DRAFT_BYTES - draft.buffer.len();
                let mut end = remaining.min(event.text.len());
                while !event.text.is_char_boundary(end) {
                    end -= 1;
                }
                draft.buffer.push_str(&event.text[..end]);
            }
            RimeOp::Backspace => {
                draft.buffer.pop();
            }
            RimeOp::Enter | RimeOp::Clear => unreachable!(),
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

    pub(crate) fn context(&self) -> Option<&RimeContext> {
        self.draft.as_ref().map(|draft| &draft.context)
    }

    pub fn discard(&mut self) {
        self.draft = None;
    }

    fn flush(&mut self, reason: &str) -> Option<NewCommit> {
        self.draft.take()?.commit(reason)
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

pub const RIME_LUA_SCRIPT: &str = r#"
local M = {}
local pipe_name = "\\\\.\\pipe\\typeriary-rime-v1"
local source = tostring(os.time()) .. tostring(M)
local sequence = 0
local escapes = {
  ['\\'] = '\\\\', ['"'] = '\\"',
  ['\n'] = '\\n', ['\r'] = '\\r', ['\t'] = '\\t',
}

local function quote(text)
  return '"' .. text:gsub('[%z\1-\31\\"]', function(ch)
    return escapes[ch] or string.format('\\u%04x', ch:byte())
  end) .. '"'
end

local function send(op, text)
  if text and #text > 65536 then return end
  sequence = sequence + 1
  local line = '{"v":1,"op":"' .. op .. '","source":' .. quote(source)
      .. ',"sequence":' .. sequence
  if text then line = line .. ',"text":' .. quote(text) end
  line = line .. '}\n'
  -- Keep each write within the server's inbound buffer. Busy or absent pipes drop the event.
  if #line > 65536 then return end
  local pipe = io.open(pipe_name, "wb")
  if not pipe then return end
  pcall(function()
    pipe:write(line)
    pipe:flush()
  end)
  pipe:close()
end

function M.init(env)
  env.select_all = false
  pcall(function()
    env.commit_connection = env.engine.context.commit_notifier:connect(function(ctx)
      pcall(function()
        local text = ctx:get_commit_text()
        if text and #text > 0 then
          if env.select_all then
            env.select_all = false
            send("clear")
          end
          send("commit", text)
        end
      end)
    end)
  end)
end

function M.func(key, env)
  pcall(function()
    if key:release() or key:alt() or key:super()
        or env.engine.context:is_composing() then return end
    local code = key.keycode
    -- Modifier presses can occur between selecting and replacing the text.
    if code >= 0xffe1 and code <= 0xffee then return end
    if key:ctrl() then
      if code == 0x61 or code == 0x41 then
        env.select_all = true
      elseif (code == 0x78 or code == 0x58) and env.select_all then
        env.select_all = false
        send("clear")
      else
        env.select_all = false
      end
      return
    end
    if env.select_all then
      env.select_all = false
      if code == 0xff08 or code == 0xffff then
        send("clear")
        return
      elseif code >= 0x20 and code <= 0x7e then
        send("clear")
        send("ascii", string.char(code))
        return
      end
    end
    if code == 0xff0d or code == 0xff8d then
      if key:shift() then
        send("commit", "\n")
      else
        send("enter")
      end
    elseif code == 0xff08 then
      send("backspace")
    elseif code >= 0x20 and code <= 0x7e then
      send("ascii", string.char(code))
    end
  end)
  return 2
end

function M.fini(env)
  if env.commit_connection then
    pcall(function() env.commit_connection:disconnect() end)
    env.commit_connection = nil
  end
end

return M
"#;

pub fn patch_schema_custom_yaml(existing: Option<&str>) -> (String, bool) {
    let existing = existing.unwrap_or_default();
    if existing.contains(PROCESSOR) {
        return (existing.to_owned(), false);
    }
    let newline = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let occupied = |key: &str| {
        existing.lines().any(|line| {
            yaml_entry(line.trim_start()).is_some_and(|(existing_key, _)| existing_key == key)
                || line.contains(&format!("\"{key}\":"))
                || line.contains(&format!("'{key}':"))
        })
    };
    let key = if !occupied(NEXT) {
        NEXT.to_owned()
    } else if !occupied(AFTER_LAST) {
        AFTER_LAST.to_owned()
    } else {
        // RIME accepts trailing spaces in @next and treats them as the same list index.
        let mut key = format!("{NEXT} ");
        while occupied(&key) {
            key.push(' ');
        }
        key
    };
    let entry = format!("\"{key}\": {PROCESSOR} {PATCH_MARKER}");
    let mut lines = existing.split_inclusive('\n');
    let mut offset = 0;
    while let Some(line) = lines.next() {
        let end = offset + line.len();
        if let Some(("patch", value)) = yaml_entry(line.trim_start_matches('\u{feff}').trim_end()) {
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
                        indent = Some(indent.map_or(spaces, |old: usize| old.min(spaces)));
                        insertion = child_end;
                    }
                }
            } else if let Some(empty) = ["{}", "null", "~"].into_iter().find(|empty| {
                value.strip_prefix(empty).is_some_and(|tail| {
                    tail.trim().is_empty() || tail.trim_start().starts_with('#')
                })
            }) {
                let start = offset + line.find(value).unwrap();
                yaml.replace_range(start..start + empty.len(), "");
                insertion -= empty.len();
            } else if value.starts_with('{')
                && let Some(close) = flow_mapping_end(value)
            {
                let separator = if value[..close].trim_end().ends_with(',') {
                    ""
                } else {
                    ", "
                };
                let start = offset + line.find(value).unwrap();
                yaml.insert_str(
                    start + close,
                    &format!("{newline}  {separator}{entry}{newline}",),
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

fn flow_mapping_end(value: &str) -> Option<usize> {
    let mut depth = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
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
        match ch {
            '"' | '\'' => quote = Some(ch),
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            '#' if index == 0 || value.as_bytes()[index - 1].is_ascii_whitespace() => break,
            _ => {}
        }
    }
    None
}

pub fn unpatch_schema_custom_yaml(existing: &str) -> (Option<String>, bool) {
    let yaml: String = existing
        .split_inclusive('\n')
        .filter(|line| !line.trim_end().ends_with(PATCH_MARKER))
        .collect();
    let changed = yaml.len() != existing.len();
    let empty = yaml.trim_start_matches('\u{feff}').lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line == "patch:"
    });
    ((!empty).then_some(yaml), changed)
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
        for line in [
            r#"{"v":2,"op":"enter"}"#,
            r#"{"v":1,"op":"noop"}"#,
            r#"{"v":1,"op":"enter","text":"hello"}"#,
            r#"{"v":1,"op":"clear","text":"x"}"#,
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
}
