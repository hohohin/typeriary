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
pub(crate) const PATCH_MARKER: &str = "# typeriary-capture";
pub(crate) const FUZZY_PATCH_MARKER: &str = "# typeriary-fuzzy";
pub(crate) const CORRECTOR_TRANSLATOR: &str = "lua_translator@*typeriary_corrector";
pub(crate) const CORRECTOR_PATCH_MARKER: &str = "# typeriary-corrector";
pub(crate) const PUNCT_PATCH_MARKER: &str = "# typeriary-punct";
pub(crate) const WEASEL_STYLE_PATCH_MARKER: &str = "# typeriary-style";
pub(crate) const WEASEL_THEME_PATCH_MARKER: &str = "# typeriary-theme";
pub(crate) const GRAMMAR_PATCH_MARKER: &str = "# typeriary-grammar";
pub(crate) const CANTONESE_DICT_NAME: &str = "typeriary_cantonese";
pub(crate) const CANTONESE_DICT_FILE: &str = "typeriary_cantonese.txt";
pub(crate) const CANTONESE_TRANSLATOR: &str = "table_translator@typeriary_cantonese";
pub(crate) const CANTONESE_PATCH_MARKER: &str = "# typeriary-cantonese";
pub(crate) const CONTEXT_FILTER: &str = "lua_filter@*typeriary_context";
pub(crate) const CONTEXT_PATCH_MARKER: &str = "# typeriary-context";
pub(crate) const ASCII_SWITCH_PATCH_MARKER: &str = "# typeriary-ascii";
pub(crate) const PREDICT_PATCH_MARKER: &str = "# typeriary-predict";
pub const WANXIANG_GRAMMAR_FILE: &str = "wanxiang-lts-zh-hans.gram";
pub const WANXIANG_GRAMMAR_NAME: &str = "wanxiang-lts-zh-hans";
const FUZZY_ALGEBRA_KEY: &str = "speller/algebra/+";
const NEXT: &str = "engine/processors/@next";
const AFTER_LAST: &str = "engine/processors/@after last";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RimeOp {
    Commit,
    Ascii,
    Paste,
    Backspace,
    Composing,
    Context,
    Enter,
    Clear,
    Cancel,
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
        RimeOp::Composing => matches!(event.text.as_str(), "0" | "1"),
        RimeOp::Paste
        | RimeOp::Backspace
        | RimeOp::Context
        | RimeOp::Enter
        | RimeOp::Clear
        | RimeOp::Cancel => event.text.is_empty(),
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
}

impl Draft {
    fn new(context: RimeContext) -> Self {
        Self {
            context,
            session_id: next_session_id(),
            buffer: String::new(),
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
            let key = scope_key(context, focus);
            if let Some(index) = self
                .suspended
                .iter()
                .position(|(saved, _, _)| *saved == key)
            {
                let (_, _, mut draft) = self.suspended.remove(index).unwrap();
                draft.context = context.clone();
                self.draft = Some(draft);
            }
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
        true
    }

    pub fn clear_scope(&mut self, context: Option<&RimeContext>, focus: Option<usize>) {
        if let Some(context) = context.or_else(|| self.context()) {
            let key = scope_key(context, focus);
            self.suspended.retain(|(saved, _, _)| saved != &key);
        }
        self.draft = None;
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
        if matches!(event.op, RimeOp::Composing | RimeOp::Context) {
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
                let remaining = MAX_DRAFT_BYTES - draft.buffer.len();
                draft
                    .buffer
                    .push_str(bounded_prefix(&event.text, remaining));
            }
            RimeOp::Backspace => {
                draft.buffer.pop();
            }
            RimeOp::Composing
            | RimeOp::Context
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

local function send_enter_query()
  sequence = sequence + 1
  local pipe = io.open(pipe_name, "r+b")
  if not pipe then return false end
  local ok, reply = pcall(function()
    local line = '{"v":1,"op":"enter","reply":true,"source":' .. quote(source)
        .. ',"sequence":' .. sequence .. '}\n'
    if not pipe:write(line) or not pipe:flush() then return nil end
    return pipe:read(1)
  end)
  local closed = pipe:close()
  return ok and closed and reply == "1"
end

function M.init(env)
  env.select_all = false
  env.composing = false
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
    env.update_connection = env.engine.context.update_notifier:connect(function(ctx)
      pcall(function()
        local active = ctx:is_composing()
        if active ~= env.composing then
          env.composing = active
          send("composing", active and "1" or "0")
        end
      end)
    end)
  end)
end

function M.func(key, env)
  local result = 2
  pcall(function()
    if key:release() or key:alt() or key:super()
        or env.engine.context:is_composing() then return end
    local code = key.keycode
    -- Modifier presses can occur between selecting and replacing the text.
    if code >= 0xffe1 and code <= 0xffee then return end
    if (key:ctrl() and (code == 0x76 or code == 0x56))
        or (key:shift() and code == 0xff63) then
      if env.select_all then
        env.select_all = false
        send("clear")
      end
      send("paste")
      return
    end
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
      elseif send_enter_query() then
        result = 1
      end
    elseif code == 0xff1b then
      send("cancel")
    elseif code == 0xff08 then
      send("backspace")
    elseif code >= 0x20 and code <= 0x7e then
      send("ascii", string.char(code))
    end
  end)
  return result
end

function M.fini(env)
  if env.commit_connection then
    pcall(function() env.commit_connection:disconnect() end)
    env.commit_connection = nil
  end
  if env.update_connection then
    pcall(function() env.update_connection:disconnect() end)
    env.update_connection = nil
  end
  if env.composing then
    env.composing = false
    send("composing", "0")
  end
end

return M
"#;

pub const RIME_CONTEXT_LUA_SCRIPT: &str = r#"
local M = {}
local pipe_name = "\\\\.\\pipe\\typeriary-rime-v1"
local source = "ctx" .. tostring(os.time()) .. tostring(M)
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

local function has_two_utf8_chars(text)
  local count = 0
  for i = 1, #text do
    local b = text:byte(i)
    if b < 0x80 or b >= 0xC0 then
      count = count + 1
      if count >= 2 then return true end
    end
  end
  return false
end

local function fetch_context()
  sequence = sequence + 1
  local pipe = io.open(pipe_name, "r+b")
  if not pipe then return nil end
  local ok, line = pcall(function()
    local req = '{"v":1,"op":"context","reply":true,"source":' .. quote(source)
        .. ',"sequence":' .. sequence .. '}\n'
    if not pipe:write(req) or not pipe:flush() then return nil end
    return pipe:read("*l")
  end)
  pipe:close()
  if not ok or not line then return nil end
  line = line:gsub("\r$", "")
  if #line == 0 then return nil end
  local exact, multi = {}, {}
  for term, w in line:gmatch("([^\t]+)\t(%d+)") do
    local weight = tonumber(w)
    if weight and weight > 0 then
      local prev = exact[term]
      if not prev or weight > prev then
        exact[term] = weight
      end
    end
  end
  for term, weight in pairs(exact) do
    if has_two_utf8_chars(term) then
      multi[#multi + 1] = { term = term, weight = weight }
    end
  end
  if next(exact) == nil then return nil end
  return { exact = exact, multi = multi }
end

function M.init(env)
  env.cache = nil
  env.last_input = ""
  env.last_fetch = -1
  pcall(function()
    env.commit_connection = env.engine.context.commit_notifier:connect(function()
      env.last_input = ""
      env.last_fetch = -1
    end)
  end)
end

function M.func(input, env)
  local cache = nil
  pcall(function()
    local ctx = env.engine and env.engine.context
    local cur = ctx and ctx.input or ""
    if type(cur) ~= "string" or #cur == 0 then
      env.cache = nil
      env.last_input = ""
      return
    end
    local now = os.clock()
    local last_input = env.last_input or ""
    local last_fetch = env.last_fetch or -1
    local is_new = (#cur <= 1 and cur ~= last_input)
        or #last_input == 0
        or cur:sub(1, #last_input) ~= last_input
    local expired = last_fetch < 0 or now < last_fetch or (now - last_fetch) > 0.4
    if is_new or expired then
      env.cache = fetch_context()
      env.last_fetch = now
    end
    env.last_input = cur
    cache = env.cache
  end)
  if not cache then
    for cand in input:iter() do
      yield(cand)
    end
    return
  end
  local max_scan = 24
  local scanned = 0
  local flushed = false
  local first_end = nil
  local boosted = {}
  local rest = {}
  local function flush()
    if flushed then return end
    flushed = true
    if #boosted > 0 then
      table.sort(boosted, function(a, b)
        if a.weight ~= b.weight then return a.weight > b.weight end
        return a.idx < b.idx
      end)
      for i = 1, #boosted do
        yield(boosted[i].cand)
      end
    end
    for i = 1, #rest do
      yield(rest[i])
    end
    boosted, rest = nil, nil
  end
  for cand in input:iter() do
    if flushed then
      yield(cand)
    else
      scanned = scanned + 1
      if scanned == 1 then
        if cand.type == "punct" then
          flushed = true
          yield(cand)
        else
          first_end = cand._end
        end
      end
      if not flushed then
        local score = 0
        if cand.type ~= "punct" and cand._end == first_end then
          local text = cand.text
          if text and #text > 0 then
            local w = cache.exact[text]
            if w then
              score = w * 2
            else
              for i = 1, #cache.multi do
                local item = cache.multi[i]
                if #text >= #item.term and text:find(item.term, 1, true) then
                  local sub = item.weight * 2 - 1
                  if sub > score then score = sub end
                end
              end
            end
          end
        end
        if score > 0 then
          boosted[#boosted + 1] = { cand = cand, weight = score, idx = scanned }
        else
          rest[#rest + 1] = cand
        end
        if scanned >= max_scan then
          flush()
        end
      end
    end
  end
  flush()
end

function M.fini(env)
  if env.commit_connection then
    pcall(function() env.commit_connection:disconnect() end)
    env.commit_connection = nil
  end
  env.cache = nil
  env.last_input = nil
  env.last_fetch = nil
end

return M
"#;

pub const RIME_CANTONESE_DICT: &str = concat!(
    "# Rime table\n",
    "# coding: utf-8\n",
    "#@/db_name\ttyperiary_cantonese.txt\n",
    "#@/db_type\ttabledb\n",
    "#\n",
    "# 粤语常用口语字词（按普通话全拼检索，供混输方案加载）\n",
    "#\n",
    "# 此行之后不能写注释\n",
    "咗\tzuo\t10\n",
    "嘢\tye\t10\n",
    "冇\tmao\t10\n",
    "唔\twu\t10\n",
    "喺\txi\t10\n",
    "咁\tgan\t10\n",
    "睇\tti\t10\n",
    "啲\tdi\t10\n",
    "嘅\tge\t10\n",
    "佢\tqu\t10\n",
    "哋\tdi\t10\n",
    "畀\tbi\t10\n",
    "啱\tan\t10\n",
    "啱\tyan\t10\n",
    "攰\tgui\t10\n",
    "嚟\tli\t10\n",
    "乜\tmie\t10\n",
    "乜\tme\t10\n",
    "揾\twen\t10\n",
    "瞓\tfen\t10\n",
    "攞\tluo\t10\n",
    "嗰\tge\t10\n",
    "嬲\tniao\t10\n",
    "黐\tchi\t10\n",
    "咩\tmie\t10\n",
    "喎\two\t10\n",
    "啫\tze\t10\n",
    "晒\tshai\t10\n",
    "晒\tsai\t10\n",
    "靓\tliang\t10\n",
    "掂\tdian\t10\n",
    "咪\tmi\t10\n",
    "嘈\tcao\t10\n",
    "梗\tgeng\t10\n",
    "倾\tqing\t10\n",
    "唔该\twugai\t200\n",
    "唔该晒\twugaishai\t180\n",
    "唔该晒\twugaisai\t160\n",
    "唔好意思\twuhaoyisi\t180\n",
    "多谢晒\tduoxieshai\t180\n",
    "多谢晒\tduoxiesai\t160\n",
    "冇问题\tmaowenti\t200\n",
    "唔使\twushi\t180\n",
    "唔使客气\twushikeqi\t180\n",
    "搞掂\tgaodian\t200\n",
    "好掂\thaodian\t150\n",
    "唔掂\twudian\t150\n",
    "得闲\tdexian\t180\n",
    "唔得闲\twudexian\t180\n",
    "差唔多\tchawuduo\t180\n",
    "冇计\tmaoji\t150\n",
    "冇得顶\tmaodeding\t180\n",
    "冇得弹\tmaodetan\t150\n",
    "冇得讲\tmaodejiang\t150\n",
    "冇办法\tmaobanfa\t180\n",
    "求其\tqiuqi\t150\n",
    "黐线\tchixian\t160\n",
    "唔知\twuzhi\t180\n",
    "唔知道\twuzhidao\t180\n",
    "唔得\twude\t180\n",
    "唔得啦\twudela\t150\n",
    "唔好\twuhao\t180\n",
    "唔系\twuxi\t180\n",
    "唔够\twugou\t150\n",
    "唔想\twuxiang\t180\n",
    "唔会\twuhui\t180\n",
    "唔要\twuyao\t160\n",
    "唔记得\twujide\t180\n",
    "唔错\twucuo\t180\n",
    "唔同\twutong\t180\n",
    "唔明\twuming\t160\n",
    "唔明白\twumingbai\t160\n",
    "唔怕\twupa\t150\n",
    "唔用\twuyong\t150\n",
    "唔信\twuxin\t150\n",
    "唔关\twuguan\t150\n",
    "唔啱\twuan\t150\n",
    "唔似\twusi\t150\n",
    "唔攰\twugui\t150\n",
    "唔舒服\twushufu\t160\n",
    "唔开心\twukaixin\t160\n",
    "唔钟意\twuzhongyi\t180\n",
    "唔可以\twukeyi\t160\n",
    "唔应该\twuyinggai\t160\n",
    "唔可能\twukeneng\t160\n",
    "唔一定\twuyiding\t160\n",
    "都唔\tdouwu\t150\n",
    "冇事\tmaoshi\t180\n",
    "冇人\tmaoren\t180\n",
    "冇时间\tmaoshijian\t180\n",
    "冇用\tmaoyong\t160\n",
    "冇得\tmaode\t160\n",
    "冇乜\tmaomie\t160\n",
    "冇乜嘢\tmaomieye\t180\n",
    "冇意思\tmaoyisi\t160\n",
    "冇错\tmaocuo\t180\n",
    "冇见\tmaojian\t150\n",
    "冇理\tmaoli\t150\n",
    "都冇\tdoumao\t160\n",
    "喺度\txidu\t200\n",
    "喺边\txibian\t160\n",
    "喺边度\txibiandu\t180\n",
    "喺呢度\txinidu\t180\n",
    "喺嗰度\txigedu\t180\n",
    "喺屋企\txiwuqi\t180\n",
    "咁样\tganyang\t200\n",
    "咁多\tganduo\t180\n",
    "咁好\tganhao\t180\n",
    "咁快\tgankuai\t180\n",
    "咁慢\tganman\t150\n",
    "咁大\tganda\t160\n",
    "咁细\tganxi\t150\n",
    "咁嘅\tgange\t150\n",
    "咁点\tgandian\t160\n",
    "咁就\tganjiu\t180\n",
    "咁易\tganyi\t150\n",
    "咁难\tgannan\t160\n",
    "咁早\tganzao\t160\n",
    "咁迟\tganchi\t160\n",
    "咁贵\tgangui\t160\n",
    "咁平\tganping\t150\n",
    "咁靓\tganliang\t160\n",
    "点解\tdianjie\t200\n",
    "点样\tdianyang\t180\n",
    "点算\tdiansuan\t180\n",
    "点做\tdianzuo\t180\n",
    "点讲\tdianjiang\t180\n",
    "点知\tdianzhi\t160\n",
    "点办\tdianban\t150\n",
    "点都\tdiandou\t150\n",
    "点好\tdianhao\t150\n",
    "仲有\tzhongyou\t200\n",
    "仲未\tzhongwei\t180\n",
    "仲系\tzhongxi\t180\n",
    "仲要\tzhongyao\t180\n",
    "仲好\tzhonghao\t160\n",
    "仲多\tzhongduo\t150\n",
    "仲可以\tzhongkeyi\t160\n",
    "系咪\tximi\t200\n",
    "系唔系\txiwuxi\t180\n",
    "系呀\txiya\t180\n",
    "系啦\txila\t180\n",
    "系啰\txiluo\t160\n",
    "系嘅\txige\t160\n",
    "系咁\txigan\t160\n",
    "系咁样\txiganyang\t160\n",
    "就系\tjiuxi\t180\n",
    "都系\tdouxi\t180\n",
    "但系\tdanxi\t180\n",
    "梗系\tgengxi\t180\n",
    "原来系\tyuanlaixi\t160\n",
    "乜嘢\tmieye\t200\n",
    "乜嘢\tmeye\t160\n",
    "有乜\tyoumie\t160\n",
    "有乜嘢\tyoumieye\t180\n",
    "做乜\tzuomie\t180\n",
    "做乜嘢\tzuomieye\t180\n",
    "讲乜\tjiangmie\t160\n",
    "讲乜嘢\tjiangmieye\t180\n",
    "睇乜\ttimie\t150\n",
    "睇乜嘢\ttimieye\t160\n",
    "食乜\tshimie\t150\n",
    "食乜嘢\tshimieye\t160\n",
    "食嘢\tshiye\t180\n",
    "饮嘢\tyinye\t160\n",
    "做嘢\tzuoye\t180\n",
    "买嘢\tmaiye\t180\n",
    "讲嘢\tjiangye\t180\n",
    "听嘢\ttingye\t150\n",
    "睇嘢\ttiye\t160\n",
    "写嘢\txieye\t150\n",
    "揾嘢\twenye\t160\n",
    "攞嘢\tluoye\t160\n",
    "好嘢\thaoye\t180\n",
    "正嘢\tzhengye\t160\n",
    "睇下\ttixia\t180\n",
    "睇到\ttidao\t160\n",
    "睇见\ttijian\t150\n",
    "睇完\ttiwan\t150\n",
    "睇书\ttishu\t150\n",
    "睇戏\ttixi\t160\n",
    "睇住\ttizhu\t150\n",
    "睇咗\ttizuo\t160\n",
    "睇晒\ttishai\t150\n",
    "好睇\thaoti\t160\n",
    "做咗\tzuozuo\t160\n",
    "食咗\tshizuo\t160\n",
    "去咗\tquzuo\t180\n",
    "买咗\tmaizuo\t160\n",
    "发咗\tfazuo\t160\n",
    "讲咗\tjiangzuo\t160\n",
    "听咗\ttingzuo\t150\n",
    "忘咗\twangzuo\t150\n",
    "记咗\tjizuo\t150\n",
    "写咗\txiezuo\t150\n",
    "收咗\tshouzuo\t150\n",
    "打咗\tdazuo\t150\n",
    "嚟咗\tlizuo\t160\n",
    "畀咗\tbizuo\t160\n",
    "一啲\tyidi\t160\n",
    "一啲啲\tyididi\t160\n",
    "有啲\tyoudi\t180\n",
    "呢啲\tnidi\t180\n",
    "嗰啲\tgedi\t180\n",
    "边啲\tbiandi\t160\n",
    "快啲\tkuaidi\t180\n",
    "慢啲\tmandi\t150\n",
    "早啲\tzaodi\t160\n",
    "迟啲\tchidi\t160\n",
    "好啲\thaodi\t180\n",
    "多啲\tduodi\t160\n",
    "少啲\tshaodi\t160\n",
    "我哋\twodi\t180\n",
    "你哋\tnidi\t180\n",
    "佢哋\tqudi\t180\n",
    "人哋\trendi\t160\n",
    "我嘅\twoge\t180\n",
    "你嘅\tnige\t180\n",
    "佢嘅\tquge\t180\n",
    "呢度\tnidu\t180\n",
    "呢个\tnige\t180\n",
    "呢边\tnibian\t180\n",
    "嗰度\tgedu\t180\n",
    "嗰个\tgege\t180\n",
    "嗰边\tgebian\t180\n",
    "边度\tbiandu\t180\n",
    "边个\tbiange\t180\n",
    "入边\trubian\t150\n",
    "出边\tchubian\t150\n",
    "畀我\tbiwo\t180\n",
    "畀你\tbini\t180\n",
    "畀佢\tbiqu\t160\n",
    "畀钱\tbiqian\t160\n",
    "啱啱\tangang\t180\n",
    "啱啱\tyangang\t160\n",
    "啱好\tanhao\t160\n",
    "啱晒\tanshai\t150\n",
    "出嚟\tchuli\t180\n",
    "入嚟\truli\t180\n",
    "过嚟\tguoli\t180\n",
    "返嚟\tfanli\t180\n",
    "上嚟\tshangli\t160\n",
    "落嚟\tluoli\t160\n",
    "攞嚟\tluoli\t160\n",
    "乱嚟\tluanli\t160\n",
    "揾人\twenren\t160\n",
    "揾到\twendao\t180\n",
    "揾钱\twenqian\t160\n",
    "揾工\twengong\t160\n",
    "瞓觉\tfenjiao\t180\n",
    "好攰\thaogui\t180\n",
    "好嬲\thaoniao\t160\n",
    "好似\thaosi\t180\n",
    "好正\thaozheng\t180\n",
    "好劲\thaojing\t160\n",
    "好靓\thaoliang\t180\n",
    "好食\thaoshi\t180\n",
    "好惨\thaocan\t160\n",
    "好惊\thaojing\t160\n",
    "好嘈\thaocao\t150\n",
    "好衰\thaoshuai\t150\n",
    "好细\thaoxi\t150\n",
    "钟意\tzhongyi\t200\n",
    "好钟意\thaozhongyi\t180\n",
    "好晒\thaoshai\t150\n",
    "完晒\twanshai\t150\n",
    "食晒\tshishai\t160\n",
    "买晒\tmaishai\t150\n",
    "做晒\tzuoshai\t160\n",
    "屋企\twuqi\t200\n",
    "屋企人\twuqiren\t180\n",
    "返屋企\tfanwuqi\t180\n",
    "返工\tfangong\t180\n",
    "返学\tfanxue\t160\n",
    "收工\tshougong\t180\n",
    "听日\ttingri\t180\n",
    "寻日\txunri\t160\n",
    "听晚\ttingwan\t160\n",
    "寻晚\txunwan\t160\n",
    "朝早\tzhaozao\t160\n",
    "晏昼\tyanzhou\t160\n",
    "夜麻麻\tyemama\t150\n",
    "而家\terjia\t180\n",
    "依家\tyijia\t180\n",
    "头先\ttouxian\t180\n",
    "等阵\tdengzhen\t180\n",
    "等一阵\tdengyizhen\t180\n",
    "一阵间\tyizhenjian\t160\n",
    "转头\tzhuantou\t160\n",
    "同埋\ttongmai\t180\n",
    "一齐\tyiqi\t180\n",
    "倾计\tqingji\t180\n",
    "倾偈\tqingji\t160\n",
    "吹水\tchuishui\t180\n",
    "埋单\tmaidan\t180\n",
    "打边炉\tdabianlu\t180\n",
    "行街\txingjie\t180\n",
    "出街\tchujie\t180\n",
    "拍拖\tpaituo\t180\n",
    "冲凉\tchongliang\t180\n",
    "起身\tqishen\t160\n",
    "走先\tzouxian\t180\n",
    "帮手\tbangshou\t180\n",
    "靓仔\tliangzai\t180\n",
    "靓女\tliangnv\t180\n",
    "细路\txilu\t160\n",
    "细路仔\txiluzai\t180\n",
    "细佬\txilao\t180\n",
    "细妹\tximei\t180\n",
    "老豆\tlaodou\t180\n",
    "老母\tlaomu\t160\n",
    "后生仔\thoushengzai\t160\n",
    "衰仔\tshuaizai\t150\n",
    "傻仔\tshazai\t150\n",
    "咪住\tmizhu\t150\n",
    "咪走\tmizou\t150\n",
    "咪理\tmili\t150\n",
    "咪讲\tmijiang\t150\n",
    "咪做\tmizuo\t150\n",
    "咪玩\tmiwan\t150\n",
    "咪嘈\tmicao\t150\n",
    "食饭\tshifan\t180\n",
    "煲剧\tbaoju\t180\n",
    "冻柠茶\tdongningcha\t180\n",
    "冻奶茶\tdongnaicha\t180\n",
    "菠萝油\tboluoyou\t180\n",
    "干炒牛河\tganchaoniuhe\t180\n",
    "车仔面\tchezaimian\t180\n",
    "云吞面\tyuntunmian\t180\n",
    "老火汤\tlaohuotang\t180\n",
    "白切鸡\tbaiqieji\t180\n",
    "烧腊\tshaola\t160\n",
    "鸡蛋仔\tjidanzi\t180\n",
    "鱼蛋\tyudan\t160\n",
    "牛杂\tniuza\t180\n",
    "萝卜糕\tluobogao\t180\n",
    "马蹄糕\tmataigao\t160\n",
    "粟米\tsumi\t160\n",
    "芥兰\tjielan\t160\n",
    "通菜\ttongcai\t160\n"
);

pub const RIME_CORRECTOR_LUA_SCRIPT: &str = r#"
local M = {}

-- Keyboard spellings of complete toneless syllables (including syllabic nasals).
local syllables = {}
for syllable in ([[
a ai an ang ao e ei en eng er o ou m n ng hm hng
ba bai ban bang bao bei ben beng bi bian biao bie bin bing bo bu
pa pai pan pang pao pei pen peng pi pian piao pie pin ping po pou pu
ma mai man mang mao me mei men meng mi mian miao mie min ming miu mo mou mu
fa fan fang fei fen feng fiao fo fou fu
da dai dan dang dao de dei den deng di dia dian diao die ding diu dong dou du duan dui dun duo
ta tai tan tang tao te tei teng ti tian tiao tie ting tong tou tu tuan tui tun tuo
na nai nan nang nao ne nei nen neng ni nian niang niao nie nin ning niu nong nou nu nuan nuo nun nv nve nue
la lai lan lang lao le lei leng lia li lian liang liao lie lin ling liu lo long lou lu luan lun luo lv lve lue
ga gai gan gang gao ge gei gen geng gong gou gu gua guai guan guang gui gun guo
ka kai kan kang kao ke kei ken keng kong kou ku kua kuai kuan kuang kui kun kuo
ha hai han hang hao he hei hen heng hong hou hu hua huai huan huang hui hun huo
ji jia jian jiang jiao jie jin jing jiong jiu ju juan jue jun
qi qia qian qiang qiao qie qin qing qiong qiu qu quan que qun
xi xia xian xiang xiao xie xin xing xiong xiu xu xuan xue xun
zha zhai zhan zhang zhao zhe zhei zhen zheng zhi zhong zhou zhu zhua zhuai zhuan zhuang zhui zhun zhuo
cha chai chan chang chao che chen cheng chi chong chou chu chua chuai chuan chuang chui chun chuo
sha shai shan shang shao she shei shen sheng shi shou shu shua shuai shuan shuang shui shun shuo
ran rang rao re ren reng ri rong rou ru rua ruan rui run ruo
za zai zan zang zao ze zei zen zeng zi zong zou zu zuan zui zun zuo
ca cai can cang cao ce cen ceng ci cong cou cu cuan cui cun cuo
sa sai san sang sao se sen seng si song sou su suan sui sun suo
ya yan yang yao ye yi yin ying yo yong you yu yuan yue yun
wa wai wan wang wei wen weng wo wu
]]):gmatch("%S+") do
  syllables[syllable] = true
end

local function segment_full(s)
  local count, furthest = { [0] = 0 }, 0
  for pos = 0, #s - 1 do
    if count[pos] then
      for last = pos + 1, math.min(pos + 6, #s) do
        if syllables[s:sub(pos + 1, last)] then
          count[last] = math.min(count[last] or math.huge, count[pos] + 1)
          furthest = math.max(furthest, last)
        end
      end
    end
  end
  return count[#s] ~= nil, count[furthest], furthest + 1
end

local neighbors = {
  q="wa", w="eqas", e="wrsd", r="etdf", t="ryfg", y="tugh", u="yihj", i="uojk", o="iplk", p="ol",
  a="sqwz", s="dawexz", d="sferxc", f="dgrtcv", g="fhtyvb", h="gjyubn", j="hkuinm", k="jliom", l="kop",
  z="asx", x="zcsd", c="xvdf", v="cbfg", b="vngh", n="bmhj", m="njk",
}

local function repairs(input, full_ok, bad_pos)
  local result, seen = {}, { [input] = true }
  local function add(fixed, tier)
    if seen[fixed] then return end
    seen[fixed] = true
    local ok, count = segment_full(fixed)
    if ok then
      result[#result + 1] = { fixed = fixed, tier = tier, count = count, order = #result + 1 }
    end
  end
  for i = 1, #input - 1 do
    add(input:sub(1,i-1) .. input:sub(i+1,i+1) .. input:sub(i,i) .. input:sub(i+2), 1)
    if input:sub(i,i) == input:sub(i+1,i+1) then
      add(input:sub(1,i) .. input:sub(i+2), 1)
    end
  end
  for i = 1, #input do
    local prefix, suffix = input:sub(1,i), input:sub(i+1)
    if prefix:match("[zcs]$") and not suffix:match("^h") then add(prefix .. "h" .. suffix, 2) end
    if prefix:match("[aeio]n$") then add(prefix .. "g" .. suffix, 2) end
    -- xu+a is segmentable even when the intended single syllable was xuan.
    if prefix:match("[jqx]ua$") then add(prefix .. "n" .. suffix, 2) end
    if not full_ok and prefix:match("[zcs]h$") and suffix:match("^g") then
      add(prefix .. "an" .. suffix, 2)
    end
  end
  if not full_ok then
    for i = math.max(1, bad_pos-2), math.min(#input+1, bad_pos+2) do
      for letter in ("hgniuaeo"):gmatch(".") do
        add(input:sub(1,i-1) .. letter .. input:sub(i), 2)
      end
    end
    for i = math.max(1, bad_pos-2), math.min(#input, bad_pos+2) do
      add(input:sub(1,i-1) .. input:sub(i+1), 2)
    end
  end
  if #input >= 4 and #input <= 12 and (not full_ok or #result < 3) then
    for i = 1, #input do
      local ch = input:sub(i, i)
      local prev = i > 1 and neighbors[input:sub(i-1, i-1)] or nil
      local next_n = i < #input and neighbors[input:sub(i+1, i+1)] or nil
      if (prev and prev:find(ch, 1, true)) or (next_n and next_n:find(ch, 1, true)) then
        add(input:sub(1,i-1) .. input:sub(i+1), 2)
      end
    end
  end
  local function replace(first, last)
    for i = first, last do
      for letter in neighbors[input:sub(i,i)]:gmatch(".") do
        add(input:sub(1,i-1) .. letter .. input:sub(i+1), 3)
      end
    end
  end
  local try_all_keys = #input <= 10 and #result < 3
  if not full_ok then replace(math.max(1,bad_pos-1), math.min(#input,bad_pos+1)) end
  if try_all_keys then replace(1, #input) end
  table.sort(result, function(a, b)
    if a.tier ~= b.tier then return a.tier < b.tier end
    if a.count ~= b.count then return a.count < b.count end
    return a.order < b.order
  end)
  return result
end

local function translator(env, name)
  local ok, component = pcall(Component.Translator, env.engine, "", name)
  if ok and component then return component end
  ok, component = pcall(Component.Translator, env.engine, env.engine.schema, "", name)
  if ok then return component end
end

function M.init(env)
  local schema = env.engine.schema
  local config = schema and schema.config
  -- In Weasel 0.17 a bare ticket with an empty namespace reads "/dictionary".
  -- Bind the component to the same "translator" section as the schema's native engine.
  if config and config:get_string("translator/dictionary") then
    env.translator = translator(env, "script_translator@translator")
  end
  env.translator = env.translator or translator(env, "script_translator")
  if not config or config:get_string("melt_eng/dictionary") then
    env.eng_translator = translator(env, "table_translator@melt_eng")
  end
end

local function is_phrase(c)
  return c.type == "phrase" or c.type == "user_phrase"
end

-- Translators can expose thousands of prefix completions. Never drain the iterator.
local function probe(translator, input, seg, limit, accept)
  local translation = translator:query(input, seg)
  if translation then
    local scans = 0
    for cand in translation:iter() do
      if accept(cand) then return true end
      scans = scans + 1
      if scans >= limit then break end
    end
  end
  return false
end

local function correct(input, seg, env, output)
  if env.eng_translator then
    local ok, exact = pcall(probe, env.eng_translator, input, seg, 8, function(c)
      return c._end == seg._end and c.text:lower() == input
    end)
    if ok and exact then return end
  end
  local full_ok, _, bad_pos = segment_full(input)
  if full_ok and probe(env.translator, input, seg, 2, function(c)
    return c._end == seg._end and is_phrase(c)
  end) then return end

  local seen, seconds, sentences = {}, {}, {}
  local function emit(cand, fixed)
    if seen[cand.text] then return end
    seen[cand.text] = true
    local c = Candidate("corrector", seg.start, seg._end, cand.text, "〔" .. fixed .. "〕")
    local penalty = full_ok and 0.5 or 0
    pcall(function() c.quality = (cand.quality or 0) - penalty end)
    output[#output+1] = c
  end
  local fixes = repairs(input, full_ok, bad_pos)
  for i = 1, math.min(6, #fixes) do
    local fixed = fixes[i].fixed
    local phrases, sentence = {}, nil
    probe(env.translator, fixed, seg, 8, function(c)
      -- Native offsets refer to the queried spelling, which may be longer than input.
      if c._end == seg.start + #fixed and not seen[c.text] then
        if is_phrase(c) and (not phrases[1] or phrases[1].text ~= c.text) then
          phrases[#phrases+1] = c
        elseif not full_ok and c.type == "sentence" and not sentence then
          sentence = c
        end
      end
      return #phrases == 2
    end)
    if phrases[1] then
      emit(phrases[1], fixed)
      if #output == 4 then return end
      if phrases[2] then seconds[#seconds+1] = {phrases[2], fixed} end
    elseif sentence then
      sentences[#sentences+1] = {sentence, fixed}
    end
  end
  -- Give distinct spellings a slot before filling with homophones or synthetic sentences.
  for _, batch in ipairs({seconds, sentences}) do
    for _, item in ipairs(batch) do
      emit(item[1], item[2])
      if #output == 4 then return end
    end
  end
end

function M.func(input, seg, env)
  if env.busy then return end
  if not env.translator or #input < 3 or #input > 20 or not input:match("^[a-z]+$") then return end
  env.busy = true
  local output = {}
  local ok = pcall(correct, input, seg, env, output)
  -- A translation coroutine may be discarded after its first yield.
  env.busy = false
  if ok then for _, c in ipairs(output) do yield(c) end end
end

function M.fini(env)
  env.translator, env.eng_translator, env.busy = nil, nil, false
end

return M
"#;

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
    if existing.contains(PROCESSOR) {
        return (existing.to_owned(), false);
    }
    let key = free_list_key(existing, NEXT, AFTER_LAST);
    let entry = format!("\"{key}\": {PROCESSOR} {PATCH_MARKER}");
    insert_schema_patch(existing, &entry, None)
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
                ("`", "`", "｀"),
                ("{", "{", "｛"),
                ("|", "|", "｜"),
                ("}", "}", "｝"),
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
                if value.starts_with('{') && flow_mapping_end(value, Some("horizontal")).is_some_and(|(_, _, pos)| pos.is_some()) {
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

pub fn patch_weasel_custom_yaml_with_theme(
    existing: Option<&str>,
    horizontal: bool,
    theme: RimeThemeMode,
) -> (Option<String>, bool) {
    let base = existing.unwrap_or("");
    let mut yaml = remove_patch_lines(base, &[WEASEL_STYLE_PATCH_MARKER, WEASEL_THEME_PATCH_MARKER]);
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
                ("style/inline_preedit", if inline { "true" } else { "false" }),
                ("style/preedit_type", "composition"),
                ("style/antialias_mode", "default"),
                ("style/hover_type", "semi_light"),
                ("style/label_format", "\"%s\""),
                ("style/mark_text", "\"\""),
                (
                    "style/font_face",
                    "\"Segoe UI Variable, Noto Sans SC, Microsoft YaHei UI\"",
                ),
                ("style/label_font_face", "\"Segoe UI Variable, Noto Sans SC\""),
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

pub fn patch_weasel_custom_yaml(existing: Option<&str>, horizontal: bool) -> (Option<String>, bool) {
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
            CONTEXT_PATCH_MARKER,
            PREDICT_PATCH_MARKER,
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
        let processor = RIME_LUA_SCRIPT.split_once("function M.func").unwrap().1;
        assert!(
            processor
                .contains("if code == 0x61 or code == 0x41 then\n        env.select_all = true")
        );
        assert!(processor.contains(
            r#"if (key:ctrl() and (code == 0x76 or code == 0x56))
        or (key:shift() and code == 0xff63) then
      if env.select_all then
        env.select_all = false
        send("clear")
      end
      send("paste")
      return"#
        ));
    }

    #[test]
    fn suspended_drafts_restore_only_matching_window_pid_control_and_peer() {
        let now = Instant::now();
        let original = context(11, Some("甲"));
        let focus = Some(12);
        let mut drafts = RimeComposerEngine::new();
        drafts.ingest(original.clone(), event(RimeOp::Commit, "旧稿"), now);
        drafts.suspend(focus, now);
        let mut other_pid = original.clone();
        other_pid.process_id += 1;
        for (other, hwnd) in [
            (context(11, Some("乙")), focus),
            (context(12, Some("甲")), focus),
            (other_pid, focus),
            (original.clone(), Some(14)),
        ] {
            drafts.restore_or_seed(&other, hwnd, None, now);
            assert_eq!(drafts.draft_text(), None);
        }
        let mut updated = original;
        updated.window_title = "新标题".into();
        drafts.restore_or_seed(&updated, focus, None, now);
        drafts.ingest(updated.clone(), event(RimeOp::Commit, "继续"), now);
        let commit = drafts
            .ingest_focused(updated, event(RimeOp::Enter, ""), focus, now)
            .unwrap();
        assert_eq!(
            (commit.window_title.as_str(), commit.text.as_str()),
            ("新标题", "旧稿继续")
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
        drafts.restore_or_seed(&context(0, None), None, None, now);
        assert!(drafts.draft_text().is_none());
        drafts.restore_or_seed(&context(1, None), None, None, now + DRAFT_TTL);
        assert!(drafts.draft_text().is_none() && drafts.suspended.is_empty());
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
        assert!(engine.ingest(scope.clone(), event(RimeOp::Composing, "1"), now).is_none());
        assert!(engine.draft_text().is_none());
        engine.ingest(scope.clone(), event(RimeOp::Commit, "你好"), now);
        assert!(engine.ingest(scope.clone(), event(RimeOp::Composing, "1"), now).is_none());
        assert_eq!(engine.draft_text(), Some("你好"));
        assert!(engine.ingest(scope.clone(), event(RimeOp::Composing, "0"), now).is_none());
        assert!(engine.ingest(scope, event(RimeOp::Context, ""), now).is_none());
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
            assert!(yaml.contains("\"punctuator/digit_separator_action\": commit # typeriary-punct"));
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
        assert!(created.contains(&format!("\"style/horizontal\": true {WEASEL_STYLE_PATCH_MARKER}")));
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
        assert!(inline.contains("\"preset_color_schemes/firefly_glow_light/border_color\": 0xF5C1CB"));
        assert!(inline.contains("\"preset_color_schemes/firefly_glow_dark/hilited_candidate_back_color\": 0x42F5D4"));
        assert_eq!(
            patch_weasel_custom_yaml_with_theme(Some(&inline), true, RimeThemeMode::FireflyInline),
            (Some(inline.clone()), false)
        );

        let (stacked, changed) = patch_weasel_custom_yaml_with_theme(
            Some(&inline),
            true,
            RimeThemeMode::FireflyStacked,
        );
        assert!(changed);
        let stacked = stacked.unwrap();
        assert!(stacked.contains("\"style/inline_preedit\": false"));
        assert!(stacked.contains("\"style/layout/corner_radius\": 18"));
        assert!(stacked.contains("\"style/layout/round_corner\": 14"));
        assert!(stacked.contains("\"style/layout/margin_y\": 10"));
        assert_eq!(unpatch_weasel_custom_yaml(&stacked), (None, true));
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
            assert!(!line.is_empty() && !line.starts_with('#'), "line {idx}: {line}");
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
        assert!(yaml.contains("\"engine/translators/@after last\": table_translator@typeriary_cantonese"));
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
                created.contains(&format!("\"{key}\": commit_code {ASCII_SWITCH_PATCH_MARKER}")),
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
        let (step2, changed2) =
            patch_schema_fuzzy_yaml(&step1, "rime_ice", &RimeFuzzyConfig { enabled: true, ..Default::default() });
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
}
