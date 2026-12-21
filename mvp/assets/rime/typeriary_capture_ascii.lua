local ok_mod, capture = pcall(require, "typeriary_capture")
local M = {}

local function is_ascii_mode(env)
  return env.engine and env.engine.context and env.engine.context:get_option("ascii_mode")
end

function M.func(key, env)
  if not ok_mod or not capture or not capture.handle_key or key:release() then
    return 2
  end
  local ok, ascii = pcall(is_ascii_mode, env)
  if not ok or not ascii then
    return 2
  end
  return capture.handle_key(key, env)
end

return M
