local ok_mod, capture = pcall(require, "typeriary_capture")
local M = {}

local function is_ascii_mode(env)
  return env.engine and env.engine.context and env.engine.context:get_option("ascii_mode")
end

function M.init(env)
  if ok_mod and capture and capture.init_pre then
    pcall(capture.init_pre, env)
  end
end

function M.func(key, env)
  if not ok_mod or not capture or not capture.handle_key then
    return 2
  end
  if capture.handle_shift_guard then
    local ok_shift, shift_res = pcall(capture.handle_shift_guard, key, env)
    if ok_shift and shift_res ~= nil then
      return shift_res
    end
  end
  if key:release() then
    return 2
  end
  local ok, ascii = pcall(is_ascii_mode, env)
  local in_ascii = ok and ascii
  if capture.handle_pre_key then
    local ok_pre, res = pcall(capture.handle_pre_key, key, env, in_ascii)
    if ok_pre and res == 1 then
      return 1
    end
  end
  if not ok or not ascii then
    return 2
  end
  return capture.handle_key(key, env)
end

return M
