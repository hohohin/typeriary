# Typeriary 系统架构

一次工作记忆有两条读取路径。本机检索直接读 `memory.sqlite3` 中的有效提交。生成复盘时，编译器先按会话整理提交与停留汇总，在本机替换秘密与已登记实体，只有经过隐私网关的请求才能入队交给模型。实时翻译另走草稿通道，使用远程后端会直接发送原文。

## 桌面控制面

`typeriary-gui.exe` 使用 `tao` 管理窗口和事件循环，`wry` 在 Windows WebView2 中加载内嵌 Fluent 深浅色本地记忆控制台，并与系统托盘、任务栏及 `/favicon.ico` 共用品牌图标渲染。`tiny_http` 仅绑定 `127.0.0.1:0`，系统分配临时端口。入口 URL 的 `?token=` 引导页面，后续 API 使用 `X-Typeriary-Token`。页面使用 nonce 限制脚本与样式，只允许同源连接。桌面后端持有采集后台、部署和编译任务的状态，控制台发起任务后轮询结果。见 [控制台界面](mvp/src/gui.html)、[GUI 窗口](mvp/src/gui_window.rs)、[品牌图标](mvp/src/app_icon.rs)、[回环协议](docs/protocols/local-http-api.md)。

桌面端以 Win32 单实例互斥与系统托盘管理生命周期。最小化到托盘后采集后台继续工作；开机自启设置与当前用户注册表同步。本地记忆控制台可管理隐私词表、进程黑名单（`blocked_processes`）、`adapters_path`、保留天数及历史复盘报告，配置保留天数时在启动期清理过期提交。开启记忆库隐私锁后，启动及隐藏到托盘自动上锁，口令采用 `PBKDF2-SHA256` 校验并带指数冷却；锁定期间受保护的检索、复盘、词表与变更接口统一返回 HTTP `423`，并暂停嵌入式 Recall HUD。

## 从输入到提交

- 默认 `rime-hybrid`。Weasel 中 `typeriary_capture.lua` 观察上屏与编辑事件，通过双向 Named Pipe `\\.\pipe\typeriary-rime-v1` 交给采集后台组稿。`typeriary_corrector.lua` 在输入法侧补充拼写候选。窗口、进程或联系人切换时，后台在内存中按焦点作用域暂存近期未发送草稿（最多 16 份、30 分钟过期），切回后优先同步可读控件文本或恢复暂存草稿；普通回车才将非空白草稿作为有效提交交给存储层。粘贴快捷键提示后台在本机确认焦点权限后读取纯文本剪贴板并触发翻译。见 [Rime 帧格式与应答](docs/protocols/rime-pipe-v1.md)。
- 小狼毫激活且未处于组词态或受限焦点时，纯长按右 `Alt`（默认阈值 350 ms，可调范围 0–5000 ms，避开组合键）由 `voice_input.rs` 与 `voice_asr.rs` 执行纯本地离线语音输入：通过非阻塞 `WH_KEYBOARD_LL` 钩子触发 WinMM 16 kHz 单声道内存录音（零临时文件，解码后清零），常驻加载 `<data_dir>/voice/` 下的 `sherpa-onnx` 运行时与 SenseVoiceSmall int8 模型完成离线识别，期间仅展示不抢焦点的同主题 Firefly 真胶囊 **Voice HUD**（实时 PCM 波形，不依赖 Windows `Win+H` 或网络代理）；松开后经 `SendInput(KEYEVENTF_UNICODE)` 上屏并通过 `RimeContextSources::push_voice_commit` 直接接入记忆与实时翻译。
- UIA 观察前台焦点并补采语音、粘贴等批量输入。输入框清空时筛选有效提交，并与近期 Rime 输入去重。可编辑焦点持续至少 1000 ms 时写入独立停留记录（`focus_dwells`），有效提交可附带关联的 `dwell_ms`；系统键鼠空闲满 5 分钟自动截断回溯。`adapters.json` 先匹配窗口标题，必要时在当前 HWND 标题栏内查询；UIA 预算 50 ms，按 HWND 缓存 500 ms。密码框、进程黑名单、高权限窗口与自排除进程在采集入口由隐私门控拦截并终止停留计时。见 [适配器协议](docs/protocols/adapters-schema.md)。
- 微信 4.x 在 `rime-hybrid` 采集链路中使用 `typeriary-poc-wechat-ocr` 仅裁剪会话标题，通过 `Windows.Media.Ocr` 识别联系人，并在读取前校验进程完整性级别；可通过 `disable_wechat`、`--disable-wechat` 或 `blocked_processes` 停用。见 [采集后台](mvp/src/daemon.rs)、[微信 OCR](poc/wechat-header-ocr/src/ocr.rs)。

## 持久化与编译

| 组件 | 写入与读取边界 |
| --- | --- |
| `memory.sqlite3` | WAL 数据库保存明文提交、语境、去重关系、独立停留记录（`focus_dwells`）与本机报告（`compilations`）；启用 `PRAGMA secure_delete = ON`、FTS5 trigram 索引 `commits_fts`（短词自动回退）及 `CompileRange` 时间筛选。 |
| `vault.sqlite3` | AES-256-GCM 加密规范名与别名，主密钥与数据库分离。登记的实体在编译时替换为假名，规范名只在本机还原。 |
| 隐私网关 | 正则与高熵检测命中凭据时替换为 `[SECRET]`，本地 `PrivacyDiff` 记录字节区间、掩码与规则。秘密及未登记联系人停留汇总掩码在还原报告时继续保留 `[SECRET]`。 |
| `queue.sqlite3` | 持久化脱敏请求、租约、重试退避与受保护结果。模型后端接收准备好的请求。编译完成后，本机读取结果、还原实体并保存报告。 |

CLI 默认使用 Offline Mock，可独立验证全链路；本地 Ollama 与 OpenAI-compatible API 可执行实际推理。`SystemMemoryHint` 提供物理内存与 Ollama 档位建议，部署雾凇拼音时支持无 `git.exe` 回退 HTTPS ZIP 归档或 `TYPERIARY_RIME_ICE_URL` 离线源。字段与索引见 [存储协议](docs/protocols/storage-schema.md)，出站边界见 [安全说明](SECURITY.md)。

## 两个浮窗

**Translate HUD** 随 `Weasel` 候选窗、光标选区或 UIA 控件矩形定位，避让窗口类名为 `Weasel` 的候选框，并以 `WS_EX_NOACTIVATE` 保证绝不抢夺宿主焦点，支持 `PerMonitorV2` 高 DPI 与系统深浅色/高对比同步。Ollama 使用 NDJSON，兼容 API 使用 SSE，译文随片段刷新；开启思考精翻时先输出完整快翻并允许直接发送，编辑停顿达到 `think_delay_ms` 后自动启动二阶段思考精翻。支持拖动/钉住位置与独立暂停菜单（当前对话静音 / 暂停至重开 / 永久停用）。见 [翻译逻辑](mvp/src/translate.rs)、[翻译浮窗](mvp/src/translate_hud.rs)。

**Recall HUD** 通过 `typeriary-poc-hud-win` 绑定默认全局热键 `Alt+Shift+Space`。打开 `/recall`、选择记忆后，暂存剪贴板，恢复目标焦点并粘贴，随后恢复剪贴板。桌面端将其嵌入托盘进程，检索时实时重载最新记忆；开启记忆库隐私锁且处于锁定态时暂停响应。独立运行可执行 `typeriary hud`。见 [检索 HUD](poc/hud-win/)、[回填实现](poc/hud-win/src/inject.rs)。

## Agent 接口

CLI 提供 `typeriary doctor --json` 环境诊断，以及统计、检索、编译、Rime、假名库、配置与记忆治理命令。`typeriary mcp` 以 stdio 提供 MCP 服务，客户端从 `tools/list` 读取该版本工具定义。Agent 可指定与桌面相同的数据目录，共用本机存储与编译网关。项目总控见 [PROJECT.md](PROJECT.md)、领域术语见 [GLOSSARY.md](GLOSSARY.md)、部署步骤见 [Typeriary Skill](skills/typeriary/SKILL.md)。
