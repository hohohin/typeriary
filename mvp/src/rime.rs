use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{config::RimeFuzzyConfig, store::NewCommit, unix_time_ms};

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
pub(crate) const GRAMMAR_PATCH_MARKER: &str = "# typeriary-grammar";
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
        RimeOp::Paste | RimeOp::Backspace | RimeOp::Enter | RimeOp::Clear | RimeOp::Cancel => {
            event.text.is_empty()
        }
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
        if event.op == RimeOp::Composing {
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
            RimeOp::Composing | RimeOp::Paste | RimeOp::Enter | RimeOp::Clear | RimeOp::Cancel => {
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
        local active = ctx:is_composing() and true or false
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

pub fn patch_weasel_custom_yaml(existing: Option<&str>, horizontal: bool) -> (Option<String>, bool) {
    let base = existing.unwrap_or("");
    let mut yaml = remove_patch_lines(base, &[WEASEL_STYLE_PATCH_MARKER]);
    if horizontal && !has_nested_style_horizontal(&yaml) {
        let entry = format!("\"style/horizontal\": true {WEASEL_STYLE_PATCH_MARKER}");
        yaml = insert_schema_patch(&yaml, &entry, Some("style/horizontal")).0;
    }
    let result = (!is_empty_patch_doc(&yaml)).then_some(yaml);
    let changed = result.as_deref() != existing;
    (result, changed)
}

pub fn unpatch_weasel_custom_yaml(existing: &str) -> (Option<String>, bool) {
    patch_weasel_custom_yaml(Some(existing), false)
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
            ("translator/contextual_suggestions", "true"),
            ("translator/max_homophones", "7"),
            ("translator/max_homographs", "7"),
        ] {
            let entry = format!("\"{key}\": {value} {GRAMMAR_PATCH_MARKER}");
            yaml = insert_schema_patch(&yaml, &entry, Some(key)).0;
        }
    }
    let changed = yaml != existing;
    (yaml, changed)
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
        assert!(parse_wire_event(r#"{"v":1,"op":"enter","reply":true}"#)?.reply);
        assert!(!parse_wire_event(r#"{"v":1,"op":"enter"}"#)?.reply);
        for line in [
            r#"{"v":2,"op":"enter"}"#,
            r#"{"v":1,"op":"noop"}"#,
            r#"{"v":1,"op":"enter","text":"hello"}"#,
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
        assert!(engine.ingest(scope, event(RimeOp::Composing, "0"), now).is_none());
        assert_eq!(engine.draft_text(), Some("你好"));
        assert!(RIME_LUA_SCRIPT.contains("update_notifier:connect"));
        assert!(RIME_LUA_SCRIPT.contains("ctx:is_composing()"));
        assert!(RIME_LUA_SCRIPT.contains(r#"send("composing""#));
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
    }

    #[test]
    fn grammar_patch_targets_pinyin_preserves_manual_and_unpatches_cleanly() {
        let original = "patch:\n  menu/page_size: 5\n";
        let (yaml, changed) = patch_schema_grammar_yaml(original, "rime_ice", true);
        assert!(changed);
        assert!(yaml.contains(&format!(
            "\"grammar/language\": {WANXIANG_GRAMMAR_NAME} {GRAMMAR_PATCH_MARKER}"
        )));
        assert!(yaml.contains("translator/contextual_suggestions"));
        assert_eq!(patch_schema_grammar_yaml(&yaml, "rime_ice", true), (yaml.clone(), false));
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
