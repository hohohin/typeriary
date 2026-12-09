# Rime Named Pipe v1

Windows 采集后台监听本机 `\\.\pipe\typeriary-rime-v1`。Weasel 的 `typeriary_capture.lua` 产生输入事件；`typeriary_corrector.lua` 负责候选纠错。管道使用字节流、全双工 `PIPE_ACCESS_DUPLEX`、overlapped I/O 和 `PIPE_REJECT_REMOTE_CLIENTS`，由 4 个 worker 实例接收连接。

## 帧与操作

每帧是一个 UTF-8 JSON 对象，以 LF 结束。发送端应把换行计入 64 KiB 限额（`MAX_EVENT_BYTES`）。接收端每连接最多读取 64 KiB，读取预算 500 ms。无效 UTF-8、非法 JSON、未结束的行、未知版本或非法操作不会提交。Lua 通常每条事件开一个连接；管道忙或缺失时可能丢事件。

```json
{"v":1,"op":"commit","text":"发布清单","source":"ime-a","sequence":1}
{"v":1,"op":"ascii","text":"!","source":"ime-a","sequence":2}
{"v":1,"op":"enter","reply":true,"source":"ime-a","sequence":3}
```

`v` 必须为整数 `1`。`op` 使用下列小写值。`text` 是字符串，缺省为空串。

| `op` | `text` 校验 | 草稿操作 |
| --- | --- | --- |
| `commit` | 非空。控制字符仅允许 CR、LF、TAB。 | 追加上屏文本。 |
| `ascii` | 单个可打印 ASCII 字节，范围 `0x20..0x7e`。 | 追加该字符。 |
| `backspace` | 空串或省略 | 弹出末尾一个 Unicode 标量。 |
| `enter` | 空串或省略 | 普通回车将非空白草稿生成为 `EnterCommit`。 |
| `clear` | 空串或省略 | 丢弃当前草稿。 |
| `cancel` | 空串或省略 | 丢弃当前草稿。 |

`MAX_DRAFT_BYTES` 为 32 KiB。达到上限时只追加能容纳的完整 UTF-8 字符。草稿与 HWND、PID、联系人绑定，切换作用域会作废上一份草稿。

## 回车应答及顺序

`reply` 缺省为 `false`。仅 `enter` 配 `reply: true` 需要客户端双向打开管道、写行并刷新，再读回一个决定。worker 等待翻译桥决定最多 80 ms。答复为 ASCII `"1\n"`（拦截回车，由翻译发送逻辑接手）或 `"0\n"`（放行）；超时或没有肯定决定时按放行处理。Lua 只在成功读到 `1` 时消费按键。80 ms 是决定预算，管道写响应另有超时。

跨连接保序可附带同一发送端的 `source`（1–64 UTF-8 字节）及递增 `sequence`（`u64`）。无有效排序信息仍可发送旧格式事件。若首事件带排序信息，接收端在 12 ms 窗口内聚合至多 16 条，仅对连续、同前台窗口且同源的组按序号排序。协议不提供全局排序、持久投递或重传。

## 前台门控

窗口身份由服务端在本机获取。处理前核对前台窗口、进程完整性与 UIA `IsPassword`，并应用敏感进程和自排除规则；无法安全确认前台上下文时丢弃草稿。等待回车答复的路径复用已批准的焦点信息，避免 IME 与 UI 线程互等。v0.9 C2 将用户配置的 `blocked_processes` 也传入管道门控。受保护内容不会进入翻译、入库或编译。

实现见 [事件与 Lua](../../mvp/src/rime.rs)、[管道与前台检查](../../mvp/src/rime_pipe.rs)。
