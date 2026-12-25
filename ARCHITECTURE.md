# Typeriary 系统架构

一次工作记忆有两条读取路径。本机检索直接读 `memory.sqlite3` 中的有效提交。生成复盘时，编译器先按会话整理提交与停留汇总，在本机替换秘密与已登记实体，只有经过隐私网关的请求才能入队交给模型。实时翻译另走草稿通道，**仅允许发送给已验证的本机推理目标**（内置 `llama-server` 或经确认且请求监控策略允许的本机 Strata 等 `/v1` 服务）；已移除独立翻译 API，公网 HTTPS 模型仅用于复盘。

## 桌面控制面

`typeriary-gui.exe` 使用 `tao` 管理窗口和事件循环，`wry` 在 Windows WebView2 中加载内嵌 Fluent 深浅色本地记忆控制台，并与系统托盘、任务栏及 `/favicon.ico` 共用品牌图标渲染。`tiny_http` 仅绑定 `127.0.0.1:0`，系统分配临时端口。入口 URL 的 `?token=` 引导页面，后续 API 使用 `X-Typeriary-Token`。页面使用单请求独立 nonce 限制脚本与样式，只允许同源连接，无内联样式或事件属性。桌面后端持有采集后台、部署、模型准备与编译任务的状态，控制台发起任务后轮询结果。见 [控制台界面](mvp/src/gui.html)、[GUI 窗口](mvp/src/gui_window.rs)、[品牌图标](mvp/src/app_icon.rs)、[回环协议](docs/protocols/local-http-api.md)。

桌面端以 Win32 单实例互斥与系统托盘管理生命周期。最小化到托盘后采集后台继续工作；开机自启设置与当前用户注册表同步。本地记忆控制台可管理隐私词表、进程黑名单（`blocked_processes`）、`adapters_path`、保留天数、模型库与历史复盘报告，配置保留天数时在启动期清理过期提交并联动清理队列。开启记忆库隐私锁后，启动及隐藏到托盘自动上锁，口令采用 `PBKDF2-SHA256` 校验并带指数冷却；锁定期间受保护的检索、复盘、词表、模型操作与 `GET /api/doctor` 等接口统一返回 HTTP `423`，`GET /api/state` 裁剪敏感字段与 `daemon_error`，并暂停嵌入式 Recall HUD。

## 从输入到提交

- 默认 `rime-hybrid`。Weasel 中 `typeriary_capture.lua` 观察上屏与编辑事件，通过双向 Named Pipe `\\.\pipe\typeriary-rime-v1` 交给采集后台组稿。`typeriary_corrector.lua` 在输入法侧补充拼写候选。窗口、进程或联系人切换时，后台在内存中按焦点作用域暂存近期未发送草稿（最多 16 份、30 分钟过期），切回后优先同步可读控件文本或恢复暂存草稿；普通回车才将非空白草稿作为有效提交交给存储层。粘贴快捷键提示后台在本机确认焦点权限后读取纯文本剪贴板并触发翻译。见 [Rime 帧格式与应答](docs/protocols/rime-pipe-v1.md)。
- 小狼毫激活且未处于组词态或受限焦点时，纯长按右 `Alt`（默认阈值 350 ms，可调范围 0–5000 ms，避开组合键）由 [voice_input/](mvp/src/voice_input/mod.rs) 与 [voice_asr.rs](mvp/src/voice_asr.rs) 执行纯本地离线语音输入：通过非阻塞 `WH_KEYBOARD_LL` 钩子触发 WinMM 16 kHz 单声道内存录音（零临时文件，解码后清零），常驻加载 `<data_dir>/voice/` 下的 `sherpa-onnx` 运行时与 SenseVoiceSmall int8 模型完成离线识别，期间仅展示不抢焦点的同主题 Firefly 真胶囊 **Voice HUD**（实时 PCM 波形，不依赖 Windows `Win+H` 或网络代理）；松开后经 `SendInput(KEYEVENTF_UNICODE)` 上屏并通过 `RimeContextSources::push_voice_commit` 直接接入记忆与实时翻译。
- UIA 观察前台焦点并补采语音、粘贴等批量输入。输入框清空时筛选有效提交，并与近期 Rime 输入去重。可编辑焦点持续至少 1000 ms 时写入独立停留记录（`focus_dwells`），有效提交可附带关联的 `dwell_ms`；系统键鼠空闲满 5 分钟自动截断回溯。`adapters.json` 先匹配窗口标题，必要时在当前 HWND 标题栏内查询；UIA 预算 50 ms，按 HWND 缓存 500 ms。密码框、进程黑名单、高权限窗口与自排除进程在采集入口由隐私门控拦截并终止停留计时。见 [适配器协议](docs/protocols/adapters-schema.md)。
- 微信 4.x 在 `rime-hybrid` 采集链路中使用 `typeriary-poc-wechat-ocr` 仅裁剪会话标题，通过 `Windows.Media.Ocr` 识别联系人，并在读取前校验进程完整性级别；可通过 `disable_wechat`、`--disable-wechat` 或 `blocked_processes` 停用。见 [采集后台](mvp/src/daemon.rs)、[微信 OCR](poc/wechat-header-ocr/src/ocr.rs)。

## 统一 `/v1` 推理、本机模型与路由（RFC-001）

所有推理请求统一走 OpenAI 兼容 `POST /v1/chat/completions`，模型发现走 `GET /v1/models`，原单文件编译入口已拆分为以下模块化分层：

- **网络校验与代理工具（[net_util.rs](mvp/src/net_util.rs)）**：本机端点校验（`GetAdaptersAddresses` 网卡归属 + `GetExtendedTcpTable` 监听 PID + `QueryFullProcessImageNameW` / `GetProcessTimes` 身份与代理进程拒绝，禁用代理与重定向）；公网 HTTPS 复盘端点校验（拒绝回环/私网/CGNAT/链路本地/ULA/组播地址，并通过 `PinnedSocketResolver` 固定解析 IP 防 DNS 重绑定）；导出 Windows 代理与无窗子进程工具供语音和 Rime 安装复用。
- **路由、能力与互斥（[inference/](mvp/src/inference/mod.rs)）**：
  - [routing.rs](mvp/src/inference/routing.rs)：`VerifiedLocalTarget` 字段私有，只能通过内置运行时租约或经身份与请求监控策略（拒绝 `Enabled`，`Unknown` 需用户显式信任）核验的外部本机服务构造；`resolve_compilation_target` 统一解析 `BuiltinLocal` / `ExternalLocal` / `RemoteApi` / `OfflineMock`。主引擎切换为 `remote_api` 时保留 `last_local_target` 供实时翻译继续使用。
  - [capabilities.rs](mvp/src/inference/capabilities.rs)：按 `(service_identity, model_id, build_version, routing_revision)` 缓存 `chat_template_kwargs` 与结构化输出支持度，仅在明确 HTTP 400 不支持可选字段时有限降级。
  - [coordination.rs](mvp/src/inference/coordination.rs)：`CompileCoordinator` 基于 `<data_dir>/compile-lease.json` 与 `(SID, 规范化 data_dir)` 命名互斥量实现跨进程复盘独占与翻译暂停（`(job_id, lease_generation)` 围栏 + PID/创建时间防复用），覆盖手动 GUI、CLI、MCP 及第二期定时复盘；`translate.enabled` 与「全部恢复」不能清除活跃复盘租约。
- **内置运行时与外部本机发现（[local_llm/](mvp/src/local_llm/mod.rs)）**：
  - [manifests.rs](mvp/src/local_llm/manifests.rs) & [gguf.rs](mvp/src/local_llm/gguf.rs)：锁定 `ggml-org/llama.cpp` `b13368`（CUDA 13.5 / CUDA 12.4 / Vulkan / CPU）与默认 `qwen3.5-9b` / 可选 `qwen3.5-4b`（Q4_K_M）清单及 SHA-256，校验文本 GGUF 元数据并排除视觉投影层（`mmproj*.gguf`）。
  - [hardware.rs](mvp/src/local_llm/hardware.rs) & [install.rs](mvp/src/local_llm/install.rs)：64 位 DXGI 显存探测、动态加载 `nvml.dll` 与 `vulkan-1.dll`（确认存在非 CPU 物理设备），按需下载或经 `typeriary llm import` 离线导入本地 GGUF 至独立 `<llm_root>`（校验峰值空间、SHA-256、重解析点与安全解压）。
  - [runtime.rs](mvp/src/local_llm/runtime.rs)：GUI/CLI/MCP 共用跨进程命名互斥量与 Windows Named Job Object（`Local\TyperiaryLlmJob_<sid>_<hash>`）托管 `llama-server`，每次启动生成 32 字节 CSPRNG `LLAMA_API_KEY`（DPAPI 加密存入 `runtime-state.json`），支持 `--sleep-idle-seconds`（5/10/30/60 分钟或永不释放），状态轮询使用不唤醒休眠模型的 `/health`。
  - [external.rs](mvp/src/local_llm/external.rs)：仅在用户主动触发时探测本机与常用端口（8080/8000/1234），识别 Strata `/v1/status` 请求记录策略与实时容量，展示缓存 TTL 为 20 秒；卸载仅在绑定服务身份授权且实时确认全部客户端空闲时发出 `POST /v1/unload`。

## 持久化与编译

| 组件 | 写入与读取边界 |
| --- | --- |
| `memory.sqlite3` | WAL 数据库保存明文提交、语境、去重关系、独立停留记录（`focus_dwells`）、本机报告及 §8.4 溯源/覆盖列（`compilations`）与修订号表（`store_revisions`）；启用 `PRAGMA secure_delete = ON`、FTS5 trigram 索引 `commits_fts`（短词自动回退）及 `CompileRange` 时间筛选。 |
| `vault.sqlite3` | AES-256-GCM 加密规范名与别名，主密钥与数据库分离；`vault_meta.privacy_revision` 在每次 `register`/`forget` 时单调递增。 |
| 隐私网关 | 正则与高熵检测命中凭据时替换为 `[SECRET]`，本地 `PrivacyDiff` 记录字节区间、掩码与规则。秘密及未登记联系人停留汇总掩码在还原报告时继续保留 `[SECRET]`。 |
| `queue-v2.sqlite3` | 第一期起所有新任务进入目标隔离的 `jobs_v2`、`queue_target_health` 与 `scheduled_runs`（`UNIQUE(schedule_id, local_date)`）；仅保存来源引用与受保护中间/最终结果，不存密钥或可直接重发提示词。升级时通过 `quarantine_legacy_queue` 隔离并清空旧 `queue.sqlite3` 未完成载荷。 |
| `config.json` v2 | 启动时按 v2 结构规范化加载，按 `config_revision` 与逐字段版本戳串行合并或返回 `409` 冲突，`routing_revision` 仅在路由/凭据/授权变化时递增。 |

编译模块已拆分为 [compile/mod.rs](mvp/src/compile/mod.rs) 与 [compile/budget.rs](mvp/src/compile/budget.rs)，CLI 默认使用 Offline Mock，真实推理共用 `OpenAiCompatBackend` 与脱敏后 `TokenBudget` 校验（单次超限时显式返回 `CompileBudgetExceeded` 与建议范围，禁止静默截断）。

- **第二期能力（layered summaries & daily review）**：在第一期预算、来源与授权基础上扩展分层摘要、缺口补齐、本机证据回查（保持 `[SECRET]` 遮盖，禁止转发已还原报告，规划模块 `mvp/src/compile/summary.rs`）与 `DailyReviewScheduler`（默认关闭、支持 `follow_main` / `builtin` / `external_local` / `remote_api` 四种策略、按本地日期去重、锁定态照常执行且结果解锁后可见，规划模块 `mvp/src/compile/schedule.rs`）。
- **待真机/实模验证项**：CUDA/Vulkan/CPU 在物理 GPU 上的驱动回退链以及 Qwen3.5 9B 快翻/精翻对照旧版基线的盲评质量与延迟指标仍需真机验收。

字段与索引见 [存储协议](docs/protocols/storage-schema.md)，出站边界见 [安全说明](SECURITY.md)。

## 两个浮窗

**Translate HUD** 随 `Weasel` 候选窗、光标选区或 UIA 控件矩形定位，避让窗口类名为 `Weasel` 的候选框，并以 `WS_EX_NOACTIVATE` 保证绝不抢夺宿主焦点，支持 `PerMonitorV2` 高 DPI 与系统深浅色/高对比同步。通过 `VerifiedLocalTarget` 仅调用本机 SSE `/v1/chat/completions`；开启思考精翻时先输出完整快翻并允许直接发送，编辑停顿达到 `think_delay_ms` 后自动启动二阶段思考精翻（跨帧剥离 `<think>`/`<notes>`/代码围栏与源文回显并校验 `finish_reason == "length"`）。复盘期间按 `CompileCoordinator` 暂停翻译并拒绝拦截新回车（中途已拦截则保留原文不自动发送）；外部服务忙碌时显示「本机模型忙碌」并仅保留最新有效草稿。见 [翻译逻辑](mvp/src/translate.rs)、[翻译浮窗](mvp/src/translate_hud/mod.rs)。

**Recall HUD** 通过 `typeriary-poc-hud-win` 绑定默认全局热键 `Alt+Shift+Space`。打开 `/recall`、选择记忆后，暂存剪贴板，恢复目标焦点并粘贴，随后恢复剪贴板。桌面端将其嵌入托盘进程，检索时实时重载最新记忆；开启记忆库隐私锁且处于锁定态时暂停响应。独立运行可执行 `typeriary hud`。见 [检索 HUD](poc/hud-win/)、[回填实现](poc/hud-win/src/inject.rs)。

## Agent 接口

CLI 提供 `typeriary doctor --json` 环境诊断、`typeriary llm status|install|import|discover|unload` 本机模型管理，以及统计、检索、编译（仅支持 `--api-key-stdin`，移除明文 `--api-key`）、Rime、假名库、配置与记忆治理命令。`typeriary mcp` 以 stdio 提供 MCP 服务，客户端从 `tools/list` 读取该版本工具定义。Agent 可指定与桌面相同的数据目录，共用本机存储、跨进程复盘租约与编译网关。项目总控见 [PROJECT.md](PROJECT.md)、领域术语见 [GLOSSARY.md](GLOSSARY.md)、部署步骤见 [Typeriary Skill](skills/typeriary/SKILL.md)。
