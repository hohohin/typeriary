# Typeriary 项目总控

> 本文件维护当前开发状态、有效工程约定、活跃缺口、领域检索入口与最近 3 条里程碑。稳定架构与数据边界见 [ARCHITECTURE.md](ARCHITECTURE.md)，更早里程碑见 [进展归档](docs/archive/progress-archive.md#归档条目)。

## 目前进展

Typeriary 当前为面向 Windows 10/11 的本地优先工作记忆桌面应用，工作区在根目录统一使用 `rust-toolchain.toml` 固定的 Rust `1.90.0`、Edition `2024` 与单一 `Cargo.lock`，包含 5 个 crate（`mvp`、`poc/capture-win`、`poc/privacy-gateway`、`poc/hud-win`、`poc/wechat-header-ocr`）。

`dev` 分支已合入的核心能力：

- **输入采集、停留追踪与小狼毫精装**：以 `rime-hybrid`（Weasel Lua + 命名管道 `\\.\pipe\typeriary-rime-v1`）为主、UIA 焦点与粘贴/语音补采（`UIA_INIT_LOCK` 串行重试 + 辅助线程按需懒初始化 + `capture_uia` 5 档退避自愈重连，根治瞬时 `0x80004005`）及微信 4.x 仅标题栏（header-only）OCR 为辅；支持可编辑焦点独立停留计时（`focus_dwells` / `dwell_ms`，空闲 5 分钟回溯）。新增一键配齐输入法（`POST /api/rime/setup-all`、`typeriary rime setup-all [--no-grammar]`，自动跳过已装项、默认勾选可选 ~366 MB 语法模型并在下载失败时降级告警保底部署）、默认开启的锁定半角模式（防误触 `Shift+空格` 变全角宽字符）与中文闭合标点自动成对居中（`【】`、`“”`、`‘’`、`（）`、`《》` + `RimeOp::Pair` 光标感知合成 + 不重按 Shift 的 `VK_LEFT` 注入）。新增小狼毫激活态纯长按右 Alt（阈值 0–5000 ms 可调，提供手感预设与折叠毫秒滑块实时生效）纯本地离线语音输入（模块化 `voice_input/` + `voice_asr.rs`：WinMM 内存录音 + 按需并发预热与空闲 10 分钟自动卸载的 `sherpa-onnx` SenseVoiceSmall int8 推理 + 去直流/RMS/调制抗底噪幻觉门控 + `KEYEVENTF_UNICODE` 上屏，彻底摆脱 Windows `Win+H` 与网络代理依赖），展示带淡入淡出、宽度平滑插值与最后 10 秒倒计时提醒的 Firefly 真胶囊 Voice HUD 并直连记忆/翻译链路，同时提供控制台一键安装与 `typeriary voice status|install|check` 命令。部署时默认写入 `weasel.custom.yaml` 横排候选条补丁，支持蔚来 firefly「萤光派对」单行真胶囊（`firefly_inline`）、双层拼色胶囊（`firefly_stacked`）与小狼毫默认外观三态切换及深浅色跟随；`WeaselDeployer /deploy` 超时按是否含语法模型自适应放宽（60 s / 120 s）；纠错器支持多打删键与未切分成功时的排序提权，并提供一键流式安装/条件挂载万象中文语法模型（`wanxiang-lts-zh-hans.gram` / `librime-octagram`、`POST /api/rime/install-grammar`、`typeriary rime install-grammar`）。
- **记忆存储与检索**：`memory.sqlite3` 启用 WAL、`PRAGMA secure_delete = ON` 与 FTS5 trigram 全文索引（短词自动回退）；支持分页检索（`recall_page` / `active_commits_page`）、报告编辑持久化（`compilations.edited_markdown`）、§8.4 溯源/覆盖列与 `store_revisions`（`source_revision` / `destructive_revision`）、单条删除、按保留天数联动清理 `queue-v2.sqlite3` 并使受影响任务失效，以及本地/显式时间范围（`CompileRange`）编译。
- **隐私脱敏与假名还原**：采集前门控密码框、`SENSITIVE_PROCESSES`、用户自定义 `blocked_processes`、提权窗口与自排除进程；编译前经过本机隐私网关，以正则/高熵规则替换为 `[SECRET]`，并使用 AES-256-GCM 加密的 `vault.sqlite3`（含单调 `vault_meta.privacy_revision`）双向映射与还原已登记实体。
- **统一 `/v1` 推理与本机模型（RFC-001）**：已全面采用 OpenAI 兼容 `POST /v1/chat/completions` 与 `GET /v1/models`（彻底移除 `ollama.rs` 与独立远程翻译 API，原单文件编译入口拆分为模块化 `compile/`）。新增 [net_util.rs](mvp/src/net_util.rs)（5 s 缓存网卡列表、快速监听 PID 校验、非代理保护与公网 HTTPS DNS 固定 IP 解析）、[inference/](mvp/src/inference/mod.rs)（类型级本机限定 `VerifiedLocalTarget`、`CapabilityCache` 含 `supports_reasoning_effort`、跨进程 `CompileCoordinator` 复盘租约互斥与 120 ms 快缓存）、[local_llm/](mvp/src/local_llm/mod.rs)（锁定 `llama-server b13368` CUDA 13.5/12.4/Vulkan/CPU 清单与回退启动、64 位 DXGI/NVML/Vulkan 硬件检测、SHA-256 与重解析点校验安装、本地 GGUF 离线导入、Named Job Object 与 `LLAMA_API_KEY` 按需托管、非大模型本地端口过滤、Strata `0.1.93` `/v1/status` 载入态/并发态/请求记录策略保护与空闲卸载授权）、目标隔离 `queue-v2.sqlite3` 与旧队列隔离、`config.json` v2 并发合并/`409` 冲突保护、`routing_revision` 及启动静默 v1→v2 安全迁移（`GuiConfig::load_and_migrate`，无条件丢弃已移除 `translate.*` 远程字段）。本机引擎连接入口合并真实 1-token 推理探测、严格模型校验与未加载显存唤醒确认门控（`requires_wake_confirm` / `allow_wake`）。
- **编译预算、分层记忆、自动复盘与智能体轨迹**：[compile/](mvp/src/compile/mod.rs) 落实脱敏后 `TokenBudget` 校验与超限建议（[budget.rs](mvp/src/compile/budget.rs)）、分层摘要/缺口补齐/本地证据回查（[summary.rs](mvp/src/compile/summary.rs)）、默认关闭的 `DailyReviewScheduler`（[schedule.rs](mvp/src/compile/schedule.rs)，支持 4 种目标策略、按日去重、锁定态后台执行、脱敏通知与 `POST /api/daily-review/catch-up`），以及仅保留在当次运行内存中的 `CompileAgentTrace` / `TraceObserver`（FIFO 上限 16 条，不含 `[SECRET]`，删改记忆或遗忘实体时同步擦除）。
- **实时翻译、草稿防污染与双浮窗**：Translate HUD 已模块化拆分至 `mvp/src/translate_hud/`，采用 `WS_EX_LAYERED` + SDF 抗锯齿真胶囊拼色壳体、嵌套黑曜石操作舱（`toolbar_pod`）、共享 `FadeAnim` 120 ms/100 ms `SourceConstantAlpha` 可打断淡入淡出（淡出态 `HTTRANSPARENT` 透传点击）、按需自适应定时器与 `DibSurface`/`HFONT` 缓存、单调不缩窄流式宽度与 `SPI_GETCLIENTAREAANIMATION` 门控 cubic ease-out 过渡、多屏 DPI 归一化拖动、`WS_EX_LAYERED` SDF 暂停菜单、基于 `VerifiedLocalTarget` 的两阶段快翻/思考精翻（Strata 精翻自动采用 `reasoning_effort: "low"` + 1024 token 并支持 HTTP 400 自动降级 `<notes>`）、复盘租约暂停提示、外部忙碌单最新草稿保留、微信延迟 OCR 接管与瞬时失焦防闪烁、`WM_THEME_REFRESH` 实时热切换，以及四层输入草稿防污染（Rime Lua `clear`/`resync` 快捷键、`clear_window` 终态全窗口清空、盲打禁止复活挂起旧稿与宿主点击重置、沉降后 UIA 真值纠偏）；Recall HUD（`Alt+Shift+Space`）直连 SQLite FTS5 全量历史检索、48 DIP 双行抗锯齿胶囊行、120 ms 淡入动效、主题热切换与隐私锁锁定态横幅（按 Enter 唤起控制台解锁）；双浮窗共用 `typeriary_poc_hud_win::win_clipboard::ClipboardSwap`（3 项剪贴板隐私标记 + 500 ms 所有者校验异步还原）。
- **桌面控制面与开箱体验**：WebView2 控制台内置单一事实来源可扩展主题引擎（`theme.rs`，`render_all_themes_css()` 服务端统一注入零首屏闪烁，支持内置 3 套主题与 `<data_dir>/themes/*.json` 外部主题包），实现控制台、WebView2 背景色、直接 `DwmSetWindowAttribute` 标题栏、按任务栏实时 DPI 缩放的托盘图标、`/favicon.ico?theme=` 与双浮窗零重启热更替；主窗口支持 `460×500` 最小尺寸、`window_bounds` 工作区钳位持久化、`WM_APP` 二次启动唤起及 `uxtheme` 深色动态右键托盘菜单（左键前台显隐切换、快捷锁定与暂停/恢复翻译）。回环 HTTP 严格校验 `Host`/令牌、分离慢接口并发配额、提供 20 秒外部服务展示缓存（卸载始终直读实时状态），并落实记忆域隐私锁 `423` 门控（`LOCKED_MEMORY_CONFIG_DENYLIST` 6 键拦截，非记忆设置、`GET /api/doctor`、`/api/update*` 与 `daemon_error` 正常放行）；控制台按 `记忆库 → 实时翻译 | 模型配置 → 输入法与采集 → 系统与安全 → 软件更新` 编排，支持内置/本机/远程三态配置、复盘取消、`预览 | 编辑 | 智能体透视` SSE 流式轨迹与宽屏弹窗回查（高亮占位符胶囊并支持本机解锁态对照，修复 `analysis_think` 参数下发）、报告编辑持久化、防抖分页检索、渐进式新手「输入法与采集」页面、GitHub Release 自动检测/后台下载校验与手动「立即重启更新」（[updater.rs](mvp/src/updater.rs)）、主题化确认弹窗、全中文化健康自检与隐私审计 Diff 及 `onboarding_dismissed` 配置持久化。
- **Agent / CLI 接口**：提供 `doctor`、`llm`（`status|install|import|discover|unload`）、`rime`、`voice`、`vault`、`config`、`memory`、`recall`、`compile`（仅支持 `--api-key-stdin`，移除明文 `--api-key`）等 `--json` 子命令及 `typeriary mcp` stdio 服务。

## 关键约定

- **隐私与安全边界**：密码框、黑名单进程、高完整性窗口与自排除进程的输入必须丢弃；远端编译必经本机隐私网关；凭据、`vault.key`、`api_key` 与隐私锁口令校验材料严禁写入日志、错误、HTTP 或 MCP 诊断返回。详情见 [SECURITY.md](SECURITY.md)。
- **协议与数据结构同步**：更改 Rime 管道帧格式、SQLite DDL、适配器 Schema 或桌面回环 HTTP 路由时，必须同步更新 `docs/protocols/` 对应协议文档。
- **双 UI 栈与体验规范**：桌面界面同时包含 WebView2 控制台（[gui.html](mvp/src/gui.html)）与 Win32 原生浮窗/托盘（[translate_hud/](mvp/src/translate_hud/mod.rs)、[win_hud.rs](poc/hud-win/src/win_hud.rs)）；设计、修改或审查前先读 [UI 设计与验收](docs/UI-DESIGN-SPEC.md)。
- **单一事实来源（SSOT）**：稳定系统边界维护在 [ARCHITECTURE.md](ARCHITECTURE.md)；动态状态、约定、缺口与最近 3 条里程碑维护在本文件；纯领域定义与 `_Avoid:_` 维护在 [GLOSSARY.md](GLOSSARY.md)；跨模块公共入口维护在 [公共复用入口速查](docs/REUSE-INDEX.md)；被挤出的历史里程碑移入 [进展归档](docs/archive/progress-archive.md#归档条目)。
- **Windows 打包与发版**：标签工作流 [release.yml](.github/workflows/release.yml) 校验 Tag 与工作区版本一致后，构建并发布 Inno Setup 一键安装包 `Typeriary-Setup-<version>-x64.exe`、`typeriary-windows-x86_64.zip`（含 `typeriary.exe`、`typeriary-gui.exe`、`README.md`、`LICENSE`、`skills/typeriary/SKILL.md`）、`packaging/install.ps1` 及 `SHA256SUMS.txt`；本地安装器构建脚本见 [build-installer.ps1](packaging/build-installer.ps1)（[typeriary.iss](packaging/typeriary.iss)），PowerShell 安装与卸载脚本见 [install.ps1](packaging/install.ps1)。

## 活跃缺口

- **内置 `llama-server` 多后端实机验收**：本机已完成 Strata `0.1.93`（`qwen4-35b-a3b-compact`）1-token 校验与快翻/低思考精翻实测，但仍待在物理多显卡/无独显环境下补完内置 `llama-server b13368` 的 CUDA 13.5 / CUDA 12.4 / Vulkan / CPU 实机回退链与 `qwen3.5-9b` 盲评延迟基线。
- `README.md` 后续可按需补充真实运行态控制台与双浮窗截图/动图。
- 记忆库隐私锁目前作用于桌面回环 HTTP 会话与嵌入式 Recall HUD，独立 CLI 与 stdio MCP 路径仍直接读取本机数据目录（但共用数据去向、脱敏、来源失效与复盘租约互斥规则）。
- 非 Windows 平台（如 macOS Squirrel 输入法适配）仍为远期规划，当前未排期。

## 按领域查阅

| 领域 / 任务 | 直达入口 |
| --- | --- |
| 系统边界、进程职责与数据流 | [ARCHITECTURE.md](ARCHITECTURE.md) |
| 隐私边界、秘密门控与漏洞披露 | [SECURITY.md](SECURITY.md) |
| 领域术语口径与禁用别名 | [GLOSSARY.md](GLOSSARY.md) |
| 跨模块公共导出与 UI 复用入口 | [docs/REUSE-INDEX.md](docs/REUSE-INDEX.md) |
| WebView2 控制台与原生浮窗 UI/动效规范 | [docs/UI-DESIGN-SPEC.md](docs/UI-DESIGN-SPEC.md) |
| Rime 命名管道帧与草稿协议 | [docs/protocols/rime-pipe-v1.md](docs/protocols/rime-pipe-v1.md) |
| 应用语境适配器 Schema 与解析优先级 | [docs/protocols/adapters-schema.md](docs/protocols/adapters-schema.md) |
| SQLite 表结构、`config.json` 与 `vault.key` | [docs/protocols/storage-schema.md](docs/protocols/storage-schema.md) |
| 桌面回环 HTTP API 与隐私锁路由 | [docs/protocols/local-http-api.md](docs/protocols/local-http-api.md) |
| 统一 `/v1` 推理与模型管理设计 | [docs/rfcs/rfc-001-unified-v1-local-inference.md](docs/rfcs/rfc-001-unified-v1-local-inference.md) |
| 安装诊断、Rime 部署与 Agent/MCP 操作 | [skills/typeriary/SKILL.md](skills/typeriary/SKILL.md) |
| Windows 安装脚本、CI 与 Tag 发版 | [packaging/install.ps1](packaging/install.ps1) · [.github/workflows/ci.yml](.github/workflows/ci.yml) · [.github/workflows/release.yml](.github/workflows/release.yml) |
| 历史里程碑与早期方案归档 | [docs/archive/progress-archive.md](docs/archive/progress-archive.md#归档条目) · [docs/archive/legacy-design-v0.1.md](docs/archive/legacy-design-v0.1.md) |

## 最近里程碑

1. **2026-12-28 · v1.1.1 修复实时翻译发送译文在全应用静默失败的问题**：根因是 `send_draft()` 在注入前调用 `RimeContextSources::set_injecting(true)` 清空 `focused_control`、`publish_uia_scope()` 注入期提前返回以及 `daemon.rs` 对 `ignores_event()` 误调 `publish_uia_non_editable()`，导致 `draft_focus_valid()` 命中 `(fresh_uia && live_control.is_none())` 中止发送并清空翻译条。处理：`set_injecting()` 保留 `focused_control` 仅抑制文本/范围缓冲，`publish_uia_scope()` 在注入守卫前按时间戳防乱序更新 `focused_control`，`daemon.rs` 在 `Access::Normal` 下始终调用 `publish_uia_scope()`（仅清空批量输入基线）；补齐 2 项回归测试并发布 `v1.1.1`（`v1.1.0` 用户可通过「软件更新」页自动检测拉取）。
2. **2026-12-28 · v1.1.0 安装包静默清理旧版残留与 GitHub Release 自动更新标签页**：① **静默清理旧绿色版与接管自启/快捷方式**：新增 [packaging/legacy-cleanup.ps1](packaging/legacy-cleanup.ps1) 并嵌入 [packaging/typeriary.iss](packaging/typeriary.iss)，安装前从运行中进程、`Run\Typeriary` 自启项、用户 `PATH`、开始菜单/桌面快捷方式及历史默认目录精准定位旧版，静默删除散落旧程序与失效 `PATH`（跳过开发 `target\` 目录，且严格保留 `%USERPROFILE%\.typeriary` 历史记忆、隐私词表、语音模型与 `builtin.llm_root` 本地模型）；安装后自动接管旧自启项与桌面快捷方式，并支持 `/AUTORELAUNCH=1` 静默更新无缝重启；② **GitHub Release 自动更新与「软件更新」标签页**：新增 [mvp/src/updater.rs](mvp/src/updater.rs) 与独立侧栏第 6 标签页 `#page-update`（有更新显示微光圆点 `#update-nav-dot`），支持 `ETag` `304` 与限流 `302` 回退检测、HTTPS/域名白名单/重定向校验、后台流式下载及双重 `SHA256SUMS.txt` 校验；严格遵循仅在用户点击「立即重启更新」时安装（含活跃任务 `409` 确认门禁）；`config.json` 新增默认开启的 `update.{auto_check, auto_download}`（隐私锁锁定态正常可用）。
3. **2026-12-28 · v1.0.0 正式版发布：Windows 一键安装器、v1→v2 静默迁移、UIA `0x80004005` 根治、智能体透视与新手开箱全面升级**：① **可分发安装器与旧配置升级**：新增 [packaging/typeriary.iss](packaging/typeriary.iss) 与 [packaging/build-installer.ps1](packaging/build-installer.ps1)（`mvp/build.rs` 同步导出多分辨率 `typeriary.ico`），升级 `release.yml` 自动发布 `Typeriary-Setup-<version>-x64.exe`；在 `config.rs` 新增 `GuiConfig::load_and_migrate`（跨进程互斥锁静默升级 v0.10.x `config.json` 至 v2，丢弃已移除 `translate.*` 远程字段并保留用户偏好、隐私锁与有效 HTTPS `remote_api` 复盘配置），彻底解决老用户升级启动报错 `translate.provider_mode has been removed`；② **UIA `0x80004005` 自愈与输入精修**：`win_sensor.rs` 引入 `UiaInitError`、`UIA_INIT_LOCK` 串行重试与辅助线程懒初始化，`daemon.rs` 增加 5 档退避重连循环；新增默认开启的 `lock_half_shape`（锁定半角防误触 `Shift+空格`）与 `auto_pair_punct`（中文闭合标点 `【】` `“”` `‘’` `（）` `《》` 自动成对居中，`RimeComposerEngine` 升级光标感知合成与 `VK_LEFT` 注入）；③ **智能体透视与新手「输入法与采集」重构**：`gui.html` 全面重构并新增 `预览 | 编辑 | 智能体透视` 三态切换 + 宽屏 `<dialog id="trace-dialog">`（SSE 实时流式轨迹、占位符胶囊与本机还原对照，修复 `analysis_think` 参数下发）；新增 `POST /api/rime/setup-all` 与 `typeriary rime setup-all [--no-grammar]` 一键配齐小狼毫/雾凇/可选语法模型/单次部署，并将 `#page-capture` 收敛为顶部 Hero 单主路径 + 折叠进阶调优与日志；同步升级版本至 `1.0.0` 及 `CHANGELOG.md`、`README.md`、`skills/typeriary/SKILL.md` 与协议文档。
