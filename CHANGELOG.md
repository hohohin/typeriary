# Changelog

## v1.2.5 — 2026-12-29

- **修复直角引号 `「」`、间隔号 `·` 及嵌套符号无法打出的问题**：保持 `[` 直出 `【】` 并自动居中，将中文模式下的 `Shift+[` / `Shift+]`（`{` / `}`）映射为直出直角引号 **`「` / `」`**（开启自动成对时自动补全为 `「|」`）；支持在空的 `「|」` 或 `《|》` 中心**紧接着再按一次同键**（`{` 或 `<`）自动原子替换为双直角引号 **`『|』`** 或单书名号 **`〈|〉`** 并保持光标居中（若期间移动光标或点击鼠标则安全退化为插入外层标点，绝不误删文字）；将中文空闲态下的反引号 `` ` `` 映射为中文间隔号 **`·`**（组词态仍保留雾凇部件拆字辅码，英文模式仍为 `` ` ``）。
- **新增自然拼音常用符号词表（`typeriary_symbols.txt`）**：在保持 `* / % $` 单键直出不弹候选框的前提下，为全拼方案自动挂载轻量只读符号表 `table_translator@typeriary_symbols`（权重紧随原中文词之后，不抢占常规打字首选），支持输入自然拼音直接选出 `yinhao` / `zjyh`（`「」` `『』`）、`kuohao` / `liujiaokuohao`（`〔〕` `〖〗`）、`shuminghao`（`《》` `〈〉`）、`jiangehao`（`·`）、`sheshidu` / `ssd`（`℃`）、`dushu`（`°`）、`chenghao`（`×`）、`chuhao`（`÷`）、`zhengfu`（`±`）、`qianfenhao`（`‰`）、`ouyuan`（`€`）、`jiantou`（`→ ← ↑ ↓ ↔`）等符号。

## v1.2.4 — 2026-12-29

- **修复中文模式下输入含大写英文后按数字无法选词（数字直接上屏）**：雾凇拼音（`rime_ice`、`melt_eng` 及雾凇 `double_pinyin*`）在 `speller/alphabet` 中原生接管 `A-Z`，但因未覆盖用户全局 `default.yaml` 而继承了小狼毫默认 `recognizer/patterns/uppercase`（`[A-Z][-_+.'0-9A-Za-z]*$`），导致 `recognizer` 先于 `selector` 将数字 `1`–`9` 吞入内嵌预编辑。现新增按方案字母表精准判定（`schema_speller_handles_uppercase` + `patch_schema_uppercase_yaml`），对 `speller/alphabet` 含 `A-Z` 且不含 `0-9` 的方案自动写入 `"recognizer/patterns/uppercase": ""` 补丁（保留原生 `luna_pinyin` 与 `t9` 行为及手工覆盖），并在启动后台采集时通过 `plugin_needs_sync` 自动同步存量插件差异。
- **修复控制台 `Cannot access 'busy' before initialization` 导致状态与记忆面板停止刷新的问题**：调整 [mvp/src/gui.html](mvp/src/gui.html) `renderRime()` 中 `const busy` 的初始化顺序，为 `refreshState()` 各独立渲染区块补齐 `runSection` 异常隔离（避免单卡渲染错误阻断采集状态灯、记忆列表与软件更新面板），并在 `gui_server_tests.rs` 新增覆盖全部顶层 JS 函数的 `const`/`let` 暂时性死区（TDZ）静态回归测试。
- **根治小狼毫跨版本切换引发的 `IPC exception`（`boost::archive::archive_exception: input stream error`）弹窗**：移除 [packaging/typeriary.iss](packaging/typeriary.iss) 更新期后台静默热替换小狼毫的步骤，避免在活跃 Windows 会话中造成已打开进程内存驻留旧版 `weasel.dll` 与新版 `WeaselServer.exe` 的 `Boost.Serialization` IPC 冲突；新增 `WeaselIpcHealth` 实时检测（核验 `System32\weasel.dll` 磁盘一致性及当前会话进程是否仍映射 `.old` 或 `SizeOfImage` 错配的旧版 `weasel.dll`），在控制台顶栏、`输入法与采集` 及 `doctor` 明确提示并提供带保存确认的一键**「注销 Windows 以生效」**入口（`POST /api/rime/signout-windows`）。

## v1.2.3 — 2026-12-29

- **修复应用内更新在 GitHub TLS 抖动下极易失败并统一全链路抗抖动下载器**：新增共享模块 [mvp/src/download.rs](mvp/src/download.rs)，统一应用内自动更新（[updater.rs](mvp/src/updater.rs)）、小狼毫 `0.17.4` 兜底/万象语法模型/雾凇 ZIP（[rime_setup.rs](mvp/src/rime_setup.rs)）、本地 `llama-server` 与 GGUF 权重（[local_llm/install.rs](mvp/src/local_llm/install.rs)）及离线语音模型/运行时（[voice_asr.rs](mvp/src/voice_asr.rs)）的下载管线。逐跳校验代理、HTTPS 防降级与域名白名单，对 TLS 握手重置、连接超时与 `408/429/5xx` 自动退避重试（支持取消即时响应），增设 25 s 单次读取超时防半开连接假死，并落地 RFC 9110 `Range`/`If-Range` 断点续传与增量 SHA-256（支持服务端退回 `200` 或 `416` 安全重置）；自动更新同时优先直接采用 `api.github.com` 返回的 `assets[].digest`（省去 `SHA256SUMS.txt` 的 2 次额外 TLS 握手，缺失时自动回退），并将吞掉的底层错误链转为可读中文诊断（自动剥离 URL 签名查询参数）。

## v1.2.2 — 2026-12-29

- **钉钉全链路零 UIA 隔离与全局组词态物理暂停 UIA**：根治其他用户在钉钉 Windows 客户端（Qt5 `QWindowsUia` + CEF）中出现的卡死与闪退问题。`poc/capture-win`（`privacy.rs` / `win_sensor.rs` / `adapter.rs` / `adapters.example.json`）、`mvp/src/rime_pipe.rs` 与 `poc/hud-win/src/win_anchor.rs` 对 `DingTalk.exe` / `DingTalkLauncher.exe` 全面启用零 UIA 模式（彻底移除 `capture-win-dingtalk-uia` 树遍历与钉钉 `title_bar_paths`，不激活 Qt 无障碍桥接），改用纯 Win32 进程/完整性/登录锁屏标题/`ES_PASSWORD` 门控与盲打翻译；同时新增 `UiaPauseGate` 在任意应用 Rime/Weasel 组词态物理暂停该前台窗口的跨进程 UIA 轮询（15 s 安全超时上限，切窗即放行），彻底消除 TSF × UIA 重入。
- **锁定小狼毫 `0.17.4` 稳定版与更新自动静默切回（修复候选框半截渲染）**：根治小狼毫 `0.18.0`（2026-12-18 发布）在多屏/高 DPI 缩放下对 `SystemAware` 宿主窗口（如钉钉）导致的 DirectComposition 候选框半截裁切与偶发卡死回归。一键安装与补齐小狼毫锁定 `--version 0.17.4` 并支持官方 GitHub Release SHA-256 校验安装包兜底；Typeriary 安装包更新（`typeriary.iss`）自动执行 `typeriary rime repair-weasel --no-deploy`，仅在检测到 `0.18.0` 时通过单次 UAC 静默替换为 `0.17.4` 并重新部署（保留 `%APPDATA%\Rime` 全部词库与配置，非 `0.18.0` 零耗时跳过）；若更新期离线或取消授权，控制台与 `doctor` 保留极简「切回 0.17.4」兜底入口（`POST /api/rime/switch-weasel`）。

## v1.2.1 — 2026-12-28

- **实时翻译云端链路升级与 `+ 自定义` 通道**：内置 3 链路（火山豆包 / DeepSeek / 智谱 GLM）改为固定只读模型（火山豆包升级至 `doubao-seed-2-1-lite-260915`、DeepSeek `deepseek-chat`、智谱 GLM `glm-4.5-flash`），移除内置链路模型下拉覆盖；新增 `+ 自定义` 通道支持 HTTP/HTTPS 节点地址、自定义模型与可选来源绑定 DPAPI 密钥（禁用重定向），同样仅在停止输入满 1000 ms 后执行单段直译并在出站前执行本机秘密拦截。
- **UIA 卡顿防护、钉钉会话采集隔离与实时翻译瞬态容错**：`poc/capture-win`（`win_sensor.rs` / `adapter.rs`）引入 `IUIAutomationCacheRequest` 缓存读取、窗口级卡顿退避与重操作冷却（`WindowUiaHealth`）、未命中/超时 15 s 负缓存（`CONTEXT_MISS_TTL` / `CONTEXT_TIMEOUT_TTL`），并将钉钉独立 UIA 线程预算收敛至 35 ms、增加 `5 s → 15 s → 60 s` 指数退避（超时保留已有联系人）；`mvp/src/rime_pipe.rs` 为 `ForegroundInspector` 增加 100 ms COM 超时、150 ms 总预算与 400 ms 瞬态冷却，`InspectOutcome::Transient` 瞬态卡顿不再清空活跃译文，同时放宽 `focused_control` 对 `focus = None` 的容错并支持跨进程嵌套控件校验。

## v1.2.0 — 2026-12-28

- **实时翻译新增内置官方云端链路（火山豆包 / DeepSeek / 智谱 GLM）**：`translate.backend` 支持独立于主引擎在 `local`（默认）与 `cloud` 之间切换。内置 3 个官方 HTTPS 域名硬编码链路（`deny_unknown_fields` 禁止写入任意自定义云端地址），各槽位独立存储模型与 DPAPI 加密 `api_key`，支持一键复用同厂商复盘密钥且明文绝不回传前端。
- **云端单段直译、防抖与本机秘密拦截**：云端翻译仅在停止输入超过 1000 ms（`cloud_debounce_ms`，范围 `1000..=5000`）后触发单段直译（禁用思考精翻），出站前经过本机 `contains_outbound_secret` 拦截（命中凭据/私钥直接阻断并提示，不发送请求）；遇 HTTP 400 不支持 `thinking` 参数自动经 `CapabilityCache` 降级重试；`doctor` 同步检测云端槽位明文密钥残留。
- **控制台交互升级**：「模型配置 → 远程 API」新增快捷厂商预设，「实时翻译」页顶部新增 `本机模型 | 云端 API` 滑动分段切换，并按模式动态显隐参数控件与云端状态提示（修复 `cloud_translate_loop_waits_full_1000ms_and_blocks_secret_without_hitting_server` mock 服务未排空请求体导致的偶发/必现 RST）。

## v1.1.1 — 2026-12-28

- **修复实时翻译点击发送/回车发送译文在全应用静默失败的问题**：根因是发送前调用 `RimeContextSources::set_injecting(true)` 会清空 `focused_control`，同时 `publish_uia_scope()` 在注入期间跳过控件更新且 `daemon.rs` 误调 `publish_uia_non_editable()`，导致 `draft_focus_valid()` 在执行 `Ctrl+A` / `Ctrl+V` / `Enter` 前误判「输入焦点已改变」并让悬浮条静默消失。现改为注入期间仅抑制文本/范围缓冲，继续保持并跟踪最新 `focused_control`（防乱序时间戳覆盖），确保同控件正常发送、真实切焦仍立即中止；新增 2 项回归测试（[rime_pipe.rs](mvp/src/rime_pipe.rs)、[translate_hud/tests.rs](mvp/src/translate_hud/tests.rs)）。

## v1.1.0 — 2026-12-28

- **「软件更新」侧栏标签页与 GitHub Release 自动更新引擎**：新增 [mvp/src/updater.rs](mvp/src/updater.rs) 与控制台独立第 6 个侧栏标签页 **`软件更新`**（有新版本或下载就绪时侧栏显示微光圆点 `#update-nav-dot`）。自动检测官方 GitHub Release（`hohohin/typeriary`，启动 15 秒后及每 6 小时周期检测，使用 `ETag` `304` 节省配额并在 `403`/`429` 限流时自动回退解析 `/releases/latest` 的 `302` 跳转），严格校验 HTTPS、域名白名单与重定向目标；后台静默流式下载 `Typeriary-Setup-<ver>-x64.exe` 至 `<data_dir>/updates/`，下载完成及启动安装前双重比对 `SHA256SUMS.txt` 校验和，支持持久化断点恢复与重启自动清理过期旧安装包。**下载就绪后绝不自动安装或退出时偷装**，仅在用户主动点击「立即重启更新」时执行（并检测活跃复盘/模型/输入法/语音任务提供 `409` 确认门禁）；`config.json` 新增 `update.{auto_check, auto_download}`（均默认 `true`，不受隐私锁锁定拦截）。
- **安装包静默清理旧版残留（保留全部历史与模型）**：新增 [packaging/legacy-cleanup.ps1](packaging/legacy-cleanup.ps1) 并接入 [packaging/typeriary.iss](packaging/typeriary.iss)。安装前按运行中进程、`Run\Typeriary` 自启项、用户 `PATH`、开始菜单/桌面快捷方式及历史默认目录 `%LOCALAPPDATA%\Typeriary\bin` 精准定位散落的旧绿色版/未安装版程序，静默清理旧 `typeriary.exe` / `typeriary-gui.exe` 及 `*.bak/*.tmp` 并剔除失效 `PATH` 项（自动排除开发 `target\` 目录及源码树，且绝不触碰 `%USERPROFILE%\.typeriary` 全部历史记忆、隐私词表、语音模型与自定义 `builtin.llm_root` 本地模型）；安装后自动接管并重写旧 `Run\Typeriary` 开机自启路径（保留额外参数）与旧桌面快捷方式，避免重启或误点拉起旧版；同时补齐静默更新重拉参数 `/AUTORELAUNCH=1`，确保应用内点击更新后无缝重启回新版。

## v1.0.0 — 2026-12-28

- **Windows 一键安装包与可复现发版流水线**：新增 Inno Setup 6 安装脚本（[packaging/typeriary.iss](packaging/typeriary.iss)）与一键打包脚本（[packaging/build-installer.ps1](packaging/build-installer.ps1)），生成免管理员权限、自动结束旧进程与受管 `llama-server.exe`、支持 WebView2 引导/桌面快捷方式/用户 `PATH`/卸载保留数据的 `Typeriary-Setup-1.0.0-x64.exe`；`mvp/build.rs` 同步导出多分辨率 `typeriary.ico`；GitHub Release 工作流同步发布 `.exe` 安装器、`.zip` 便携包、`install.ps1` 与 `SHA256SUMS.txt`。
- **老版本 `config.json` v1 → v2 启动静默安全迁移**：修复从 v0.10.x 升级时启动报错 `translate.provider_mode has been removed`。`GuiConfig::load_and_migrate` 在跨进程互斥锁下静默将旧配置原子升级至 v2——无条件丢弃所有已移除 `translate.*` 远程字段（保证翻译绝不走旧远程 API），保留隐私锁、主题、黑名单、输入法/语音偏好与翻译开关；旧 `local_model` 映射至 `builtin.preset`，有效 HTTPS `custom_api` 复盘配置迁入 `remote_api`（绑定 `api_key_origin` 并经 DPAPI 保护），其余无效/非 HTTPS 端点回落至 `builtin_local`。API 写入与显式 v2 文件仍严格拒绝已移除字段（HTTP `400`），`GuiConfig::load` 保持只读。
- **「智能体透视」流式实时轨迹与 `analysis_think` 修复**：`记忆库 → 复盘` 新增三态滑块（`预览 | 编辑 | 智能体透视`）与宽屏 `<dialog id="trace-dialog">`，基于 SSE `text/event-stream` 实时回显输入指令、思考过程与原始输出，高亮 `[P1]` / `[PROJ_1]` / `[SECRET]` 占位符胶囊并支持本机解锁态对照真实名称（`[SECRET]` 永不还原）；修复 `config.analysis_think` 未下发至本机后端的缺陷，轨迹仅存当次运行内存（FIFO 16 条，受隐私锁 `423` 门控与删改擦除）。
- **修复 `Windows UIA capture stopped: 0x80004005`**：新增 `UiaInitError`（标注具体失败阶段）、`UIA_INIT_LOCK` 串行重试退避（100/200/400/800 ms）与辅助 UIA 线程按需懒初始化（确保 COM 接口先于 `Apartment` 释放），并在 `daemon::capture_uia` 增加 5 档退避自愈重连循环（1/2/4/8/15 s），不再因瞬时 `E_FAIL` 致命退出。
- **新手开箱与中文打字体验升级**：新增一键配齐输入法流程（`POST /api/rime/setup-all`、`typeriary rime setup-all [--no-grammar]`），自动跳过已装项，默认勾选可选万象语法模型（~366 MB，弱网下载失败写 `warning` 并保底先完成雾凇与插件部署）；新增默认开启的「锁定半角模式」（防误触 `Shift+空格` 变成全角宽字符 `１２３ａｂｃ`）与「中文闭合标点自动成对居中」（`【】`、`“”`、`‘’`、`（）`、`《》` 自动成对并发送 `VK_LEFT` 光标居中，`RimeComposerEngine` 升级光标感知合成避免 UIA 尾拼错位）；全面重构 `输入法与采集` 页面为顶部 Hero 单主路径 + 折叠进阶调优/诊断日志的渐进式新手布局。

## v0.11.0 — 2026-12-25

- **统一 `/v1` 推理架构与零 Ollama 内置引擎（RFC-001）**：彻底移除旧版 Ollama 集成（`ollama.rs`）与独立远程翻译 API；全面升级至 OpenAI 兼容 `/v1` 协议与 `config.json` v2（支持并发修订合并与 `409` 冲突保护、`routing_revision`）。内置按需托管 `llama-server b13368`（支持 CUDA 13.5 / CUDA 12.4 / Vulkan / CPU 自动推荐与兼容回退、Named Job Object 生命周期、DPAPI 保护临时 `LLAMA_API_KEY`、按空闲时长自动休眠），内置 `qwen3.5-9b` / `qwen3.5-4b` 预设与 `typeriary llm`（`status|install|import|discover|unload`）本地 GGUF 离线导入；新增目标隔离队列 `queue-v2.sqlite3` 与旧队列隔离。
- **本机引擎（Strata）真实连通校验与原生低思考精翻**：重构外部本机 `/v1` 发现与连接体验——过滤非大模型本地端口（校验 `/v1/models` 与服务特征），支持 Strata `0.1.93` `/v1/status` 实时载入态/并发态与请求记录策略解析；移除独立「测试连接」按钮，将真实 1-token `POST /v1/chat/completions` 推理验证、严格模型核对及未加载显存唤醒确认弹窗（`requires_wake_confirm` / `allow_wake`）合入「连接并启用」。实时翻译精翻阶段针对 Strata 自动启用低思考推理（`reasoning_effort: "low"`，`max_tokens: 1024`），遇不支持服务端自动降级为 `<notes>`/`<translation>` 结构化路径。
- **分层复盘、每日自动复盘与运行态智能体轨迹**：模块化重构 `compile/`，落地脱敏后上下文 `TokenBudget` 校验与超限范围建议、长范围分层摘要（含覆盖缺口标注与本地证据回查）、跨进程 `compile-lease.json` 复盘租约互斥，以及默认关闭的 `DailyReviewScheduler`（支持 4 种目标策略、按日去重、隐私锁锁定态后台执行与手动补做）。新增纯内存 `CompileAgentTrace` / `TraceObserver`（FIFO 上限 16 条，不落盘、不含 `[SECRET]`、删改记忆或遗忘词条时同步擦除），支持在控制台回查复盘多步脱敏输入、思考过程与耗时。
- **实时翻译热路径提速、稳定性修复与四层草稿防污染**：消除翻译悬浮条出现滞后（脱离锁持有、120 ms 复盘租约快缓存、5 s 网卡缓存与 15 s 策略缓存）；修复微信延迟 OCR 接管、只读/不可达 UIA 误触发清空与瞬时 `hwndFocus == 0` 导致悬浮条无故消失的 3 处竞态；落地四层输入草稿防污染机制——Rime Lua 新增 `Alt+S`/`Ctrl+Enter`（`clear`）及 `Delete`/`Ctrl+Z`/`Ctrl+Y`/非全选 `Ctrl+X`/方向与行首尾键（`resync`），终态全窗口清理（`clear_window` 绝不转入挂起态），禁止盲打模式复活旧挂起草稿并加宿主鼠标点击重置，以及沉降后 UIA 真值持续纠偏。

## v0.10.1 — 2026-12-24

- **原生双浮窗平滑显隐与共享动效原语**：提炼共享 `FadeAnim`（120 ms 淡入 / 100 ms 淡出 cubic ease-out，遵循 `SPI_GETCLIENTAREAANIMATION` 减少动态效果开关）及 `DibSurface::commit_layered_alpha` / `SurfaceCache::current` 复用原语；Translate HUD 落地可打断淡入淡出（淡出期即时清空视图并返回 `HTTRANSPARENT` 透传点击，避免误触残留）。
- **语音输入模块化、抗底噪幻觉与按需热生命周期**：将 `voice_input` 拆分为 `mod / state / hook / hud / worker` 模块；右 Alt 激活瞬间并发预热 ONNX 模型，空闲满 10 分钟自动卸载释放内存；新增去直流 + 20 ms 分帧 RMS/峰值与调制比门控（`audio_has_speech`）阻断静音/底噪触发的 ASR 幻觉文本；Voice HUD 同步接入 `FadeAnim` 淡入淡出、140 ms `VoiceWidthAnim` 宽度平滑插值（模板锁宽避免跳动）及 60 秒上限最后 10 秒倒计时提醒。
- **语音长按手感控件与小狼毫自适应部署超时**：控制台语音长按阈值升级为手感预设胶囊（`0 / 200 / 350 / 600 ms`）+ `0–1500 ms` 快捷滑块 + `0–5000 ms` 精细数值输入；`WeaselDeployer /deploy` 超时从固定值调整为按是否加载 `wanxiang-lts-zh-hans.gram` 语法模型自适应放宽（基础 60 s / 含语法模型 120 s）。

## v0.10.0 — 2026-12-23

- **纯本地离线语音输入（右 Alt 长按）与 Voice HUD**：新增小狼毫激活且非组词态下的纯本地离线语音输入（`sherpa-onnx` + SenseVoiceSmall int8，WinMM 内存录音、解码后清零、不依赖 Windows `Win+H` 或网络代理），仅响应右 Alt 并避开左 Alt 快捷键误触与组合键，长按阈值放宽为 `0–5000 ms`（支持 `Enter` 提交并实时热同步），配备不抢焦点 Firefly 真胶囊 Voice HUD 与控制台一键安装及 `typeriary voice status|install|check` 命令。
- **全链路卡顿、泄漏与热路径重构**：分离独立 `Voice key hook` 与非 COM `Voice ASR` 线程；清除控制台重复监听器泄漏并联动托盘隐藏停表；`win_sensor` 与 `ForegroundInspector` 增加同焦点缓存与空闲退避；`ContextReranker` 改为预渲染快照与常驻连接；`memory.sqlite3` 补齐 7 个覆盖/部分索引、16 MiB `journal_size_limit` 与周期性 `PASSIVE` WAL checkpoint；消除空草稿回车死锁与 12 ms 等待，优化翻译连接池与取消收敛，并将 `gui_server` 改为 `RwLock` 与分池并发。
- **可扩展主题引擎与全端视觉升级**：新增单一事实来源 `ThemeRegistry`（内置 3 套主题并支持 `<data_dir>/themes/*.json` 外部主题包），实现控制台、DWM 标题栏、实时 DPI 托盘图标、`/favicon.ico` 与双原生浮窗零重启热更替；Translate HUD 模块化拆分并优化微信 4.x 左侧停靠避让打字区、空框/失焦清空与目标语言门控；Recall HUD 直连 FTS5 全量检索并升级 48 DIP 双行抗锯齿胶囊。
- **全仓审计加固与协议完善**：补齐隐私锁 `423` 门控与锁定态 `/api/config` 白名单、强制 `Host` 校验、报告编辑持久化（`compilations.edited_markdown`）、FTS5 分页检索、共享 `ClipboardSwap`（3 项隐私标记 + 500 ms 所有者校验还原）、`install.ps1` 优雅停止与卸载清理及 `clippy -D warnings` CI 门禁。

## v0.9.9 — 2026-12-14

- **优先级翻译读取范围、划词复制与占位提醒过滤**：实时翻译读取范围改为按「选中范围 > 当前逻辑行」优先级解析；支持只读窗口/长文档划词直接复制译文，可编辑选区提供「发选区 / 发全文」分裂按钮（复用译文缓存零重翻）；过滤 UIA 占位提示文本，避免误入记忆库与翻译。
- **数字标点直出修复**：直出标点模式自动配置 `punctuator/digit_separators: ".:"` 与 `punctuator/digit_separator_action: commit`，输入数字后再接 `.` 或 `:` 直接上屏，不再弹出候选框。
- **纯本地语境候选重排、粤语混打与切英文原码上屏**：新增零大模型前文语境重排（`typeriary_context.lua` + 命名管道 `op: "context"` 双工查询与隐私锁/受限窗口隔离）、普通话全拼下粤语口语混打词表（`typeriary_cantonese`）、万象语法模型惩罚参数校准，以及切英文（`Shift_L` / `Shift_R` / `Caps_Lock`）原码直上屏（`commit_code`）。

## v0.9.8 — 2026-12-10

- **隐私与安全边界全面加固**：修复编译网关 `has_dwell_context` 脱敏/登记条件漏洞，增强 AWS Key / Basic 鉴权 / PGP 私钥块 / 带密码 URI / 高熵混合密码检测，假名库启用大小写无关与 ASCII 词边界匹配并禁止非空库缺失 `vault_key_check` 静默覆盖；实现递归级联删除被覆盖草稿与清理过期报告、`cli daemon` 合并用户配置、微信标题 OCR 进程权限完整性校验、Rime 命名管道当前用户显式 DACL、`Win+V` 剪贴板历史隔离、本地时区对齐，以及控制台每请求随机 CSP Nonce、`Host`/`Origin` 校验、持久化隐私锁冷却与扩展 HTTP 423 门控。
- **候选框选词后翻译与组词态冻结**：新增小狼毫 `composing` 边沿信号与 `Weasel` 可见候选框兜底检测，未从候选框选定词语前抑制 UIA 行内预编辑串并挂起翻译与思考精翻防抖，选词上屏后再恢复。
- **架构瘦身与门面更新**：移除独立 PoC 二进制、`Whisper` 假联系人 25 Hz 轮询与微信输入框视觉 OCR；重构现代开源门面版 `README.md`，并将 `AGENTS.md`/`CLAUDE.md` 移出 Git 版本跟踪。
- **控制台修复**：修复 `mvp/src/gui.html` `renderOllama` 中 `hint is not defined` 报错，恢复本机硬件档位推荐徽章显示。

## v0.9.7 — 2026-12-10

- **复盘工作台、开箱体验与安装引导**：记忆库调整为「复盘 / 隐私词表 / 记忆检索」，复盘思考开关迁入复盘板块并按后端自动显隐；新增本地时区今日/昨日编译窗口、分析报告预览/编辑与纯文本/Markdown 就地复制；修复控制台 `hardware_hint` 硬件内存建议显示与侧栏「假就绪」采集状态，新增 3 步开箱引导条、统一滑块/面板动效、`packaging/install.ps1` 开始菜单快捷方式与桌面优先 README/FAQ。
- **小狼毫输入体验精装化**：部署时通过 `weasel.custom.yaml` 默认启用横排候选条（不覆盖用户配置）；`typeriary_corrector.lua` 补齐重复/误触多打删键与未切分成功时的排序提权；新增 `POST /api/rime/install-grammar` 与 `typeriary rime install-grammar` 一键流式安装万象中文语法模型（`wanxiang-lts-zh-hans.gram`）并条件挂载 `librime-octagram` 上下文语法补丁。
- **记忆库隐私锁与限幅快精翻**：新增基于 `PBKDF2-SHA256` 的记忆库隐私锁（开启/解锁/立即锁定/改密/关闭、启动与隐藏托盘自动上锁、5 次连续输错触发指数冷却 429、锁定态 HTTP 423 门控、Recall HUD 联动暂停）及控制台统一锁态交互；收紧实时翻译两阶段快翻与思考精翻的边界控制。
- **翻译条精修、停留追踪与 Fluent 控制台**：新增可编辑焦点停留追踪（`focus_dwells` / `dwell_ms`）与复盘汇总；支持跨应用切换草稿内存暂存、粘贴翻译、独立思考开关与停顿后自动精翻（`think_delay_ms`）；强化高 DPI 翻译悬浮条的 Weasel 候选框避让、拖动钉住与暂停菜单；重构深浅色 Fluent 控制台并落地统一品牌图标（窗口、托盘、任务栏、PE 资源与 `/favicon.ico`）。

## v0.9.0 — Release Candidate

本版合并工作区基础设施、安装硬件诊断、存储与 Agent 底座以及桌面隐私治理四部分能力。

### Workspace & Open-Source Infrastructure (Track A)

- 五个 crate 使用统一 Cargo workspace、根锁文件、resolver `"3"`、Edition `2024` 和 Rust `1.90.0`。
- 新增 MIT 许可证、漏洞披露与贡献指南。Windows CI 运行工作区检查与测试，标签工作流发布双可执行文件、文档和 SHA-256 校验清单。`packaging/install.ps1` 支持发布包、本地构建与卸载。
- 归档 v0.1 设计，提供系统架构、四份协议、Agent 指南与 `skills/typeriary/SKILL.md`。

### Setup & Hardware Diagnostics (Track B)

- 安装雾凇拼音时，缺少 `git.exe` 或克隆失败可回退到 HTTPS ZIP 归档；`TYPERIARY_RIME_ICE_URL` 支持自选源、本地归档或离线目录。Weasel 安装失败时提供后续安装及部署指引。
- `SystemMemoryHint` 探测系统物理内存，为 Ollama 提供模型档位建议。

### Substrate, CLI, MCP & Storage (Track C1)

- `memory.sqlite3` 启用 `PRAGMA secure_delete = ON`。FTS5 `commits_fts` 使用 trigram 分词，短词查询保留回退路径；支持删除单条提交、过期清理和 `CompileRange` 时间范围编译。
- `Vault::list_entities` 支持本机治理。CLI 新增 `doctor`、`rime`、`vault`、`config`、`memory`、`mcp`，提供机器可读的 `--json` 输出及 stdio MCP 接入。

### Desktop UX, Tray, Autostart & Privacy Governance (Track C2)

- 桌面端通过单实例互斥锁、Win32 系统托盘、最小化到托盘和开机自启注册表同步管理常驻；嵌入式 `/recall` HUD 支持实时重载。
- `blocked_processes` 全链路生效，支持自定义 `adapters_path` 与启动期按保留天数自动清理。控制面板和 HTTP API 增加诊断、假名库、删除/清理及历史报告治理，移除内部 `dogfood_files`。
