# 应用语境适配器

内置配置来自 [adapters.example.json](../../poc/capture-win/adapters.example.json)，运行时解析与限制见 [adapter.rs](../../poc/capture-win/src/adapter.rs)。`config.json` 中的 `adapters_path` 可指定自定义 `adapters.json`（独立 `typeriary daemon` 也会合并 `config.json` 中的 `adapters_path`、`blocked_processes`、`disable_wechat` 与 `retention_days`）。从完整示例复制后修改，保留仍需使用的规则。`blocked_processes` 可独立扩充进程黑名单。

## JSON Schema

下面的 schema 使用 JSON Schema 2020-12。Rust 解析器还编译正则并检查捕获组，并在所有规则间校验进程名去路径、去首尾空白和 ASCII 大小写归一后的唯一性。以 `(?P<name>...)` 声明命名捕获组。若配置了 `title_regex`，只有捕获到非空白名称才会填入目标字段。

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "additionalProperties": false,
  "required": ["rules"],
  "properties": {
    "blocked_processes": {"type": "array", "items": {"type": "string"}, "default": []},
    "rules": {"type": "array", "items": {"$ref": "#/$defs/rule"}}
  },
  "$defs": {
    "rule": {
      "type": "object",
      "additionalProperties": false,
      "required": ["process_names", "target"],
      "properties": {
        "process_names": {"type": "array", "items": {"type": "string", "minLength": 1}},
        "target": {"enum": ["peer_name", "file_name", "tab_title"]},
        "title_regex": {"type": ["string", "null"], "pattern": "\\(\\?P?<name>"},
        "title_bar_paths": {"type": "array", "items": {"$ref": "#/$defs/path"}, "default": []}
      }
    },
    "root": {
      "type": "object", "additionalProperties": false, "required": ["role"],
      "properties": {"role": {"const": "title_bar"}, "automation_id": {"type": ["string", "null"]}}
    },
    "middle": {
      "type": "object", "additionalProperties": false, "required": ["role", "automation_id"],
      "properties": {"role": {"enum": ["group", "pane", "tool_bar"]}, "automation_id": {"type": "string", "pattern": "\\S"}}
    },
    "end": {
      "type": "object", "additionalProperties": false, "required": ["role", "automation_id"],
      "properties": {"role": {"enum": ["text", "header"]}, "automation_id": {"type": "string", "pattern": "\\S"}}
    },
    "path": {
      "type": "array",
      "oneOf": [
        {"minItems":2, "prefixItems":[{"$ref":"#/$defs/root"},{"$ref":"#/$defs/end"}], "items":false},
        {"minItems":3, "prefixItems":[{"$ref":"#/$defs/root"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/end"}], "items":false},
        {"minItems":4, "prefixItems":[{"$ref":"#/$defs/root"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/end"}], "items":false},
        {"minItems":5, "prefixItems":[{"$ref":"#/$defs/root"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/end"}], "items":false},
        {"minItems":6, "prefixItems":[{"$ref":"#/$defs/root"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/middle"},{"$ref":"#/$defs/end"}], "items":false}
      ]
    }
  }
}
```

## 解析顺序与超时

1. 按可执行文件 basename 匹配 `process_names`，先在窗口标题尝试 `title_regex`。例如内置规则从 `Example Domain - Google Chrome` 提取 `Example Domain` 写入 `tab_title`。
2. 正则未命中时，`title_bar_paths` 只在当前 HWND 的标题栏内按路径寻找终端标签。每条路径含 2–6 个节点；首节点为 `title_bar`，后续每个节点都需精确的、非空白的 `automation_id`。`TitleRole` 的六个值和可出现的位置见 schema。
3. UIA 查询预算 50 ms，过期响应丢弃。命中结果按 HWND 缓存 500 ms，同时核对 PID 和窗口标题；未命中与超时/忙碌结果分别负缓存 15 s（`CONTEXT_MISS_TTL` / `CONTEXT_TIMEOUT_TTL`），在 PID 与窗口标题未变化时不因 `refresh_peer` 重复触发 `FindAll`。清空输入时需要复核的联系人查询仅对缓存命中项绕过缓存。已匹配规则却无法解析时使用 `[App-Session]` 会话标签，目标字段留空。没有进程规则时直接使用非空窗口标题（对 `notepad.exe` 额外剥离未保存文件前缀 `*`），否则回退为 `[App-Session]`。
4. 钉钉（`DingTalk.exe` / `DingTalkLauncher.exe`）会话标题兜底：若窗口标题正则与 `title_bar_paths` 均未命中联系人，`win_sensor` 会通过独立隔离的 UIA 工作线程（`capture-win-dingtalk-uia`，单槽 `sync_channel`、35 ms 预算）使用 `IUIAutomationCacheRequest` + `RawViewWalker` 祖先缓存（最多 32 层）与 `ControlViewWalker` 子树缓存（最大深度 4、最多 24 节点）提取对话/群聊标题；命中结果按 `(window_id, process_id, control_id)` 缓存 2 s，未命中缓存 3 s；超时或忙碌时保留已有联系人缓存不清空，并按 `5 s → 15 s → 60 s` 指数退避。
