# Windows 原生输入采集 PoC

在 Windows 10/11 的交互式桌面中运行。crate 使用 Rust 1.90 和 Windows MSVC 目标。

```powershell
cd poc/capture-win
cargo check --all-targets
cargo test
cargo run -- --live --delay-ms 3000
cargo run -- --live --out .\logs\capture.ndjson --quiet --delay-ms 3000
cargo run -- --inspect-focus --delay-ms 3000
cargo run -- --inspect-focus --watch
```

`--live` 以 JSON Lines 输出 `context` 和 `commit`。上下文变化时输出 `ContextSnapshot`，提交时输出 `CapturedCommit`。运行后切到目标输入框，等采样建立基线再输入。可以在记事本或测试网页输入框中逐字输入、退格、插入整句、清空或切换焦点。测试 Win+H 时，可对着同一个输入框口述，观察整句进入缓冲区后产生的 `VoiceOrBulkInsert`。

`--inspect-focus` 默认输出一份焦点报告，`--watch` 持续输出变化。报告包括控件类型、名称、AutomationId、`class_name`、IsPassword 和到前台窗口根节点的祖先链。`writable_pattern` 在焦点节点上显示选中的 `"value"` 或 `"text"`，没有可写模式时为 `null`。可读的名称限于确认可编辑的 Edit 输入框标签和窗口标题。受保护的焦点显示占位符和适用的 IsPassword 状态。

两种模式默认向 stdout 输出。传入 `--out <FILE>` 后，还会创建缺失的父目录，并将 UTF-8 NDJSON 逐行追加到文件，每行写入后立即刷新。录制期间，监控工具可通过允许共享写入的只读句柄读取日志。`--quiet` 需要与 `--out` 一起使用，此时只写入文件。每条记录的顶层 `timestamp_ms` 是程序收到对应采样时的 Unix 毫秒时间戳。

## 提交规则

- 传感器约每 100ms 检查焦点控件的缓冲区。首次观测的已有内容作为基线，后续提交只包含从快照变化中识别的新字符。删改按 Unicode 标量计数。`backspace_like_chars` 表示纯尾部删除。
- 一次观测到的多字符插入归为 `VoiceOrBulkInsert`，包括语音上屏、中文输入法整词上屏、快照间成批输入和粘贴。`Paste` 保留给能提供明确证据的传感器。
- 同一控件和语境中，含至少两个有效字符的缓冲区突然只剩空白或 U+200B、U+FEFF 时，归为 `SendClear`。全选删除和发送可能产生相同快照，单个有效字符清空按删除处理。提交文本会滤掉 U+200B 和 U+FEFF，保留空格。控件标识或已知语境改变时使用 `FocusSwitch`，同一输入框停顿 2 秒时使用 `IdleTimeout`。每份未变的草稿只提交一次，观察到清空后可再次提交同样的内容。
- 会话按进程名和联系人、文件、标签页或窗口标题归组。静默 5 分钟后下次输入获得新的会话 ID。

## 应用规则和隐私边界

`adapters.example.json` 同时是内置规则和外部配置模板。通过 `--adapters 路径` 加载一份自定义 JSON。规则按进程基名匹配，优先使用窗口标题正则的命名组 `name`。备用路径从前台 HWND 起只走直接子节点，首节点必须是 UIA `TitleBar`，后续节点需要确切的 AutomationId，终点必须是 `Text` 或 `Header`。内置标题栏路径是可调整的示例，具体 AutomationId 取决于应用版本。浏览器规则使用标签页标题，IDE 规则使用标题中解析出的当前文件。

标题栏路径查询在独立的 UIA MTA 工作线程运行。调用方在 50ms 到期时结束等待，过期结果被丢弃。结果按 HWND 缓存 500ms，并核对 PID 和窗口标题。节点失效、超时或结果不唯一时使用 `[App-Session]`。

文本读取限于当前前台窗口里通过隐私检查且处于启用状态的 `Edit`、`ComboBox` 和 `Document` 焦点。`Edit` 和 `ComboBox` 优先检查 ValuePattern，明确只读时跳过。缺少 ValuePattern 时，允许未明确标记只读的 TextPattern。`Document` 必须有明确可写的 ValuePattern 或 TextPattern，并排除 AutomationId 为 `RootWebArea` 的节点。消息集合中的焦点始终跳过。自绘输入框是否能采集取决于应用提供的 UIA 控件和模式。

进程黑名单可以通过 JSON 的 `blocked_processes` 扩展。密码框和黑名单进程只提供 `[BLOCKED:PASSWORD]` 占位信息。目标进程完整性级别更高或 UIA 报访问拒绝时，窗口降级为 `[Elevated-App]`。
