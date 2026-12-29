local M = {}
local pipe_name = "\\\\.\\pipe\\typeriary-rime-v1"
local source = tostring(os.time()) .. tostring(M)
local sequence = 0
local select_all = false
local suppress_next_commit = nil
local ignore_next_left_until = 0
local last_empty_pair = nil
local XK_SHIFT_L = 0xffe1
local XK_SHIFT_R = 0xffe2
local SHIFT_TAP_MAX_SEC = 0.5
local SHIFT_REPEAT_STALE_SEC = 1.25
local SHIFT_PAIR_SUPPRESS_SEC = 0.15
local zh_pairs = {
  [0x5b] = "【】", -- [
  [0x7b] = "「」", -- { (Shift+[)
  [0x28] = "（）", -- (
  [0x3c] = "《》", -- <
  [0x22] = "“”",   -- "
  [0x27] = "‘’",   -- '
}
local zh_pair_upgrades = {
  ["「」"] = "『』",
  ["《》"] = "〈〉",
}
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

local function read_bool_opt(env, key, default_val)
  local ok, val = pcall(function()
    local cfg = env.engine and env.engine.schema and env.engine.schema.config
    if not cfg then return nil end
    return cfg:get_bool(key)
  end)
  if ok and val ~= nil then return val end
  return default_val
end

local function shift_guard_state(env)
  local s = env.shift_guard
  if not s then
    s = {
      down = { [XK_SHIFT_L] = false, [XK_SHIFT_R] = false },
      last_at = 0,
      down_at = nil,
      candidate = nil,
      combo = false,
      replaying = false,
      held_back = false,
      suppress_until = 0,
    }
    env.shift_guard = s
  end
  return s
end

local function make_shift_press_event(code)
  if KeyEvent == nil then return nil end
  local ok, ev = pcall(KeyEvent, code, 0)
  if ok and ev and ev.keycode == code and not ev:release() then return ev end
  local name = (code == XK_SHIFT_L) and "Shift_L" or "Shift_R"
  ok, ev = pcall(KeyEvent, name)
  if ok and ev and ev.keycode == code and not ev:release() then return ev end
  return nil
end

function M.handle_shift_guard(key, env)
  local s = shift_guard_state(env)
  if s.replaying then
    return 2
  end
  local code = key.keycode
  local is_shift = (code == XK_SHIFT_L or code == XK_SHIFT_R)
  local now = os.clock()
  if not is_shift then
    -- Note: Weasel strips kShiftMask for ASCII symbols translated by ToUnicodeEx
    -- (e.g. Shift+4 -> '$', Shift+[ -> '{'), so never clear s.down on printable keys.
    if s.down[XK_SHIFT_L] or s.down[XK_SHIFT_R] or s.candidate ~= nil then
      s.combo = true
      s.candidate = nil
    end
    return nil
  end

  local other = (code == XK_SHIFT_L) and XK_SHIFT_R or XK_SHIFT_L
  local other_mod = key:ctrl() or key:alt() or key:super()

  if key:release() then
    local was_candidate = (s.candidate == code)
    local was_held_back = s.held_back
    local down_at = s.down_at
    local combo = s.combo
    s.down[code] = false
    s.candidate = nil
    if not s.down[other] then
      s.combo = false
      s.down_at = nil
      s.held_back = false
    else
      s.combo = true
    end
    local within_tap = down_at ~= nil and now >= down_at and (now - down_at) <= SHIFT_TAP_MAX_SEC
    if was_candidate and not combo and not s.down[other] and not other_mod and within_tap then
      if was_held_back then
        local press_ev = make_shift_press_event(code)
        if press_ev and env.engine and env.engine.process_key then
          s.replaying = true
          pcall(function() env.engine:process_key(press_ev) end)
          s.replaying = false
        end
      end
      return 2
    end
    -- Return kRejected (0) so ascii_composer never sees combo/repeat/long-hold/orphan
    -- Shift releases, while Windows and the host app still receive the native keyup.
    return 0
  end

  local stale = s.down[code] and (now < s.last_at or (now - s.last_at) > SHIFT_REPEAT_STALE_SEC)
  if stale then
    s.down[code] = false
    if not s.down[other] then
      s.candidate = nil
      s.combo = false
      s.down_at = nil
      s.held_back = false
    end
  end
  if s.down[code] then
    -- Ignore Windows typematic key-repeat on an already-held Shift key so ascii_composer
    -- cannot re-arm shift_key_pressed_ after a combo key like Shift+4 (￥).
    s.last_at = now
    return 0
  end

  s.down[code] = true
  s.last_at = now
  local suppressed = s.suppress_until > 0 and now <= s.suppress_until
  if s.down[other] or other_mod or suppressed then
    s.combo = true
    s.candidate = nil
    s.held_back = true
    return 0
  end

  s.candidate = code
  s.combo = false
  s.down_at = now
  local can_replay = env.engine and env.engine.process_key and (make_shift_press_event(code) ~= nil)
  if can_replay then
    -- Hold Shift press back from ascii_composer until a clean standalone release confirms a tap.
    s.held_back = true
    return 0
  end
  s.held_back = false
  return 2
end

function M.init_pre(env)
  env.lock_half_shape = read_bool_opt(env, "typeriary/lock_half_shape", false)
  env.auto_pair_punct = read_bool_opt(env, "typeriary/auto_pair_punct", false)
  env.shift_guard = nil
  shift_guard_state(env)
  if env.lock_half_shape then
    pcall(function()
      local ctx = env.engine and env.engine.context
      if ctx and ctx:get_option("full_shape") then
        ctx:set_option("full_shape", false)
      end
    end)
  end
end

function M.init(env)
  select_all = false
  suppress_next_commit = nil
  ignore_next_left_until = 0
  last_empty_pair = nil
  env.composing = false
  env.lock_half_shape = read_bool_opt(env, "typeriary/lock_half_shape", false)
  pcall(function()
    local ctx = env.engine and env.engine.context
    if ctx and env.lock_half_shape and ctx:get_option("full_shape") then
      ctx:set_option("full_shape", false)
    end
    env.commit_connection = env.engine.context.commit_notifier:connect(function(ctx)
      pcall(function()
        local text = ctx:get_commit_text()
        if text and #text > 0 then
          if suppress_next_commit ~= nil and text == suppress_next_commit then
            suppress_next_commit = nil
            return
          end
          last_empty_pair = nil
          if select_all then
            select_all = false
            send("clear")
          end
          send("commit", text)
        end
      end)
    end)
    env.update_connection = env.engine.context.update_notifier:connect(function(ctx)
      pcall(function()
        local active = ctx:is_composing()
        if active then
          last_empty_pair = nil
        end
        if active ~= env.composing then
          env.composing = active
          send("composing", active and "1" or "0")
        end
      end)
    end)
    env.option_connection = env.engine.context.option_update_notifier:connect(function(c, name)
      pcall(function()
        if env.lock_half_shape and name == "full_shape" and c:get_option("full_shape") then
          c:set_option("full_shape", false)
        end
      end)
    end)
  end)
end

local function handle_key_inner(key, env)
  if env.engine.context:is_composing() then return 2 end
  local code = key.keycode
  -- Modifier presses can occur between selecting and replacing the text.
  if code >= 0xffe1 and code <= 0xffee then return 2 end
  if key:alt() and (code == 0x73 or code == 0x53) then
    select_all = false
    send("clear")
    return 2
  end
  if key:alt() or key:super() then return 2 end
  if (key:ctrl() and (code == 0x76 or code == 0x56))
      or (key:shift() and code == 0xff63) then
    if select_all then
      select_all = false
      send("clear")
    end
    send("paste")
    return 2
  end
  if key:ctrl() then
    if code == 0x61 or code == 0x41 then
      select_all = true
    elseif (code == 0x78 or code == 0x58) and select_all then
      select_all = false
      send("clear")
    elseif code == 0xff0d or code == 0xff8d then
      select_all = false
      send("clear")
    elseif code == 0x7a or code == 0x5a
        or code == 0x79 or code == 0x59
        or code == 0x78 or code == 0x58 then
      select_all = false
      send("resync")
    else
      select_all = false
    end
    return 2
  end
  if select_all then
    select_all = false
    if code == 0xff08 or code == 0xffff then
      send("clear")
      return 2
    elseif code >= 0x20 and code <= 0x7e then
      send("clear")
      send("ascii", string.char(code))
      return 2
    end
  end
  if code == 0xff0d or code == 0xff8d then
    if key:shift() then
      send("commit", "\n")
    elseif send_enter_query() then
      return 1
    end
  elseif code == 0xff1b then
    send("cancel")
  elseif code == 0xff08 then
    send("backspace")
  elseif code == 0xff51 and ignore_next_left_until > 0 then
    local now = os.clock()
    if now <= ignore_next_left_until then
      ignore_next_left_until = 0
      return 2
    end
    ignore_next_left_until = 0
    select_all = false
    send("resync")
  elseif code == 0xffff or (code >= 0xff50 and code <= 0xff57) then
    select_all = false
    send("resync")
  elseif code >= 0x20 and code <= 0x7e then
    send("ascii", string.char(code))
  end
  return 2
end

function M.handle_pre_key(key, env, is_ascii)
  if key:release() then return 2 end
  local ctx = env.engine and env.engine.context
  if not ctx then return 2 end
  local code = key.keycode
  local is_modifier = code >= 0xffe1 and code <= 0xffee
  local is_injected_left = code == 0xff51
      and ignore_next_left_until > 0
      and os.clock() <= ignore_next_left_until
  local prev_empty_pair = last_empty_pair
  if not is_modifier and not is_injected_left then
    last_empty_pair = nil
  end
  if env.lock_half_shape then
    pcall(function()
      if ctx:get_option("full_shape") then
        ctx:set_option("full_shape", false)
      end
    end)
    if key:shift() and not key:ctrl() and not key:alt() and not key:super()
        and code == 0x20 and not ctx:is_composing() then
      pcall(function() env.engine:commit_text(" ") end)
      return 1
    end
  end
  if not is_ascii and env.auto_pair_punct
      and not ctx:is_composing()
      and not ctx:get_option("ascii_punct")
      and not key:ctrl() and not key:alt() and not key:super() then
    local pair = (code == 0x5b and key:shift()) and "「」" or zh_pairs[code]
    if pair then
      local upgraded = (prev_empty_pair == pair) and zh_pair_upgrades[pair] or nil
      if upgraded then
        local pipe = io.open(pipe_name, "wb")
        if pipe then
          ignore_next_left_until = os.clock() + 0.25
          sequence = sequence + 1
          local line = '{"v":1,"op":"pair_upgrade","text":' .. quote(upgraded)
              .. ',"source":' .. quote(source)
              .. ',"sequence":' .. sequence .. '}\n'
          local ok_write = pcall(function()
            pipe:write(line)
            pipe:flush()
          end)
          pipe:close()
          if ok_write then
            local sg = shift_guard_state(env)
            if key:shift() or sg.down[XK_SHIFT_L] or sg.down[XK_SHIFT_R]
                or code == 0x7b or code == 0x28 or code == 0x3c or code == 0x22 then
              sg.suppress_until = os.clock() + SHIFT_PAIR_SUPPRESS_SEC
            end
            return 1
          end
          ignore_next_left_until = 0
        end
      end
      local pipe = io.open(pipe_name, "wb")
      if not pipe then return 2 end
      if select_all then
        select_all = false
        send("clear")
      end
      suppress_next_commit = pair
      ignore_next_left_until = os.clock() + 0.25
      local ok_commit = pcall(function() env.engine:commit_text(pair) end)
      suppress_next_commit = nil
      if ok_commit then
        local sg = shift_guard_state(env)
        if key:shift() or sg.down[XK_SHIFT_L] or sg.down[XK_SHIFT_R]
            or code == 0x7b or code == 0x28 or code == 0x3c or code == 0x22 then
          sg.suppress_until = os.clock() + SHIFT_PAIR_SUPPRESS_SEC
        end
        last_empty_pair = zh_pair_upgrades[pair] and pair or nil
        sequence = sequence + 1
        local line = '{"v":1,"op":"pair","text":' .. quote(pair)
            .. ',"source":' .. quote(source)
            .. ',"sequence":' .. sequence .. '}\n'
        pcall(function()
          pipe:write(line)
          pipe:flush()
        end)
        pipe:close()
        return 1
      end
      ignore_next_left_until = 0
      pipe:close()
      return 2
    end
  end
  return 2
end

function M.handle_key(key, env)
  if key:release() then return 2 end
  local ok, result = pcall(handle_key_inner, key, env)
  if ok and result then return result end
  return 2
end

local function is_ascii_mode(env)
  return env.engine and env.engine.context and env.engine.context:get_option("ascii_mode")
end

function M.func(key, env)
  if key:release() then return 2 end
  local ok, ascii = pcall(is_ascii_mode, env)
  if ok and ascii then return 2 end
  return M.handle_key(key, env)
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
  if env.option_connection then
    pcall(function() env.option_connection:disconnect() end)
    env.option_connection = nil
  end
  if env.composing then
    env.composing = false
    send("composing", "0")
  end
end

return M
