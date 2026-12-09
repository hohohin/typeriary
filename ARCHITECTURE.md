# Typeriary v0.9 架构

一次工作记忆有两条读取路径。本机检索直接读 `memory.sqlite3` 中的有效提交。生成复盘时，编译器先按会话整理提交，在本机替换秘密与已登记实体，只有经过隐私网关的请求才能入队交给模型。实时翻译另走草稿通道，使用远程后端会直接发送原文。

本页标出的 B、C1、C2 为 v0.9 RC 的并行轨道接口。单独从 Track A 源码构建时，可运行既有采集、检索和离线编译；集成能力以所用二进制的 `typeriary --help` 为准。

## 桌面控制面

`typeriary-gui.exe` 使用 `tao` 管理窗口和事件循环，`wry` 在 Windows WebView2 中加载内嵌面板。`tiny_http` 仅绑定 `127.0.0.1:0`，系统分配临时端口。入口 URL 的 `?token=` 引导页面，后续 API 使用 `X-Typeriary-Token`。页面使用 nonce 限制脚本与样式，只允许同源连接。后端持有采集后台、部署和编译任务的状态，面板发起任务后轮询结果。见 [GUI 窗口](mvp/src/gui_window.rs)、[回环协议](docs/protocols/local-http-api.md)。

C2 用 Win32 单实例互斥与系统托盘管理桌面生命周期。最小化到托盘后后台继续工作；开机自启设置与当前用户注册表同步。面板可管理假名、应用排除、`adapters_path`、保留天数及历史报告。配置保留天数时在启动期清理过期提交。

## 从输入到提交

- 默认 `rime-hybrid`。Weasel 中 `typeriary_capture.lua` 观察上屏与编辑事件，通过双向 Named Pipe `\\.\pipe\typeriary-rime-v1` 交给后台组稿。`typeriary_corrector.lua` 在输入法侧补充拼写候选。窗口、进程或联系人切换使原草稿失效，普通回车才将非空白草稿作为提交交给存储层。见 [Rime 帧格式与应答](docs/protocols/rime-pipe-v1.md)。
- UIA 观察前台焦点并补采语音、粘贴等批量输入。输入框清空时筛选有效提交，并与近期 Rime 输入去重。`adapters.json` 先匹配窗口标题，必要时在当前 HWND 标题栏内查询；UIA 预算 50 ms，按 HWND 缓存 500 ms。密码框、黑名单与高权限窗口在读取输入前门控。见 [适配器协议](docs/protocols/adapters-schema.md)。
- 微信 4.x 在混合模式使用 `typeriary-poc-wechat-ocr` 的 `header_only` 路径，裁剪会话标题，通过 `Windows.Media.Ocr` 识别联系人。兼容模式可用 `typeriary daemon --capture-mode legacy`，运行旧版 UIA 与微信视觉 OCR 路径。见 [采集后台](mvp/src/daemon.rs)、[微信 OCR](poc/wechat-header-ocr/src/ocr.rs)。

## 持久化与编译

| 组件 | 写入与读取边界 |
| --- | --- |
| `memory.sqlite3` | WAL 数据库保存明文提交、语境、去重关系与本机报告。C1 增加 `secure_delete = ON`、FTS5 trigram 索引 `commits_fts`、短词回退及 `CompileRange` 时间筛选。 |
| `vault.sqlite3` | AES-256-GCM 加密规范名与别名，主密钥与数据库分离。登记的实体在编译时替换为假名，规范名只在本机还原。 |
| 隐私网关 | 正则与高熵检测命中凭据时替换为 `[SECRET]`，本地 `PrivacyDiff` 记录字节区间、掩码与规则。秘密在还原报告时继续保留掩码。 |
| `queue.sqlite3` | 持久化脱敏请求、租约、重试退避与受保护结果。模型后端接收准备好的请求。编译完成后，本机读取结果、还原实体并保存报告。 |

CLI 默认使用 Offline Mock，可独立验证全链路；本地 Ollama 与 OpenAI-compatible API 可执行实际推理。B 的 `SystemMemoryHint` 提供物理内存与 Ollama 档位建议，部署 Rime 时可从 HTTPS ZIP 或离线源获取雾凇拼音。字段与索引见 [存储协议](docs/protocols/storage-schema.md)，出站边界见 [安全说明](SECURITY.md)。

## 两个浮窗

**Translate HUD** 随 UIA 控件矩形定位，长编辑器可使用 TextPattern 选区定位光标行，避让窗口类名为 `Weasel` 的候选框。Ollama 使用 NDJSON，兼容 API 使用 SSE，译文随片段刷新。默认不启用实时翻译；启用后可选回车发送译文，由管道在已确认的焦点上应答拦截请求。见 [翻译逻辑](mvp/src/translate.rs)、[翻译浮窗](mvp/src/translate_hud.rs)。

**Recall HUD** 通过 `typeriary-poc-hud-win` 绑定默认全局热键 `Alt+Shift+Space`。打开 `/recall`、选择记忆后，暂存剪贴板，恢复目标焦点并粘贴，随后恢复剪贴板。基线可独立运行 `typeriary hud`；C2 将其嵌入桌面，检索时重载记忆，让新提交可见。见 [检索 HUD](poc/hud-win/)、[回填实现](poc/hud-win/src/inject.rs)。

## Agent 接口

C1 提供 `typeriary doctor --json` 环境诊断，以及统计、检索、编译、Rime、假名库、配置与记忆治理命令。`typeriary mcp` 以 stdio 提供 MCP 服务，客户端从 `tools/list` 读取该版本工具定义。Agent 可指定与桌面相同的数据目录，共用本机存储与编译网关。命令及访问边界见 [AGENTS.md](AGENTS.md)，部署步骤见 [Typeriary Skill](skills/typeriary/SKILL.md)。
