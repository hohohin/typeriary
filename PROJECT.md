# Typeriary 项目总控

> 本文件维护当前开发状态、有效工程约定、活跃缺口、领域检索入口与最近 3 条里程碑。稳定架构与数据边界见 [ARCHITECTURE.md](ARCHITECTURE.md)，更早里程碑见 [进展归档](docs/archive/progress-archive.md#归档条目)。

## 目前进展

Typeriary 当前为面向 Windows 10/11 的本地优先工作记忆桌面应用，工作区在根目录统一使用 `rust-toolchain.toml` 固定的 Rust `1.90.0`、Edition `2024` 与单一 `Cargo.lock`，包含 5 个 crate（`mvp`、`poc/capture-win`、`poc/privacy-gateway`、`poc/hud-win`、`poc/wechat-header-ocr`）。

`dev` 分支已合入的核心能力：

- **输入采集、停留追踪与小狼毫精装**：以 `rime-hybrid`（Weasel Lua + 命名管道 `\\.\pipe\typeriary-rime-v1`）为主、UIA 焦点与粘贴/语音补采及微信 4.x 仅标题栏（header-only）OCR 为辅；支持可编辑焦点独立停留计时（`focus_dwells` / `dwell_ms`，空闲 5 分钟回溯）。新增小狼毫激活态纯长按右 Alt（阈值 0–5000 ms 可调，提供手感预设与滑块实时生效）纯本地离线语音输入（模块化 `voice_input/` + `voice_asr.rs`：WinMM 内存录音 + 按需并发预热与空闲 10 分钟自动卸载的 `sherpa-onnx` SenseVoiceSmall int8 推理 + 去直流/RMS/调制抗底噪幻觉门控 + `KEYEVENTF_UNICODE` 上屏，彻底摆脱 Windows `Win+H` 与网络代理依赖），展示带淡入淡出、宽度平滑插值与最后 10 秒倒计时提醒的 Firefly 真胶囊 Voice HUD 并直连记忆/翻译链路，同时提供控制台一键安装与 `typeriary voice status|install|check` 命令。部署时默认写入 `weasel.custom.yaml` 横排候选条补丁，支持蔚来 firefly「萤光派对」单行真胶囊（`firefly_inline`）、双层拼色胶囊（`firefly_stacked`）与小狼毫默认外观三态切换及深浅色跟随；`WeaselDeployer /deploy` 超时按是否含语法模型自适应放宽（60 s / 120 s）；纠错器支持多打删键与未切分成功时的排序提权，并提供一键流式安装/条件挂载万象中文语法模型（`wanxiang-lts-zh-hans.gram` / `librime-octagram`、`POST /api/rime/install-grammar`、`typeriary rime install-grammar`）。
- **记忆存储与检索**：`memory.sqlite3` 启用 WAL、`PRAGMA secure_delete = ON` 与 FTS5 trigram 全文索引（短词自动回退）；支持分页检索（`recall_page` / `active_commits_page`）、报告编辑持久化（`compilations.edited_markdown`）、单条删除、按保留天数联动清理 `queue.sqlite3`（`created_at_ms`）与本地/显式时间范围（`CompileRange`）编译。
- **隐私脱敏与假名还原**：采集前门控密码框、`SENSITIVE_PROCESSES`、用户自定义 `blocked_processes`、提权窗口与自排除进程；编译前经过本机隐私网关，以正则/高熵规则替换为 `[SECRET]`，并使用 AES-256-GCM 加密的 `vault.sqlite3` 双向映射与还原已登记实体。
- **实时翻译与双浮窗**：Translate HUD 已模块化拆分至 `mvp/src/translate_hud/`，采用 `WS_EX_LAYERED` + SDF 抗锯齿真胶囊拼色壳体、嵌套黑曜石操作舱（`toolbar_pod`）、共享 `FadeAnim` 120 ms/100 ms `SourceConstantAlpha` 可打断淡入淡出（淡出态 `HTTRANSPARENT` 透传点击）、按需自适应定时器与 `DibSurface`/`HFONT` 缓存、单调不缩窄流式宽度与 `SPI_GETCLIENTAREAANIMATION` 门控 cubic ease-out 过渡、多屏 DPI 归一化拖动、`WS_EX_LAYERED` SDF 暂停菜单、本地 Ollama 两阶段快翻/思考精翻与 `WM_THEME_REFRESH` 实时热切换；Recall HUD（`Alt+Shift+Space`）直连 SQLite FTS5 全量历史检索、48 DIP 双行抗锯齿胶囊行、120 ms 淡入动效、主题热切换与隐私锁锁定态横幅（按 Enter 唤起控制台解锁）；双浮窗共用 `typeriary_poc_hud_win::win_clipboard::ClipboardSwap`（3 项剪贴板隐私标记 + 500 ms 所有者校验异步还原）。
- **桌面控制面与开箱体验**：WebView2 控制台内置单一事实来源可扩展主题引擎（`theme.rs`，`render_all_themes_css()` 服务端统一注入零首屏闪烁，支持内置 3 套主题与 `<data_dir>/themes/*.json` 外部主题包），实现控制台、WebView2 背景色、直接 `DwmSetWindowAttribute` 标题栏、按任务栏实时 DPI 缩放的托盘图标、`/favicon.ico?theme=` 与双浮窗零重启热更替；主窗口支持 `460×500` 最小尺寸、`window_bounds` 工作区钳位持久化、`WM_APP` 二次启动唤起及 `uxtheme` 深色动态右键托盘菜单（左键前台显隐切换、快捷锁定与暂停/恢复翻译）。回环 HTTP 严格校验 `Host`/令牌、分离慢接口并发配额、缓存 Ollama 探测，并落实完整隐私锁 423 门控与锁定态 `/api/config` 白名单；控制台按 `记忆库 → 实时翻译 | 模型配置 → 输入法与采集 → 系统与安全` 编排，统一即点即存与显式保存语义、支持报告编辑持久化、防抖分页检索、主题化确认弹窗、全中文化健康自检与隐私审计 Diff 及 `onboarding_dismissed` 配置持久化。
- **Agent / CLI 接口**：提供 `doctor`、`rime`、`vault`、`config`、`memory`、`recall`、`compile` 等 `--json` 子命令及 `typeriary mcp` stdio 服务。

## 关键约定

- **隐私与安全边界**：密码框、黑名单进程、高完整性窗口与自排除进程的输入必须丢弃；远端编译必经本机隐私网关；凭据、`vault.key`、`api_key` 与隐私锁口令校验材料严禁写入日志、错误、HTTP 或 MCP 诊断返回。详情见 [SECURITY.md](SECURITY.md)。
- **协议与数据结构同步**：更改 Rime 管道帧格式、SQLite DDL、适配器 Schema 或桌面回环 HTTP 路由时，必须同步更新 `docs/protocols/` 对应协议文档。
- **双 UI 栈与体验规范**：桌面界面同时包含 WebView2 控制台（[gui.html](mvp/src/gui.html)）与 Win32 原生浮窗/托盘（[translate_hud/](mvp/src/translate_hud/mod.rs)、[win_hud.rs](poc/hud-win/src/win_hud.rs)）；设计、修改或审查前先读 [UI 设计与验收](docs/UI-DESIGN-SPEC.md)。
- **单一事实来源（SSOT）**：稳定系统边界维护在 [ARCHITECTURE.md](ARCHITECTURE.md)；动态状态、约定、缺口与最近 3 条里程碑维护在本文件；纯领域定义与 `_Avoid:_` 维护在 [GLOSSARY.md](GLOSSARY.md)；跨模块公共入口维护在 [公共复用入口速查](docs/REUSE-INDEX.md)；被挤出的历史里程碑移入 [进展归档](docs/archive/progress-archive.md#归档条目)。
- **Windows 打包与发版**：标签工作流 [release.yml](.github/workflows/release.yml) 校验 Tag 与工作区版本一致后，构建并发布 `typeriary-windows-x86_64.zip`（含 `typeriary.exe`、`typeriary-gui.exe`、`README.md`、`LICENSE`、`skills/typeriary/SKILL.md`）、`packaging/install.ps1` 及 `SHA256SUMS.txt`；本机安装与卸载脚本见 [install.ps1](packaging/install.ps1)。

## 活跃缺口

- `README.md` 后续可按需补充真实运行态控制台与双浮窗截图/动图。
- 记忆库隐私锁目前作用于桌面回环 HTTP 会话与嵌入式 Recall HUD，独立 CLI 与 stdio MCP 路径仍直接读取本机数据目录，后续按需评估是否纳入统一锁边界。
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
| 安装诊断、Rime 部署与 Agent/MCP 操作 | [skills/typeriary/SKILL.md](skills/typeriary/SKILL.md) |
| Windows 安装脚本、CI 与 Tag 发版 | [packaging/install.ps1](packaging/install.ps1) · [.github/workflows/ci.yml](.github/workflows/ci.yml) · [.github/workflows/release.yml](.github/workflows/release.yml) |
| 历史里程碑与早期方案归档 | [docs/archive/progress-archive.md](docs/archive/progress-archive.md#归档条目) · [docs/archive/legacy-design-v0.1.md](docs/archive/legacy-design-v0.1.md) |

## 最近里程碑

1. **2026-12-24 · v0.10.1 语音输入模块化与双浮窗丝滑动效精修**：① 在 `mvp/src/translate_hud/{mod,surface,tests}.rs` 提炼共享 `FadeAnim`（120 ms 淡入 / 100 ms 淡出 cubic ease-out，`SPI_GETCLIENTAREAANIMATION` 门控）、`DibSurface::commit_layered_alpha` 与 `SurfaceCache::current`，为 Translate HUD 落地可打断淡入淡出（淡出期即时清空 `panel.view` 并返回 `HTTRANSPARENT` 透传点击）；② 将原 `mvp/src/voice_input.rs` 拆分为 `mvp/src/voice_input/{mod,state,hook,hud,worker}.rs`，实现右 Alt 激活即并发预热 ONNX 模型、空闲 10 分钟自动卸载（`LocalAsrEngine::is_loaded()`）、60 s 录音上限最后 10 s 倒计时提醒、140 ms `VoiceWidthAnim` 宽度平滑过渡（模板锁宽）及共享 `FadeAnim` 显隐，并在 `mvp/src/voice_asr.rs` 新增去直流 + 20 ms 分帧 RMS/峰值与调制比门控（`audio_has_speech`）阻断静音/底噪幻觉；③ 在 `mvp/src/gui.html` 将 `#voice-hold-wrap` 升级为 `0 / 200 / 350 / 600 ms` 手感预设胶囊 + `0–1500 ms` 滑块 + `0–5000 ms` 精细输入，并在 `mvp/src/rime_setup.rs` 按是否加载 `wanxiang-lts-zh-hans.gram` 将 `WeaselDeployer /deploy` 超时自适应放宽为 60 s / 120 s（收敛上期 30 s 超时缺口）；同步更新版本至 `0.10.1`、`CHANGELOG.md`、`README.md`、`skills/typeriary/SKILL.md`、`docs/UI-DESIGN-SPEC.md` 与 `docs/REUSE-INDEX.md`。
2. **2026-12-22 · 全链路卡顿与随时间退化根因治理及热路径重构**：根因定位为四类叠加退化——① `gui.html` 中 `setRimeThemeMode` 误粘语音监听器绑定导致每 4.5s 泄漏 3 个监听器/闭包，且托盘隐藏未调 `view.set_visible(false)` 使 WebView2 24/7 空转轮询；② `WH_KEYBOARD_LL` 全局钩子常驻且与 30Hz Voice HUD 定时器/`Mutex<GuiConfig>`/磁盘读盘共线程，`Voice worker` COM STA 线程阻塞于 ONNX 推理，`WindowsSensor` 每 100ms 无缓存发起 100–400 次跨进程 UIA COM RPC，以及全桌面 `EnumWindows()` 随窗口数膨胀；③ `ContextReranker` 每 120ms 冷开 SQLite 扫描且 `bg_terms.is_empty()` 导致空命中每键死循环重扫，`memory.sqlite3` 缺覆盖/部分索引且永不 checkpoint 导致 WAL 膨胀，`typeriary_corrector.lua` 在未输完音节/整句时同步放大至最多 8× translator 查询；④ 空草稿 `Enter` 触发跨进程 UIA 死锁（必卡 80ms）、`receive_ordered` 同步回车无条件等 12ms、翻译无连接池与取消后 Ollama 推理堆积、`gui_server` 持 `privacy_lock` 互斥锁阻塞托盘且 Ollama 缓存 TTL（3s）短于轮询（4.5s）。处理：全链路实施硬实时热路径隔离与零泄漏重构——消除空草稿回车死锁与 12ms 等待、扩展管道 worker 至 8 并为 `ForegroundInspector` 增加同焦点/PID 缓存、`ContextReranker` 改 `RwLock` 预渲染快照与常驻连接并修复空命中循环、`typeriary_corrector.lua` 补齐音节前缀表/长句短路/32 项缓存、`typeriary_context.lua` 修 `os.clock()` 24.85 天溢出、`typeriary_capture*.lua` 前置 `key:release()` 并提升闭包；拆分独立极简 `"Voice key hook"`（关闭时卸载钩子）与非 COM `"Voice ASR"` 线程、Voice HUD 按需停表并复用 `SurfaceCache`/`FontCache`/内存 `ThemeRegistry`；`win_sensor` 落地栈缓冲 + 2s PID 缓存 + `CompareElements` 同焦点快路径（保留 `is_password` 与 `scope_pattern`）+ `GetLastInputInfo` 空闲退避，`CommitEngine` 未变文本零分配短路，微信 OCR 去重 4× 顶栏扫描并显式 `Close()` WinRT 位图；`memory.sqlite3` 补齐 7 个覆盖/部分索引与 16 MiB `journal_size_limit`、后台周期性 `PASSIVE` WAL checkpoint 与过期清理、Recall HUD 复用连接并做 40ms 防抖与 `RowDib`/高对比缓存；`placement.rs` 以 `FindWindowExW("Weasel")` 替代 `EnumWindows()`、翻译复用 `/api/ps` 连接池并加 150ms 本地 Ollama 取消收敛与退出取消 `action_agent`、Translate HUD 合并 `WM_DRAFT_CHANGED`/节流 Thinking 脉冲至 ~90ms/修复 `PauseMenu::at_button` `ReleaseDC` 顺序并改用内存 `ThemeRegistry`；清除 `gui.html` 重复监听泄漏并联动 `view.set_visible(false/true)` 托盘停表，`gui_server` 改 `RwLock` + 慢网络路由不持锁 + 常驻 `read_store` + 20s singleflight Ollama 缓存与 10s Rime/Voice 缓存 + 8/4 固定线程池；同步更新 `docs/protocols/storage-schema.md`。验证：`cargo clippy --workspace --all-targets -- -D warnings` 0 警告，`479/479` 全工作区测试通过，完成 release 本机安装与 `WeaselDeployer /deploy` 重载验证（剩余缺口：方案数多且含 384 MB 语法模型时 `typeriary rime deploy` 内置 30s 等待可能超时，后续可适当放宽超时阈值）。
3. **2026-12-20 · 全仓代码审计整改、架构减负与全端 UI/UX 升级**：完成五阶段全量加固与体验跃迁：① 隐私网关、存储、编译与 CLI/MCP 加固——`scrubber` 保护已有占位符并豁免版本号文件名，假名规则补齐大小写无关与词边界及读路径快路径，自定义提示词必经网关与脱敏，修正 Windows DST 午夜边界，拆分 `mvp/src/keystore.rs`，新增 FTS5 分页检索（`recall_page`/`active_commits_page`/`search_hud_memories`）、`compilations.edited_markdown` 持久化与 `queue.sqlite3`（`created_at_ms`）联动清理，对齐 MCP 默认 `register_peers=false` 与保留天数约束；② 采集、Rime、翻译、OCR 与打包修复——工作区统一 `windows 0.62.2`，钉钉 UIA 标题抓取隔离至 50 ms 超时线程并导出 Win32 辅助复用，`FocusDwellTracker` 修正睡眠唤醒时长虚增，抽离 Rime Lua/粤语词表至 `mvp/assets/rime/`、补齐 `ascii_mode` 采集盲区与萤光主题可逆备份覆盖 `WeaselSetup.exe` 样式，微信 OCR 增加顶层窗口遮挡防护，Ollama 安装器增加代理、读/总超时与 `WinVerifyTrust` Authenticode 验签，`install.ps1` 补齐进程优雅停止与卸载清理，CI/Release 纳入 `clippy -D warnings` 与 Tag 版本校验；③ 共享剪贴板与双原生浮窗——`win_clipboard::ClipboardSwap` 容忍 OLE/私有/0 字节格式并落实 3 项剪贴板隐私标记与 500 ms 所有者校验异步还原（消除重复实现），Recall HUD 消除 `Panel` 别名 UB、改用 `GetDpiForMonitor` 与直接 `DwmSetWindowAttribute`、接入 FTS5 全量检索并升级为 48 DIP 双行抗锯齿胶囊与锁定态横幅，Translate HUD 拆分为 `mvp/src/translate_hud/` 模块并落地按需停表、`DibSurface`/`HFONT` 缓存、同代单调宽度、cubic ease-out 动效、多屏 DPI 比例拖动与 SDF 暂停菜单；④ 控制面与托盘壳——封堵 423 隐私锁门控与锁定态 `/api/config` 严格白名单，强制 `Host` 校验并拆分慢/快并发池，新增 `/api/compilations/edit`、`/api/recall?paginated=1` 与 `GET /` 服务端首屏主题/标签注入，修复托盘安装竞态、主窗口最小尺寸降至 `460×500` 并持久化钳位坐标，升级 `uxtheme` 深色动态托盘菜单与实时任务栏 DPI 图标；⑤ 主题引擎与控制台——`ThemeRegistry::render_all_themes_css()` 与 `--mark-*` 成为单一主题源，移除 `gui.html` 手抄主题 CSS，重排导航、统一即点即存/显式保存语义、持久化报告编辑、全中文化健康自检与隐私 Diff、加入防抖分页检索、主题化 `<dialog id="confirm-dialog">`、后台停轮询及 `onboarding_dismissed` 持久化（`cargo clippy --workspace --all-targets -- -D warnings` 0 警告，`440/440` 全工作区测试通过）。
