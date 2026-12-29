local M = {}
local pipe_name = "\\\\.\\pipe\\typeriary-rime-v1"
local source = tostring(os.time()) .. tostring(M)
local sequence = 0
local select_all = false
local suppress_next_commit = nil
local ignore_next_left_until = 0
local last_empty_pair = nil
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

function M.init_pre(env)
  env.lock_half_shape = read_bool_opt(env, "typeriary/lock_half_shape", false)
  env.auto_pair_punct = read_bool_opt(env, "typeriary/auto_pair_punct", false)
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
