# Typeriary 项目总控

> 本文件维护当前开发状态、有效工程约定、活跃缺口、领域检索入口与最近 3 条里程碑。稳定架构与数据边界见 [ARCHITECTURE.md](ARCHITECTURE.md)，更早里程碑见 [进展归档](docs/archive/progress-archive.md#归档条目)。

## 目前进展

Typeriary 当前为面向 Windows 10/11 的本地优先工作记忆桌面应用，工作区在根目录统一使用 `rust-toolchain.toml` 固定的 Rust `1.90.0`、Edition `2024` 与单一 `Cargo.lock`，包含 5 个 crate（`mvp`、`poc/capture-win`、`poc/privacy-gateway`、`poc/hud-win`、`poc/wechat-header-ocr`）。

`dev` 分支已合入的核心能力：

- **输入采集、停留追踪与小狼毫精装**：以 `rime-hybrid`（Weasel Lua + 命名管道 `\\.\pipe\typeriary-rime-v1`）为主、UIA 焦点与粘贴/语音补采及微信 4.x 仅标题栏（header-only）OCR 为辅；支持可编辑焦点独立停留计时（`focus_dwells` / `dwell_ms`，空闲 5 分钟回溯）。部署时默认写入 `weasel.custom.yaml` 横排候选条补丁，支持蔚来 firefly「萤光派对」单行真胶囊（`firefly_inline`）、双层拼色胶囊（`firefly_stacked`）与小狼毫默认外观三态切换及深浅色跟随；纠错器支持多打删键与未切分成功时的排序提权，并提供一键流式安装/条件挂载万象中文语法模型（`wanxiang-lts-zh-hans.gram` / `librime-octagram`、`POST /api/rime/install-grammar`、`typeriary rime install-grammar`）。
- **记忆存储与检索**：`memory.sqlite3` 启用 WAL、`PRAGMA secure_delete = ON` 与 FTS5 trigram 全文索引（短词自动回退）；支持单条删除、按保留天数清理与本地/显式时间范围（`CompileRange`）编译。
- **隐私脱敏与假名还原**：采集前门控密码框、`SENSITIVE_PROCESSES`、用户自定义 `blocked_processes`、提权窗口与自排除进程；编译前经过本机隐私网关，以正则/高熵规则替换为 `[SECRET]`，并使用 AES-256-GCM 加密的 `vault.sqlite3` 双向映射与还原已登记实体。
- **实时翻译与双浮窗**：Translate HUD 已采用 `WS_EX_LAYERED` + SDF 抗锯齿真胶囊拼色壳体与嵌套黑曜石操作舱（`toolbar_pod`），支持单行/双行全 DPI 对称留白、不抢焦点高 DPI 定位、Weasel 候选框避让、拖动/钉住、跨应用草稿暂存、粘贴翻译、暂停菜单、本地 Ollama 两阶段快翻/思考精翻与 `WM_THEME_REFRESH` 实时热切换；Recall HUD（`Alt+Shift+Space`）已支持自定义着色、DWM 圆角边框、自绘胶囊高亮列表框与热重载主题。
- **桌面控制面与开箱体验**：WebView2 控制台内置可扩展主题引擎（`theme.rs`，提供「萤光撞色舱」「紫菀轻工作台」「经典蓝」及 `<data_dir>/themes/*.json` 外部主题包），通过悬浮「主题工坊」、`/api/themes` 与参数化 `IconPalette` 实现控制台、Win11 DWM 标题栏、窗口/任务栏/托盘图标（`NIM_MODIFY`）、`/favicon.ico?theme=` 与双浮窗零重启全链路热更替（保留 `--ease-out`/`--ease-spring` 动效与 `.segmented.sliding` 滑块）；集成 Win32 单实例互斥、开机自启、`packaging/install.ps1` 自动创建/清理开始菜单快捷方式、DPAPI 保护配置凭据，以及 `PBKDF2-SHA256` 记忆库隐私锁（托盘隐藏自动上锁、5 次错密指数冷却 429、锁定态 HTTP 423 门控与 Recall HUD 联动暂停）。记忆库按 `复盘 / 隐私词表 / 记忆检索` 排列，支持复盘思考开关就地配置、本地时区「今日/昨日」范围、报告预览/编辑与纯文本/Markdown 双格式复制、顶部 3 步开箱引导条、`hardware_hint` 硬件内存建议与侧栏采集真实状态区分；公开文档已清理内部开发轨道代号并重构桌面快速上手与 FAQ。
- **Agent / CLI 接口**：提供 `doctor`、`rime`、`vault`、`config`、`memory`、`recall`、`compile` 等 `--json` 子命令及 `typeriary mcp` stdio 服务。

## 关键约定

- **隐私与安全边界**：密码框、黑名单进程、高完整性窗口与自排除进程的输入必须丢弃；远端编译必经本机隐私网关；凭据、`vault.key`、`api_key` 与隐私锁口令校验材料严禁写入日志、错误、HTTP 或 MCP 诊断返回。详情见 [SECURITY.md](SECURITY.md)。
- **协议与数据结构同步**：更改 Rime 管道帧格式、SQLite DDL、适配器 Schema 或桌面回环 HTTP 路由时，必须同步更新 `docs/protocols/` 对应协议文档。
- **双 UI 栈与体验规范**：桌面界面同时包含 WebView2 控制台（[gui.html](mvp/src/gui.html)）与 Win32 原生浮窗/托盘（[translate_hud.rs](mvp/src/translate_hud.rs)、[win_hud.rs](poc/hud-win/src/win_hud.rs)）；设计、修改或审查前先读 [UI 设计与验收](docs/UI-DESIGN-SPEC.md)。
- **单一事实来源（SSOT）**：稳定系统边界维护在 [ARCHITECTURE.md](ARCHITECTURE.md)；动态状态、约定、缺口与最近 3 条里程碑维护在本文件；纯领域定义与 `_Avoid:_` 维护在 [GLOSSARY.md](GLOSSARY.md)；跨模块公共入口维护在 [公共复用入口速查](docs/REUSE-INDEX.md)；被挤出的历史里程碑移入 [进展归档](docs/archive/progress-archive.md#归档条目)。
- **Windows 打包与发版**：标签工作流 [release.yml](.github/workflows/release.yml) 构建并打包 `typeriary.exe`、`typeriary-gui.exe`、`README.md`、`LICENSE`、`skills/typeriary/SKILL.md` 及 `SHA256SUMS.txt`；本机安装与卸载脚本见 [install.ps1](packaging/install.ps1)。

## 活跃缺口

- `README.md` 后续可按需补充真实运行态控制台与双浮窗截图/动图。
- Win32 原生浮窗（`translate_hud.rs` / `win_hud.rs`）当前以即时重定位为主，后续若引入细粒度动画需同步检测系统动态效果开关。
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

1. **2026-12-16 · 可扩展全端热更替主题引擎与整体 GUI 重构**：构建单一事实来源主题注册表（`mvp/src/theme.rs`，内置 `firefly_cockpit` 萤光撞色舱、`firefly_aster` 紫菀轻工作台、`classic_fluent` 经典蓝，并支持 `data_dir/themes/*.json` 经安全 CSS 校验的外部主题包）；配置新增 `ui_theme` / `ui_color_mode` 与 `/api/themes`、`/api/themes/reload`、`/favicon.ico?theme=` 接口，重构控制台（`gui.html`）为全语义变量化设计并新增悬浮「主题工坊」与平滑切肤动效（零内联 style、严格单 nonce CSP）；打通窗口/任务栏/托盘图标（`IconPalette` + `NIM_MODIFY`）、Win11 DWM 标题栏、Translate HUD（`WM_THEME_REFRESH`）与 Recall HUD（`HudTheme` + DWM 圆角 + 自绘胶囊列表框）全链路零重启热更替，全部主题深浅色通过 WCAG AA ≥ 4.5:1 自动化校验（410/410 全工作区测试通过、0 警告并完成本地安装）。
2. **2026-12-16 · 蔚来 firefly「萤光派对」真胶囊拼色小狼毫外观与翻译条重构（`5648953`）**：为小狼毫新增 `RimeThemeMode`（`firefly_inline` 单行真胶囊 / `firefly_stacked` 双层拼色胶囊 / `default`）并在控制台输入法页提供三态滑块与实时纯 CSS 预览；将 Translate HUD 重构为 `WS_EX_LAYERED` + SDF 抗锯齿真胶囊拼色壳体与嵌套黑曜石操作舱（`toolbar_pod`），深浅色全链路遵循 WCAG AA ≥ 4.5:1。已定位并修复两处视觉根因：① Weasel `hilite_padding_x > margin_x` 导致首末候选融合外边出现左侧突出与内直角（收敛为 `margin_x: 16 > hilite_padding_x: 9`、`margin_y > hilite_padding_y`、`border_width: 1`、柔紫描边并移除多余圆点）；② 翻译条单行右侧与上下留白不对称且双行展开时 `ACTION_ROW_HEIGHT: 32` 吞掉底边距（统一为 `POD_MARGIN: 4`、`POD_PAD: 3`、`ACTION_ROW_HEIGHT: 38`、双行 `19 DIP` 同心圆角并补齐 96–192 DPI 几何与像素回归测试）。本机补齐 MSVC Rust `1.90.0` 工具链并完成 `407/407` 全工作区测试及本地安装部署（剩余缺口：控制台整体 GUI、Recall HUD 与品牌图标视觉统一待重构）。
3. **2026-12-10 · 全仓隐私与安全不变量治理、组词态翻译冻结、历史包袱清理与 README 重构**：修补编译网关脱敏与 `vault_key_check` 防覆盖、扩展凭据/高熵密码与大小写/词边界假名规则、统一 `cli daemon` 配置合并及微信标题 OCR 权限完整性校验、改为递归级联删除草稿与清理过期报告、实现每请求独立 CSP Nonce/`Host`/`Origin`/持久化隐私锁冷却/扩展 423 门控、命名管道当前用户 DACL、`Win+V` 剪贴板历史隔离与本地时区对齐；下线独立 PoC 二进制、`Whisper` 假联系人轮询及微信输入框视觉 OCR（净减 ~4,700 行）；新增 Rime `composing` 边沿事件及候选窗兜底，实现选词前抑制预编辑串并冻结翻译与精翻防抖；重构现代门面版 `README.md` 并将 `AGENTS.md`/`CLAUDE.md` 移出 Git 跟踪（374/374 全工作区测试通过）。
