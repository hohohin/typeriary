local M = {}
local pipe_name = "\\\\.\\pipe\\typeriary-rime-v1"
local source = tostring(os.time()) .. tostring(M)
local sequence = 0
local select_all = false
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
  select_all = false
  env.composing = false
  pcall(function()
    env.commit_connection = env.engine.context.commit_notifier:connect(function(ctx)
      pcall(function()
        local text = ctx:get_commit_text()
        if text and #text > 0 then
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
        if active ~= env.composing then
          env.composing = active
          send("composing", active and "1" or "0")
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
  elseif code == 0xffff or (code >= 0xff50 and code <= 0xff57) then
    select_all = false
    send("resync")
  elseif code >= 0x20 and code <= 0x7e then
    send("ascii", string.char(code))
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
  if env.composing then
    env.composing = false
    send("composing", "0")
  end
end

return M
