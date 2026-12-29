# Rime Named Pipe v1

Windows 采集后台监听本机 `\\.\pipe\typeriary-rime-v1`。Weasel 的 `typeriary_capture.lua` 产生输入事件；`typeriary_corrector.lua` 负责候选纠错；`typeriary_context.lua` 负责按当前输入语境对候选词做纯本地重排。管道使用字节流、全双工 `PIPE_ACCESS_DUPLEX`、overlapped I/O 和 `PIPE_REJECT_REMOTE_CLIENTS`，由 8 个 worker 实例接收连接。

## 帧与操作

每帧是一个 UTF-8 JSON 对象，以 LF 结束。发送端应把换行计入 64 KiB 限额（`MAX_EVENT_BYTES`）。接收端每连接最多读取 64 KiB，读取预算 500 ms。无效 UTF-8、非法 JSON、未结束的行、未知版本或非法操作不会提交。Lua 通常每条事件开一个连接；管道忙或缺失时可能丢事件。

```json
{"v":1,"op":"commit","text":"发布清单","source":"ime-a","sequence":1}
{"v":1,"op":"ascii","text":"!","source":"ime-a","sequence":2}
{"v":1,"op":"enter","reply":true,"source":"ime-a","sequence":3}
{"v":1,"op":"context","reply":true,"source":"ctx-a","sequence":4}
```

`v` 必须为整数 `1`。`op` 使用下列小写值。`text` 是字符串，缺省为空串。

| `op` | `text` 校验 | 草稿操作 |
| --- | --- | --- |
| `commit` | 非空。控制字符仅允许 CR、LF、TAB。 | 追加上屏文本。 |
| `ascii` | 单个可打印 ASCII 字节，范围 `0x20..0x7e`。 | 追加该字符。 |
| `pair` | 恰好 2 个非控制 Unicode 字符（如 `"【】"`、`"「」"`、`"《》"`）。 | 在光标处插入成对闭合标点并将草稿内部光标置于两符号中心，服务端校验前台未变后释放 Shift 并注入 `VK_LEFT` 使宿主编辑器光标居中。 |
| `pair_upgrade` | 仅允许 `"『』"` 或 `"〈〉"`。 | 在空的 `"「|」"` 或 `"《|》"` 中心紧接着再次按下同键（`{` 或 `<`）时触发：若草稿光标两侧确为对应外层空对且期间无鼠标点击重定位，则原地替换为内层嵌套标点并由服务端原子注入 `[ShiftUp, VK_BACK, VK_DELETE, KEYEVENTF_UNICODE(pair), VK_LEFT]`；否则安全退化为插入外层成对标点，绝不误删用户已有文本。 |
| `paste` | 空串或省略 | Ctrl+V 或 Shift+Insert 提示服务端在本机检查前台焦点后读取 Unicode 纯文本剪贴板。粘贴内容不经过管道。 |
| `backspace` | 空串或省略 | 弹出末尾一个 Unicode 标量。 |
| `composing` | 仅允许 `"0"` 或 `"1"` | `update_notifier` 边沿报告小狼毫 `is_composing()` 组词态：`"1"` 进入候选组词期间通过 `UiaPauseGate` **物理暂停**该前台窗口的跨进程 UIA 轮询（避免 TSF × UIA 重入，上限 15 s 安全 TTL，切换窗口立即放行）、抑制 `Edit::Uia` 行内预编辑串并挂起翻译防抖/思考精翻，`"0"` 退出后立即恢复 UIA 并保留 220 ms UIA 沉降窗口。后台同时以可见 `Weasel` 候选窗作兜底检测。 |
| `enter` | 空串或省略 | 普通回车将非空白草稿生成为 `EnterCommit`，并立即清空当前窗口下所有活动及暂存草稿（绝不转入挂起态）。 |
| `clear` | 空串或省略 | 丢弃当前草稿、清空同窗口所有暂存草稿与语境重排前文（`Ctrl+A` 后编辑、微信/IM `Alt+S` 或 `Ctrl+Enter` 发送快捷键均触发 `clear`）。 |
| `cancel` | 空串或省略 | 丢弃当前草稿、清空同窗口所有暂存草稿与语境重排前文。 |
| `resync` | 空串或省略 | 光标移动（`Home`/`End`/方向键）、`Delete`、`Ctrl+Z`/`Ctrl+Y` 或非全选 `Ctrl+X` 在非组词态触发：若当前控件 UIA 可读则以输入框真实文本对齐草稿并刷新翻译，否则（如微信盲打输入框）立即清空盲打草稿、销毁同窗口残留暂存并隐藏翻译条，防止错位拼接污染。 |
| `context` | 空串或省略 | 只读查询当前输入语境的本地候选提权词表；不影响草稿。配合 `reply: true` 使用。 |

`MAX_DRAFT_BYTES` 为 32 KiB。达到上限时只追加能容纳的完整 UTF-8 字符。切换窗口、焦点或联系人时，翻译条立即隐藏。服务端按前台 HWND、PID、焦点 HWND 和联系人在内存中暂存最多 16 份未发送草稿，30 分钟后过期。切回只建立焦点基线。继续编辑时优先采用可读输入框的实时文本；当 UIA 不可读（盲打控件）时**禁止复活已挂起的旧草稿**（直接清理同窗口旧暂存），避免跨消息或跨联系人串台。已观测到空输入框、提交（含 `enter`/`clear`/`cancel` 终态全窗口清空）、宿主窗口鼠标点击重定位（盲打模式，排除 Typeriary 自身进程）或隐私拒检时销毁相应草稿。

Ctrl+A 后粘贴依次产生 `clear` 和 `paste`。服务端将剪贴板中的 CRLF 统一为 LF，只接受 CR、LF、TAB 和非控制字符。宿主已经反映本次上屏或粘贴时保留一份文本，且 Rime 沉降窗过后会持续以可读 UIA 文本作为真值纠偏草稿。右键粘贴、Win+V 和批量插入通过同一可编辑控件的 UIA 文本变化同步，消息范围限 4096 个 UTF-8 字节和 20 个 LF。首次聚焦的文本只用于后续编辑，不触发翻译。服务端忽略自身发送译文时产生的粘贴提示和 UIA 变化。

## 双向应答及顺序

`reply` 缺省为 `false`。支持双向应答的操作如下：

- **`enter` 配 `reply: true`**：客户端双向打开管道、写行并刷新，再读回一个决定。worker 等待翻译桥决定最多 80 ms。答复为 ASCII `"1\n"`（拦截回车，由翻译发送逻辑接手）或 `"0\n"`（放行）；超时或没有肯定决定时按放行处理。Lua 只在成功读到 `1` 时消费按键。80 ms 是决定预算，管道写响应另有超时。
- **`context` 配 `reply: true`**：客户端双向打开管道、写行并刷新，随后读回一行 UTF-8 响应（以单个 `\n` 结束，总长不超过 2048 字节）。worker 直接从内存中的 `ContextReranker` 生成答复，不经过 12 ms 排序聚合窗口，也不阻塞在 UIA COM 或 SQLite 查询上：
  - 响应格式为 `term\tweight\tterm2\tweight2...\n`，最多返回 32 个词条；`weight` 为正整数，`term` 禁止包含 `\t`、`\r`、`\n`、空白或任何控制字符。
  - 处于隐私锁锁定、受限焦点（密码框、黑名单进程、高完整性或自排除进程）、前台窗口与已批准前文窗口不一致，或当前无有效前文语境时，必须立即返回空行 `"\n"`。

跨连接保序可附带同一发送端的 `source`（1–64 UTF-8 字节）及递增 `sequence`（`u64`）。无有效排序信息仍可发送旧格式事件。若首事件带排序信息，接收端在 12 ms 窗口内聚合至多 16 条，仅对连续、同前台窗口且同源的组按序号排序。协议不提供全局排序、持久投递或重传。

## 前台门控与划词回退

窗口身份由服务端在本机获取。处理前核对前台窗口、进程完整性和焦点至窗口根节点的 UIA `IsPassword`，并应用敏感进程、自排除和用户配置的 `blocked_processes`。高完整性目标直接拒绝。UIA 采样器只在非提权的 Typeriary 进程中启动。对 `UIA_EXCLUDED_PROCESSES`（如 `DingTalk.exe` / `DingTalkLauncher.exe`），`ForegroundInspector`、`win_sensor` 与 Recall HUD 锚点探测均不发起任何 `IUIAutomation` 调用，改为纯 Win32 进程/完整性/前台核验 + 登录/锁屏标题与原生编辑框 `ES_PASSWORD` 样式门控，翻译与发送走盲打模式与 `WeaselFallback` 锚点。等待回车答复时可用已批准的焦点决定是否拦截按键，答复后重新检查当前焦点，再发送或入库。无法确认隐私状态时销毁相应草稿。

针对不暴露 UIA `TextPattern::GetSelection()` 或处于 `UIA_EXCLUDED_PROCESSES`（如钉钉）的应用，服务端通过轻量 `WH_MOUSE_LL`（仅观察 `WM_LBUTTONDOWN` / `WM_LBUTTONUP`，Per-Monitor V2 DPI）识别划词拖选、双/三击与 `Shift+点击`（过滤窗口拖动/缩放、修饰键点击与点击 Typeriary 自身浮窗）。仅在实时翻译启用、未暂停/未静音、非组词态、通过前台隐私与密码门控、不在剪贴板探测排除列表（终端/SSH/IDE/文件管理器/远控/表格/CAD 等）且原生 UIA 未返回选区时，使用 `ClipboardProbeSnapshot` 执行非破坏性 `Ctrl+C` 探测（剪贴板未变化时不触碰用户剪贴板；有变化时读取至多 4096 字节 `CF_UNICODETEXT` 并在同一 `OpenClipboard` 内携带隐私标记原子还原），以只读划词（`ReadOnlySelection`）展示翻译条。

## Shift 组合键防误切守卫

位于 `engine/processors/@before 0` 的 `typeriary_capture_ascii.lua` 在检查 `key:release()` 之前先调用 `typeriary_capture.lua` 中的 `handle_shift_guard`：暂存 `Shift_L`/`Shift_R` 按下事件并返回 `kRejected (0)`（不进入 `ascii_composer`，同时保留宿主/系统原始按键状态），屏蔽 Windows 按住 `Shift` 产生的自动重复键、组合键（如 `Shift+4` 输出 `￥`、`Shift+标点` 自动成对、`Shift+Space`、`Ctrl+Shift`、双 Shift）及超过 0.5 s 的长按释放；仅当确认是一次无组合键、无重复、短于 0.5 s 的独立 `Shift` 轻点释放时，才重放一次 `Shift` 按下事件并放行释放事件给 `ascii_composer`，保持用户原有的中英文切换行为不变。

实现见 [事件与 Lua](../../mvp/src/rime.rs)、[语境重排](../../mvp/src/rime_context.rs)、[管道与前台检查](../../mvp/src/rime_pipe.rs)、[划词回退](../../mvp/src/selection_fallback.rs)。
