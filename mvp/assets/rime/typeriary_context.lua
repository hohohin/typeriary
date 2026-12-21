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
  env.last_fetch = 0
  env.has_fetched = false
  pcall(function()
    env.commit_connection = env.engine.context.commit_notifier:connect(function()
      env.last_input = ""
      env.has_fetched = false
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
    local last_fetch = env.last_fetch or 0
    local is_new = (#cur <= 1 and cur ~= last_input)
        or #last_input == 0
        or cur:sub(1, #last_input) ~= last_input
    local expired = (not env.has_fetched) or now < last_fetch or (now - last_fetch) > 0.4
    if is_new or expired then
      env.cache = fetch_context()
      env.last_fetch = now
      env.has_fetched = true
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
