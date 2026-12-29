# Typeriary 项目总控

> 本文件维护当前开发状态、有效工程约定、活跃缺口、领域检索入口与最近 3 条里程碑。稳定架构与数据边界见 [ARCHITECTURE.md](ARCHITECTURE.md)，更早里程碑见 [进展归档](docs/archive/progress-archive.md#归档条目)。

## 目前进展

Typeriary 当前为面向 Windows 10/11 的本地优先工作记忆桌面应用，工作区在根目录统一使用 `rust-toolchain.toml` 固定的 Rust `1.90.0`、Edition `2024` 与单一 `Cargo.lock`，包含 5 个 crate（`mvp`、`poc/capture-win`、`poc/privacy-gateway`、`poc/hud-win`、`poc/wechat-header-ocr`）。

`dev` 分支已合入的核心能力：

- **输入采集、停留追踪与小狼毫精装**：以 `rime-hybrid`（Weasel Lua + 命名管道 `\\.\pipe\typeriary-rime-v1`）为主、UIA 焦点与粘贴/语音补采（`UIA_INIT_LOCK` 串行重试 + 辅助线程按需懒初始化 + `capture_uia` 5 档退避自愈重连，根治瞬时 `0x80004005`；引入 `IUIAutomationCacheRequest` 缓存读取、窗口级卡顿退避、`CONTEXT_MISS_TTL`/`CONTEXT_TIMEOUT_TTL` 15 s 负缓存、Rime 组词态 `UiaPauseGate` 物理停采 UIA，以及面向钉钉 `DingTalk.exe`/`DingTalkLauncher.exe` 的全链路零 UIA 隔离模式——跳过 `win_sensor`/`ForegroundInspector`/Recall HUD 全部 `IUIAutomation` 调用，改用纯 Win32 进程/完整性/登录标题/`ES_PASSWORD` 门控与盲打翻译）及微信 4.x 仅标题栏（header-only）OCR 为辅；支持可编辑焦点独立停留计时（`focus_dwells` / `dwell_ms`，空闲 5 分钟回溯）。新增一键配齐输入法（`POST /api/rime/setup-all`、`typeriary rime setup-all [--no-grammar]`，自动跳过已装项、`winget` 锁定小狼毫 `0.17.4` 稳定版并支持官方安装包 SHA-256 校验兜底，安装包更新通过 `typeriary rime repair-weasel --no-deploy` 自动单次 UAC 静默将 `0.18.0` 切回 `0.17.4`，未完成时控制台与 `doctor` 保留「切回 0.17.4」`POST /api/rime/switch-weasel` 兜底入口、默认勾选可选 ~366 MB 语法模型并在下载失败时降级告警保底部署）、默认开启的锁定半角模式（防误触 `Shift+空格` 变全角宽字符）与中文闭合标点自动成对居中（`【】`、`“”`、`‘’`、`（）`、`《》` + `RimeOp::Pair` 光标感知合成 + 不重按 Shift 的 `VK_LEFT` 注入）。新增小狼毫激活态纯长按右 Alt（阈值 0–5000 ms 可调，提供手感预设与折叠毫秒滑块实时生效）纯本地离线语音输入（模块化 `voice_input/` + `voice_asr.rs`：WinMM 内存录音 + 按需并发预热与空闲 10 分钟自动卸载的 `sherpa-onnx` SenseVoiceSmall int8 推理 + 去直流/RMS/调制抗底噪幻觉门控 + `KEYEVENTF_UNICODE` 上屏，彻底摆脱 Windows `Win+H` 与网络代理依赖），展示带淡入淡出、宽度平滑插值与最后 10 秒倒计时提醒的 Firefly 真胶囊 Voice HUD 并直连记忆/翻译链路，同时提供控制台一键安装与 `typeriary voice status|install|check` 命令。部署时默认写入 `weasel.custom.yaml` 横排候选条补丁，支持蔚来 firefly「萤光派对」单行真胶囊（`firefly_inline`）、双层拼色胶囊（`firefly_stacked`）与小狼毫默认外观三态切换及深浅色跟随；`WeaselDeployer /deploy` 超时按是否含语法模型自适应放宽（60 s / 120 s）；纠错器支持多打删键与未切分成功时的排序提权，并提供一键流式安装/条件挂载万象中文语法模型（`wanxiang-lts-zh-hans.gram` / `librime-octagram`、`POST /api/rime/install-grammar`、`typeriary rime install-grammar`）。
- **记忆存储与检索**：`memory.sqlite3` 启用 WAL、`PRAGMA secure_delete = ON` 与 FTS5 trigram 全文索引（短词自动回退）；支持分页检索（`recall_page` / `active_commits_page`）、报告编辑持久化（`compilations.edited_markdown`）、§8.4 溯源/覆盖列与 `store_revisions`（`source_revision` / `destructive_revision`）、单条删除、按保留天数联动清理 `queue-v2.sqlite3` 并使受影响任务失效，以及本地/显式时间范围（`CompileRange`）编译。
- **隐私脱敏与假名还原**：采集前门控密码框、`SENSITIVE_PROCESSES`、用户自定义 `blocked_processes`、提权窗口与自排除进程；编译前经过本机隐私网关，以正则/高熵规则替换为 `[SECRET]`，并使用 AES-256-GCM 加密的 `vault.sqlite3`（含单调 `vault_meta.privacy_revision`）双向映射与还原已登记实体。
- **统一 `/v1` 推理与本机模型（RFC-001）**：已全面采用 OpenAI 兼容 `POST /v1/chat/completions` 与 `GET /v1/models`（彻底移除 `ollama.rs` 与独立远程翻译 API，原单文件编译入口拆分为模块化 `compile/`）。新增 [net_util.rs](mvp/src/net_util.rs)（5 s 缓存网卡列表、快速监听 PID 校验、非代理保护与公网 HTTPS DNS 固定 IP 解析）、[inference/](mvp/src/inference/mod.rs)（类型级本机限定 `VerifiedLocalTarget`、`CapabilityCache` 含 `supports_reasoning_effort`、跨进程 `CompileCoordinator` 复盘租约互斥与 120 ms 快缓存）、[local_llm/](mvp/src/local_llm/mod.rs)（锁定 `llama-server b13368` CUDA 13.5/12.4/Vulkan/CPU 清单与回退启动、64 位 DXGI/NVML/Vulkan 硬件检测、SHA-256 与重解析点校验安装、本地 GGUF 离线导入、Named Job Object 与 `LLAMA_API_KEY` 按需托管、非大模型本地端口过滤、Strata `0.1.93` `/v1/status` 载入态/并发态/请求记录策略保护与空闲卸载授权）、目标隔离 `queue-v2.sqlite3` 与旧队列隔离、`config.json` v2 并发合并/`409` 冲突保护、`routing_revision` 及启动静默 v1→v2 安全迁移（`GuiConfig::load_and_migrate`，无条件丢弃已移除 `translate.*` 远程字段）。本机引擎连接入口合并真实 1-token 推理探测、严格模型校验与未加载显存唤醒确认门控（`requires_wake_confirm` / `allow_wake`）。
- **编译预算、分层记忆、自动复盘与智能体轨迹**：[compile/](mvp/src/compile/mod.rs) 落实脱敏后 `TokenBudget` 校验与超限建议（[budget.rs](mvp/src/compile/budget.rs)）、分层摘要/缺口补齐/本地证据回查（[summary.rs](mvp/src/compile/summary.rs)）、默认关闭的 `DailyReviewScheduler`（[schedule.rs](mvp/src/compile/schedule.rs)，支持 4 种目标策略、按日去重、锁定态后台执行、脱敏通知与 `POST /api/daily-review/catch-up`），以及仅保留在当次运行内存中的 `CompileAgentTrace` / `TraceObserver`（FIFO 上限 16 条，不含 `[SECRET]`，删改记忆或遗忘实体时同步擦除）。
- **实时翻译、草稿防污染与双浮窗**：Translate HUD 已模块化拆分至 `mvp/src/translate_hud/`，采用 `WS_EX_LAYERED` + SDF 抗锯齿真胶囊拼色壳体、嵌套黑曜石操作舱（`toolbar_pod`）、共享 `FadeAnim` 120 ms/100 ms `SourceConstantAlpha` 可打断淡入淡出（淡出态 `HTTRANSPARENT` 透传点击）、按需自适应定时器与 `DibSurface`/`HFONT` 缓存、单调不缩窄流式宽度与 `SPI_GETCLIENTAREAANIMATION` 门控 cubic ease-out 过渡、多屏 DPI 归一化拖动、`WS_EX_LAYERED` SDF 暂停菜单、独立于主引擎的「本机模型 | 云端 API」双通道切换（本机 `VerifiedLocalTarget` 支持两阶段快翻/思考精翻，Strata 精翻自动采用 `reasoning_effort: "low"` + 1024 token 并支持 HTTP 400 自动降级 `<notes>`；内置 3 个官方 HTTPS 云端链路固定只读模型：火山豆包 `doubao-seed-2-1-lite-260915` / DeepSeek `deepseek-chat` / 智谱 GLM `glm-4.5-flash`，及 `+ 自定义` HTTP/HTTPS 节点与模型通道，均仅在停止输入超过 1000 ms 后执行单段直译并在出站前拦截凭据/秘密）、`ForegroundInspector` 瞬态容错（100 ms COM 超时 / 150 ms 预算 / `InspectOutcome::Transient` 不清空活跃译文与 `focus = None` 容错）、复盘租约暂停提示、外部忙碌单最新草稿保留、微信延迟 OCR 接管与瞬时失焦防闪烁、`WM_THEME_REFRESH` 实时热切换，以及四层输入草稿防污染（Rime Lua `clear`/`resync` 快捷键、`clear_window` 终态全窗口清空、盲打禁止复活挂起旧稿与宿主点击重置、沉降后 UIA 真值纠偏）；Recall HUD（`Alt+Shift+Space`）直连 SQLite FTS5 全量历史检索、48 DIP 双行抗锯齿胶囊行、120 ms 淡入动效、主题热切换与隐私锁锁定态横幅（按 Enter 唤起控制台解锁）；双浮窗共用 `typeriary_poc_hud_win::win_clipboard::ClipboardSwap`（3 项剪贴板隐私标记 + 500 ms 所有者校验异步还原）。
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

1. **2026-12-29 · v1.2.2 根治钉钉卡死闪退与候选框半截渲染：钉钉全链路零 UIA、组词态物理暂停 UIA 与小狼毫 `0.17.4` 静默锁定切换**：① 根因定位：钉钉 Windows 端（Qt 5.15 `QWindowsUia` + `SystemAware`）叠加四线程高频 UIA 与组词期 TSF × UIA 重入导致低配机卡死/崩溃，同时 `winget` 未锁版本在 2026-12-18 后自动拉取的小狼毫 `0.18.0` 存在跨 DPI `SystemAware` 候选框 DirectComposition 硬裁切与卡死回归；② 处理：`poc/capture-win`、`mvp/src/rime_pipe.rs` 与 `poc/hud-win/src/win_anchor.rs` 对 `DingTalk.exe` / `DingTalkLauncher.exe` 启用全链路零 UIA 隔离（移除 `capture-win-dingtalk-uia` 与钉钉 `title_bar_paths`，改用纯 Win32 进程/完整性/登录锁屏标题/`ES_PASSWORD` 门控与盲打翻译），并新增 `UiaPauseGate` 在 Rime 组词期间物理暂停当前前台窗口 UIA 轮询；③ 小狼毫治理：`rime_setup.rs` 锁定 `0.17.4` 稳定版并提供官方安装包 SHA-256 校验兜底，新增 `typeriary rime repair-weasel` 与 `POST /api/rime/switch-weasel`，安装包 `typeriary.iss` 更新时对已部署插件且处于 `0.18.0` 的机器自动单次 UAC 静默切回 `0.17.4`（非 `0.18.0` 零耗时跳过），控制台与 `doctor` 保留极简兜底入口；同步更新 `SECURITY.md`、`UI-DESIGN-SPEC.md`、协议文档、测试与发版配置。
2. **2026-12-28 · v1.2.1 实时翻译新增 `+ 自定义` 云端通道、固定内置链路模型与 UIA/钉钉全链路防卡顿容错**：① 内置 3 链路改为固定只读模型（火山豆包升级至 `doubao-seed-2-1-lite-260915`、DeepSeek `deepseek-chat`、智谱 GLM `glm-4.5-flash`），移除模型下拉覆盖，并新增 `+ 自定义` 通道支持 HTTP/HTTPS 节点、自定义模型与可选来源绑定 DPAPI 密钥（禁用重定向，仍执行 1000 ms 防抖与出站秘密拦截）；② `poc/capture-win` 引入 `IUIAutomationCacheRequest` 缓存、窗口卡顿退避与重操作冷却（`WindowUiaHealth`）、未命中/超时 15 s 负缓存及钉钉 35 ms 隔离线程 `5 s → 15 s → 60 s` 指数退避（超时保留已有联系人）；`mvp/src/rime_pipe.rs` 为 `ForegroundInspector` 增加 100 ms COM 超时 / 150 ms 总预算 / 400 ms 瞬态冷却，`InspectOutcome::Transient` 瞬态卡顿不再清空活跃译文并放宽 `focused_control` 对 `focus = None` 容错；同步更新 `GLOSSARY.md`、`SECURITY.md`、UI 与协议文档及相关测试。
3. **2026-12-28 · v1.2.0 实时翻译新增内置官方云端链路（火山豆包 / DeepSeek / 智谱 GLM）与本机/云端独立切换**：① `translate.backend` 支持独立于主引擎在 `local`（默认）与 `cloud` 之间切换，内置火山豆包、DeepSeek、智谱 GLM 三个硬编码官方 HTTPS 链路（`deny_unknown_fields` 禁止自定义地址），分槽位 DPAPI 加密保存 `api_key` 并支持一键复用同厂商复盘密钥；② 云端模式仅在停止输入超过 1000 ms（`cloud_debounce_ms`，`1000..=5000`）后触发单段直译（禁用思考精翻），出站前经过 `contains_outbound_secret` 本机秘密拦截，HTTP 400 不支持 `thinking` 参数自动经 `CapabilityCache` 降级，`doctor` 同步检测云端明文密钥；③ 控制台「模型配置 → 远程 API」新增快捷厂商预设，「实时翻译」页新增 `本机模型 | 云端 API` 滑动分段切换；同步修复云端翻译回归测试 mock 未排空请求体导致的 RST 并更新 `GLOSSARY.md`、`SECURITY.md` 与协议文档。
