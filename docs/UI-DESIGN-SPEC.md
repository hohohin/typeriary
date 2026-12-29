# UI 设计与验收规范

> **修改或审查界面必读入口**：
> - WebView2 控制台：[gui.html](../mvp/src/gui.html)、[theme.rs](../mvp/src/theme.rs)、[gui_window.rs](../mvp/src/gui_window.rs)、[app_icon.rs](../mvp/src/app_icon.rs)、[rime.rs](../mvp/src/rime.rs)（小狼毫外观补丁）
> - Win32 原生浮窗：[translate_hud/](../mvp/src/translate_hud/mod.rs)、[win_hud.rs](../poc/hud-win/src/win_hud.rs)、[layout.rs](../poc/hud-win/src/layout.rs)

## 1. 体验设计原则

界面设计服从项目第一性体验准则——**复杂留给系统，用户体验至高无上**：

- **系统能判断的，不留给用户**：默认跟随系统深浅色与硬件检测档位（DXGI/NVML/Vulkan/AVX2）推荐，翻译悬浮条自动避让输入框与小狼毫候选框。
- **此刻没用的，就不出现**：未启用思考精翻、未钉住位置、未触发暂停、未开启鉴权或隐私锁未开启时，对应辅助条与按钮保持 `[hidden]`。
- **按下去有回应，再按能收回**：高耗时操作（运行时/模型下载与导入、Rime 部署、复盘编译）立即展示阶段与日志，支持取消、重试与回收。
- **不打断人手上的事**：所有浮窗严禁抢夺宿主输入焦点；隐私锁自动锁定仅锁浏览治理面，不阻断后台采集与已启用的自动复盘。
- **常用的好做，会丢东西的难误碰**：删除记忆、删除模型与清理操作使用弱化或需明确确认，且与「遗忘假名映射」清晰隔离。
- **界面自己说明自己**：避免多余的次级标签与教学说明文字，让布局、占位提示、状态徽章与实时视觉预览自解释；仅保留必要的数据去向披露、恢复指引与明确报错（如冷却秒数、锁定拦截原因、复盘暂停、外部模型忙碌）。

## 2. WebView2 本地记忆控制台（[gui.html](../mvp/src/gui.html)）

### 信息架构与导航
- **左侧导航栏（232px）**：品牌标识（通过 `--mark-fg` / `--mark-bg` / `--mark-border` 动态跟随主题色板）+ 独立 `<nav>` 地标包裹 `role="tablist"`、按使用频次编排的 6 个主标签页：**`记忆库`**（就绪后默认首屏）→ **`实时翻译`** → 视觉分隔线（`.nav-divider`）→ **`模型配置`** → **`输入法与采集`** → **`系统与安全`** → **`软件更新`**（有新版本或下载校验就绪时显示微光圆点 `#update-nav-dot`）+ 紧凑底部常驻区（`后台采集` 状态卡与启停按钮，按小狼毫插件部署与采集通道连接区分 `--sidebar-dot-on` 高亮微光与 `--sidebar-warning` 告警避免假就绪与暗侧栏低对比；可一键复制路径的 `数据目录`；单行紧凑主题行：左侧主题选择器 `#theme-picker-open` 仅展示色点与主题名 + 右侧 `36×36` 明暗切换图标按钮 `#theme-toggle`，确保 `500px` 最小窗口高度下无需滚动即可操作）。
- **「输入法与采集」渐进式新手布局（`#page-capture`）**：顶部全宽 Hero 状态卡（4 项就绪条，画布内状态点统一采用高对比 `--success` / `--border-strong`；其中「小狼毫」展示实际版本号与待注销标记；检测到 `0.18.0` / 磁盘 `weasel.dll` 错配或切换后当前会话仍驻留旧版 `weasel.dll` 引发 `IPC exception` 时，标黄并展示简洁 `#rime-version-warning` 横幅，按状态切换显示「切回 0.17.4」或高危样式「注销 Windows 以生效」按钮 + 唯一主路径按钮 `一键配齐中文输入法` + 默认勾选的 `含语法模型 (~366 MB)` + `<progress>` 实时步骤条，单项维护/目录/日志折叠于 `#rime-maintenance-details`，卸载插件使用弱化危险按钮 `.danger-subtle`），下方双栏平衡布置「外观与打字手感」（固定高度 `84px` 胶囊主题实时预览直接自解释，省略重复子标题；默认隐藏已由主题锁定的横排开关；全部 9 项进阶调优开关统一单行节奏并折叠于 `#fuzzy-advanced-details`）和「语音输入与场景辅助」（离线语音 4 档带毫秒标注的预设，自定义阈值折叠头内嵌实时读数 `#voice-hold-current`；微信对话标题识别开关）。
- **顶部栏**：当前页面标题、可点击跳转至「模型配置」的活跃模型胶囊按钮（`#active-model`）与结构化全局反馈横幅（`#global-message`）。
- **首次上手就绪提示条（`#onboarding-banner`）**：位于 `.canvas` 顶部，包含 3 项可点击直达对应页面的进度芯片（部署小狼毫、验证首条记忆、准备 AI 模型 / API；完成态勾选使用 `--on-success` / `--success` 保证全主题对比度 ≥ 4.5:1）与轻量「暂不显示」关闭按钮（持久化至 `config.json` 的 `onboarding_dismissed`，不受临时端口影响）。仅在未锁定、未手动关闭且 3 项尚未全部就绪时展示；全部就绪或记忆库隐私锁上锁时立即自动隐藏。
- **统一保存模型与交互反馈**：所有 `POST /api/config` 统一经 `saveConfig()` 携带 `expected_revision`，遇到 `409` 冲突自动刷新最新服务端状态并提示确认后重试而不静默覆盖；定期轮询同步外部配置变更的同时保护正在编辑的表单与未下载预设预填态。所有偏好选项（实时翻译开关与延迟、回车模式、每日自动复盘时间/模型、小狼毫外观与进阶输入调优防抖合并自动部署、语音触发阈值、内置模型空闲释放与存储目录、自动保留天数、桌面行为与采集黑名单、报告纯文本编辑与自定义指令）均**即改即生效、自动保存**，无需额外点击「应用」或「保存」；仅含密钥/连通性校验的外部或远程/云端 API 连接表单保留显式确认按钮与未保存提示条（`.unsaved-banner`）。所有破坏性操作统一使用主题化 `<dialog id="confirm-dialog">`，禁用 `window.confirm`，高风险触发按钮（删除模型、卸载插件、立即清理、忘记词表、撤销授权）统一采用 `.danger-subtle` 弱化危险语义，模态对话框统一支持遮罩点击关闭与焦点返还；页面隐藏（`document.hidden`）时暂停轮询，恢复可见时立即刷新。
- **`模型配置` 三态分区（`builtin_local` / `external_local` / `remote_api`，最大宽 `920px`）**：
  - **内置模型**：双列并排对比展示 `qwen3.5-9b` / `qwen3.5-4b` 预设卡片、硬件探测推荐原因（`#model-hardware`）、待下载量、运行时后端（CUDA / Vulkan / CPU）及安装进度与取消按钮；主按钮按状态显隐与命名（`下载并启用` / `启用此模型` / `当前已启用`），`释放内存` 仅运行时显示、`删除模型`（`.danger-subtle`）居右隔离且仅已安装时显示，空闲释放与存储目录收纳至折叠区 `#builtin-storage-details`。
  - **本机引擎**：展示发现候选（`#external-candidates`，仅主动探测 8080/8000/1234 与已保存地址，失败态清晰提示重试）、已确认主机身份、模型、请求记录策略（开启留存阻断翻译）及按需统一 `.key-input-row` 鉴权输入框；提供刷新探测、连接并启用与撤销 Strata 卸载授权（`.danger-subtle`）入口。
  - **远程 API**：用于隐私复盘（含带选中态 `.provider-pill.active` 的火山豆包、DeepSeek、智谱 GLM、阿里云百炼、OpenAI、自定义快捷预设；模型名与超时秒数同排配比 `.api-model-row`），保留统一 `.key-input-row` DPAPI 凭据管理与来源绑定提示；同厂商密钥可在「实时翻译」页一键复用。
- **`实时翻译` 页（最大宽 `1080px`，非对称双栏 `0.88fr : 1.12fr`）**：已移除旧版扁平自定义 API 地址输入与模型下拉框；左栏采用单行开关与并排双列回车默认行为（`发送原文` / `发送译文`）；右栏顶部提供 `本机模型 | 云端 API` 两段滑动切换（独立于主引擎）。`本机模型` 下以单行 `#translate-local-target-card` 展示目标模型与快捷入口（仅存在告警原因时显示附注）、快翻/思考精翻延迟设置；`云端 API` 下展示 4 胶囊切换（`火山豆包` / `DeepSeek` / `智谱 GLM` / `+ 自定义`，画布高对比圆点标识就绪状态）：内置 3 链路仅显示只读固定模型名（`doubao-seed-2-1-lite-260915` / `deepseek-chat` / `glm-4.5-flash`）与统一 `.key-input-row` DPAPI 密钥及条件「复用复盘密钥」按钮；`+ 自定义` 下显示节点地址、模型与可选来源绑定密钥。目标语言与延迟项采用自适应网格（`.translate-timing-grid`）统一 `ms` 单位标注；云端模式仅显示 `触发延迟 (ms)`（默认 1000 ms，下限 1000 ms）并自动隐藏思考精翻开关与延迟。
- **`记忆库` 二级分区**：以带滑动指示器的分段标签（`#memory-tabs`，`.segmented.sliding` + `.seg-thumb`，内容面板按切换方向横向轻滑）依次切换 **`复盘`**、**`隐私词表`**、**`记忆检索`**，右侧挂载统一胶囊容器 `.memory-lock-bar`（状态徽章仅隐私锁开启时显示）：
  - **`复盘`（默认首屏，宽屏比例 `minmax(292px, 340px) : 1fr`）**：左侧导轨（`.review-rail`）拆分为独立的两张卡片——「复盘设置」卡（分析视角、本地时区时间范围、`开始分析` / `取消复盘`、阶段与实时计时条、思考推理开关、自动保存的自定义视角指令、上下文预算超限提示卡，以及实时展示当前生效计划摘要 `#daily-review-plan-summary`（`当前计划：每天 HH:MM 自动复盘当日记忆 · 模型`）、改选即刻生效的「每日自动复盘」设置卡）与独立的「历史报告」卡（带数量徽章 `#history-count` 与两行列表，标识 `含透视` 与 `已编辑`）；右侧报告区采用两层分离顶栏——首层为标题/元信息 + 三态滑动分段切换（`#report-mode-switch`：`预览` / `编辑` / **`智能体透视`**），次层为统一高度 `30px` 的上下文工具条（`.report-toolbar`：`恢复原稿`、`复制纯文本` / `复制 Markdown` 或透视对照/大窗），其中**`编辑` 模式以正文字体呈现清洗后的纯文本（无原始 Markdown 标记）并自动保存**，正文区留足阅读内距并在有命中时展示「本地隐私审计 Diff」。**`智能体透视`**（支持点击「展开大窗」打开双栏 `<dialog id="trace-dialog">`）在开始分析/补做时自动切入并每 `350ms` 轮询内存流式轨迹，分卡展示 **System/User 脱敏输入指令、思考推理流、原始结构化输出**，多段分层复盘时按需展示步骤切换条，默认高亮 `[P*]` / `[PROJ_*]` / `[SECRET]` 胶囊徽章并提供解锁态 `对照真实名称` 本地开关（`[SECRET]` 永不还原）。
  - **`隐私词表`（非对称双栏 `minmax(292px, 376px) : 1fr`）**：左侧登记受保护人物/项目的规范名及别名（自然宽主按钮 + 直观占位提示）；右侧卡片化展示已登记实体与弱化危险样式 `忘记` 按钮，空态内融合假名机制说明。
  - **`记忆检索`（`1.35fr : 0.9fr`）**：左侧去除冗余查询按钮，关键词 200 ms 防抖实时检索、联系人与应用程序筛选及分页；右侧统计数值千分位格式化，按需隐藏空应用/联系人折叠区，折叠体统一使用 `.details-body` 留白，集中管理自动保留天数、弱化危险样式「立即清理」与历史文件导入。
- **`系统与安全`（`1.12fr : 1fr`）**：移除与侧栏/记忆库重复的外观与隐私锁卡片；左栏为全中文化的**系统健康自检**（含 `builtin_runtime` / `hardware` / `queue_storage` / `config` v2 / `inference_backend` 动态摘要翻译与无衬线状态徽章，首次打开自动执行一次），右栏为**桌面行为与采集黑名单**（关闭检索浮窗时隐藏快捷键输入框）。
- **`软件更新`（`#page-update`，最大宽 `880px`）**：展示当前版本号、GitHub Release 检测状态徽章（待检查 / 已是最新 / 发现新版本 / 下载中 / 校验中 / 已校验就绪 / 失败）、上次检查时间、按状态显隐的操作按钮（`检查更新` / `下载更新` / `取消下载` / `立即重启更新`）、下载进度条与新版 Release 说明卡片（采用无 `innerHTML` 的安全 DOM Markdown 渲染，含 `在 GitHub 查看` 外链按钮）；下方提供 `auto_check` 与 `auto_download` 即点即存开关及“保留全部历史与模型、仅手动确认才重启安装”说明。

### 视觉 Token 与动效变量（与源码实盘对齐）
- **字体与数字**：正文字体 `"Segoe UI Variable", "Segoe UI", "Microsoft YaHei UI", sans-serif`（14px/1.55）；路径、模型标签、密钥与代码使用 `--mono`（`"Cascadia Mono", Consolas, monospace`）；统计数值与时间戳必须启用 `font-variant-numeric: tabular-nums` 防止数字跳动抖动。
- **深浅色与可扩展多主题系统（[theme.rs](../mvp/src/theme.rs)）**：基于 CSS `color-scheme: dark light`、`light-dark()`、`html[data-ui-theme]` 与 `html[data-theme="system"|"light"|"dark"]`，由服务端在 `GET /` 通过 `ThemeRegistry::render_all_themes_css()` 统一注入全部内置与扩展主题 CSS（控制台无手写重复色板，真正 SSOT），并同步服务端渲染 `data-ui-theme`、`data-theme` 与 `data-initial-tab` 实现零首屏闪烁；配置持久化至 `config.json` 的 `ui_theme` / `ui_color_mode`，支持 GUI 内部**零重启全链路热更替**（控制台画布 + WebView2 背景色 + Win11 DWM 标题栏 + 窗口/任务栏/托盘图标 + `/favicon.ico` + Translate HUD + Recall HUD），并通过 `data_dir/themes/*.json` 自动扫描安全校验后的扩展主题包：
  - 内置 3 套主题（深浅色均通过 WCAG AA ≥ 4.5:1 对比度自动化断言）：① `firefly_cockpit`（默认，**萤光撞色舱**：黑曜石撞色侧栏 × 柔紫雾/深紫炭画布 + 荧光青绿 `#d4f542` 激活胶囊与全胶囊控件）；② `firefly_aster`（**紫菀轻工作台**：薰衣草柔雾/深炭紫轻分层 + 电光薰衣草紫 `#5e4cd8` 胶囊主色 + 荧光青绿微光灯点）；③ `classic_fluent`（**经典蓝**：保留原 `#2563eb` Fluent 蓝与圆角）。
  - 语义与几何 Token：侧栏与画布解耦（`--bg-sidebar`、`--sidebar-text/muted/hover/active-bg/active-text/card-bg/warning/dot-on`）、画布层级（`--bg-app` → `--bg-surface` → `--bg-elevated` → `--bg-field`）、语义前景配对（`--on-accent` / `--on-danger` / `--on-success`，均经 `theme.rs` 自动化 WCAG AA ≥ 4.5:1 断言）、高亮微光（`--spark` / `--spark-on`）、6 档统一字阶（`--text-xs` 到 `--text-xl`）及圆角梯次（`--r-panel` / `--r-control` / `--r-input` / `--r-card` / `--r-pill` / `--r-badge`，全局消除硬编码圆角泄漏）。
  - 悬浮「主题工坊」（`#theme-drawer`）：半透明遮罩下边预览边热更替，内置「跟随系统 / 浅色 / 深色」三态滑块、`一键同步小狼毫外观`（非侵入式按需触发）与「重新扫描主题包」扩展入口。
- **动效 Token 与滑动分段控件**：
  - 统一曲线与时长变量：`--ease-out: cubic-bezier(0.22, 1, 0.36, 1)`、`--ease-spring: cubic-bezier(0.32, 0.72, 0, 1)`、`--dur-fast: 150ms`、`--dur-mid: 240ms`。
  - `.segmented.sliding` 通过 `--seg-count` 与 `data-active="0|1|2"`（`--seg-index`）驱动 `.seg-thumb` 仅做 `transform: translateX(...)` 弹簧滑动（`var(--dur-mid) var(--ease-spring)`），覆盖 `记忆库` 三分页、`模型配置` 后端切换与报告 `预览` / `编辑` 切换；`@media (forced-colors: active)` 下隐藏 `.seg-thumb` 改用系统 `Highlight` 边框。

### 响应式断点、无障碍与安全约束
- **布局断点**：
  - `> 1080px`：左侧固定导航（`232px`）+ 右侧内容区（`复盘` 为 `minmax(292px, 340px) : 1fr`、`隐私词表` 为 `minmax(292px, 376px) : 1fr`、`记忆检索` 为 `1.35fr : 0.9fr`、`实时翻译` 为 `0.88fr : 1.12fr` 最大 `1080px`、`模型配置` 居中收敛为 `920px`、`软件更新` 居中收敛为 `880px`）。
  - `881px–1080px`：侧栏收敛至 `212px`，全部双栏容器（`.columns` / `.review-columns` / `.vault-columns` / `.memory-columns` / `.translate-columns` / `.privacy-columns`）显式收敛为单栏，消除横向挤压。
  - `681px–880px`：侧栏切换为顶部双行布局（首行品牌与精简状态/主题区，次行等宽 6 列网格导航），工作区恢复整体滚动。
  - `<= 680px` / `<= 460px`：导航切为整齐的 3×2 等宽网格消除锯齿换行，表单与筛选区切为单列，保证窄窗口可用且无横向溢出。
- **无障碍与高对比**：严格维护 `<nav>` 地标与 `role="tablist"`/`"tabpanel"`/`"switch"`/`"status"`/`"alert"`、`aria-selected`/`aria-pressed`/`aria-controls`/`aria-describedby`、`:focus-visible` 轮廓、对话框焦点返还，以及 `@media (forced-colors: active)` 下全部按钮、徽章、卡片与开关的系统色边界适配。
- **CSP 零违规**：页面强制 `script-src 'nonce-<nonce>'`、`style-src 'nonce-<nonce>'`，严禁编写任何内联 `onclick`、`style="..."`、`window.confirm`、`innerHTML`/`outerHTML`/`eval` 或外部资源请求。

### 隐私锁统一状态机反馈
- **未开启**：显示开关关闭，隐藏门禁与子面板操作条，保留标准 `记忆库` 三分页。
- **开启且已锁定**：隐藏 `#memory-tabs` 与 `#memory-content`，展示 `#memory-lock-gate` 解锁表单；所有受保护操作返回 HTTP `423` 时即时引导至解锁态，不泄露 `stats`、自定义 Prompt、最新报告或 `daemon_error`；锁定时不发含敏感内容的通知，第二期自动复盘在后台照常执行、解锁后再展示结果。
- **密码校验交互**：支持 `data-password-for` 一键显隐；HTTP `403` 提示口令错误，连续 5 次失败触发 HTTP `429` 指数冷却并清晰展示剩余等待秒数。

## 3. Win32 原生浮窗与托盘

### 翻译悬浮条（[translate_hud/](../mvp/src/translate_hud/mod.rs)）
- **零抢焦点与真胶囊呈现**：窗口扩展样式保持 `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED`，通过 `DibSurface::apply_capsule_mask` SDF 抗锯齿光栅 + `UpdateLayeredWindow` (`ULW_ALPHA`) 绘制真胶囊外观（单行全半圆 `r = height / 2`，多行平滑过渡为 `18 DIP` 胶囊卡，胶囊外像素全透明穿透），且绝不激活或截断输入法上屏；按 `(width, height, dpi)` 缓存 `DibSurface` 与 `HFONT`，隐藏时停止定时器、流式/动画态 33 ms、可见空闲态 100 ms。
- **firefly 萤光派对拼色视觉**：与小狼毫 `firefly_glow_light` / `firefly_glow_dark` 共享紫 × 沉静黑 × 萤光黄绿三段撞色语言——浅色为柔雾紫白译文舱 + 沉静黑胶囊描边 + 沉静黑嵌套工具胶囊舱（`pod_bg`）+ 萤光黄绿主按钮；深色为沉静黑译文舱 + 灵感紫胶囊描边 + 暗紫工具胶囊舱 + 萤光黄绿主按钮；所有按钮均采用圆形/胶囊形态且严格满足 WCAG AA ≥ 4.5:1 对比度。
- **状态提示语义（RFC-001 §5.1 / §5.2）**：清晰区分并分别提示「复盘中，翻译已暂停」（活跃复盘租约期间，拒绝拦截新回车；中途已拦截则保留原文不自动发送）、「本机模型忙碌」（外部服务满载或排队 >1s，仅保留内存最新单份有效草稿）、「正在唤醒本机模型…」（休眠内置实例唤醒中）与「本机服务离线」（与忙碌分开提示）。
- **定位、避让与流式稳定动效**：按 `选区 → 光标/单行文本矩形 → 有效输入控件矩形 → 小狼毫候选窗窗口相对回退 → 目标窗口底部` 优先级定位，过滤退化成整窗大小的大容器 UIA 矩形，使用 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` 缩放边距与字号，自动避让窗口类名为 `Weasel` 的候选框与状态窗；显隐通过 `UpdateLayeredWindow` `SourceConstantAlpha` 实现 120 ms cubic ease-out 淡入与 100 ms 可打断淡出（淡出期间 `WM_NCHITTEST` 返回 `HTTRANSPARENT` 不拦截宿主点击，且与 Recall HUD、Voice HUD 共用 `FadeAnim` 并受 `SPI_GETCLIENTAREAANIMATION` 门控）；发起翻译时按原文长度预估初始宽度与单/双行形态，同代流式期间保持卡片宽度单调不缩窄，确保发送按钮位置稳定可点；尺寸变化与拆分按钮过渡采用 150 ms cubic ease-out，思考精翻态附带克制的呼吸微光环。
  - 在微信等应用中使用小狼毫窗口相对回退时，候选窗顶部向上预留 48 DIP 输入行净空。翻译条优先停靠在输入行和候选框左侧，留出 8 DIP 间距，按可用宽度自动折行。扣除间距后若左侧不足 `MIN_CARD_WIDTH`（280 DIP），则移到输入行净空上方。上方也放不下时，移到候选框下方。
  - 无可用锚点时，翻译条在目标窗口底部水平居中，底边距取窗口高度的一半，限制在 110–185 DIP。
- **拖动与钉住**：拖动采用归一化抓取比例 `(grab_rx, grab_ry)` 与 `WM_DPICHANGED` 适配消除跨屏不同 DPI 拖动跳变，直接跟手并做工作区边界钳位（`clamp_position`），拖动即记录钉住坐标；控制台与悬浮条双向同步「钉住 / 恢复跟随」状态。
- **主题同步**：通过 `ThemePalette::for_shared()` 与 `WM_THEME_REFRESH` 响应系统深浅色/高对比（`SPI_GETHIGHCONTRAST`）及控制台 `ui_theme` / `ui_color_mode` 实时热切换，同步重绘主胶囊、菜单与提示气泡。
- **两阶段译文与暂停菜单**：开启思考精翻时先呈现完整快翻并允许直接发送，停顿后平滑替换为精翻结果；提供独立 `WS_EX_LAYERED` + SDF 圆角暂停菜单（仅当前对话静音 / 暂停至下次重开 / 永久停用），按 DPI 动态测量项宽、要求按下与抬起命中同一项、支持外部点击与 `Esc` 关闭，单行长标签使用 `DT_END_ELLIPSIS`。
- **翻译范围**。有有效选区时优先翻译选中文本，松开鼠标左键后采纳拖拽选区。可编辑框在发生输入、粘贴或文本变化后翻译光标所在逻辑行，按换行符切分，软折行仍属于同一行。单纯移动光标不触发翻译。已编辑输入框取消选区后恢复当前行，优先显示缓存译文。只读和未编辑的场景取消选区后隐藏悬浮条。
- **划词与复制**。允许窗口中的只读选区显示「划词」，超长输入也可预览有效选区或当前行。主按钮复制译文到系统剪贴板，显示约一秒「已复制」，禁用回车模式切换。这些范围无需模拟按键或写入记忆。
- **选区发送**。选区与完整可发送文本不同时，主操作由 24 DIP 扩展至 48 DIP，左右各有独立命中、悬停和按下反馈，并适配 DPI 与高对比主题。左侧仅粘贴译文替换当前选区，并通过与 Recall HUD 共享的 `ClipboardSwap`（500 ms 所有者校验异步还原 + 3 项剪贴板隐私标记）还原原剪贴板。右侧发送完整译文，优先复用整段缓存，其次按行拼接缓存，缺失时翻译完整文本一次。选区覆盖全文时保留单个替换按钮。
- **发送验收**。多行当前行预览的发送按钮和译文回车模式都使用完整译文。选区、只读划词和超长文档的回车交由目标应用处理。验收时检查 4096 字节和 20 行上限、焦点变化时撤销操作，以及左侧替换动作只产生 Ctrl+V。

### 记忆检索浮窗、桌面窗口与系统托盘（[win_hud.rs](../poc/hud-win/src/win_hud.rs)、[gui_window.rs](../mvp/src/gui_window.rs)、[app_icon.rs](../mvp/src/app_icon.rs)）
- **记忆检索浮窗（Recall HUD）**：`Alt+Shift+Space` 呼出，基于 `GetDpiForMonitor` 与工作区尺寸计算定位（基准尺寸 `RECALL_SIZE_DIP = 492×296`），直连 SQLite FTS5 `MemoryStore::search_hud_memories` 检索全量历史（无 200 条内存上限）；采用直接 `DwmSetWindowAttribute` 圆角边框、120 ms cubic ease-out 淡入（遵循 `SPI_GETCLIENTAREAANIMATION`）、`EM_SETCUEBANNER` 搜索提示、48 DIP 双行抗锯齿胶囊列表行（第 1 行折叠正文与命中高亮，第 2 行弱化 `peer · title/app` 无悬空分隔符）、`PageUp`/`PageDown` 与悬停高亮、列表直接按键回传搜索框，并支持内存缓存主题热切换；选中后通过共享 `ClipboardSwap` 暂存（写入 3 项隐私标记）并延时 500 ms 所有者校验异步还原。隐私锁锁定时保持热键注册，呼出后显示紧凑锁定横幅（`记忆库已锁定 · 按 Enter 打开控制台解锁 · Esc 取消`），按 Enter 通过 `on_open_console` 唤起桌面控制台。
- **Voice HUD（[voice_input/](../mvp/src/voice_input/mod.rs)）**：小狼毫激活且未在组词时纯长按右 Alt 呼出，按需在开始录音时并发预热离线 `sherpa-onnx` 模型（空闲 10 分钟自动卸载释放内存），采用 `WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT` 38 DIP 真胶囊壳体（最大 300 DIP）+ 嵌套麦克风与 7 段动态波形舱，支持聆听中（最后 10 秒切换「剩 Xs」倒计时与温和提示色）、识别中、未安装模型、麦克风错误、未检测到语音与上屏失败等状态，复用 `FadeAnim` 实现 120 ms / 100 ms 可打断淡入淡出与 140 ms `VoiceWidthAnim` 宽度平滑插值（`聆听中` 模板锁宽零数字抖动），自动避让小狼毫候选框与翻译条，不再弹出 Windows 系统黑框，并随主题实时热更新（支持高对比与系统减少动态效果开关）。
- **桌面主窗口与系统托盘**：最小内部尺寸收敛至 `460×500` DIP，启动时恢复并钳位持久化 `window_bounds` 至当前有效显示器工作区，二次启动经自定义 `WM_APP` 消息路由至 `tao` 事件循环唤起，切主题同步刷新 WebView2 背景色与直接 `DwmSetWindowAttribute` 标题栏；托盘安装容忍 Explorer 启动竞态不销毁主窗口，启用 `uxtheme.dll` 序号 135 `SetPreferredAppMode(AllowDark)` 深色原生右键菜单（加粗默认「打开控制面板」、隐私锁开启时显示「立即锁定记忆库」、「暂停/恢复实时翻译」、分隔线与「退出 Typeriary」），支持前台左键单击切换显隐、`WM_CONTEXTMENU`/`NIN_SELECT`/`NIN_KEYSELECT`，以及基于 `Shell_TrayWnd` 实时 DPI 的清晰托盘图标（切主题及 Explorer 重启后热更新）。

## 4. 动效语言与状态变化标准

所有 UI 改动均从**状态变化**（出现、消失、切换、移动、缩放、文本更新、加载、完成、出错）审视，遵循统一、克制、跟手且低开销的标准：

| 状态变化类型 | 推荐节奏与曲线 | 实现与约束 |
| --- | --- | --- |
| 控件微反馈（悬停、按下、开关拨动、焦点切换） | `--dur-fast`（`150ms`）`--ease-out` / 开关 `--ease-spring` | 仅动画 `background-color`、`border-color`、`color`、`transform`、`opacity`，禁止改写宽高或边距引发布局重排 |
| 分段指示器滑动（`.segmented.sliding` `.seg-thumb`） | `--dur-mid`（`240ms`）`--ease-spring` | 仅通过 `transform: translateX(...)` 平移指示块并匹配内容面板横向滑入方向，连续切换自然打断无抖动 |
| 区域出现 / 消失 / Tab 切换 / 门禁与弹窗显隐 | `180ms` `--ease-out` | 交代方向与层级关系（如 `panelIn` / `dialogIn`、列表删除平滑收回并保持键盘焦点），禁止长距离飞入或弹跳抢戏；高频连续切换必须支持即时打断 |
| 流式译文与快翻→精翻更新 | 即时增量刷新 + 150ms cubic ease-out 尺寸过渡 | 同代流式内宽度单调不缩窄，发送按钮位置稳定可点；思考态展示克制呼吸微光 |
| 数值与统计变化 | 保持等宽数字（`tabular-nums`） | 数值刷新不得造成卡片或表格列宽横向抖动 |
| 原生浮窗拖动、出现与跟随重定位 | 0ms 实时跟手（拖动）；120–150ms cubic ease-out（出现/尺寸过渡） | 拖动使用归一化抓取比例适配多屏 DPI 并暂停自动重定位；全部原生动效受 `SPI_GETCLIENTAREAANIMATION` 门控 |
| 减少动态效果降级 | `0ms` 即时切换 | WebView2 已通过 `@media (prefers-reduced-motion: reduce)` 全局归零动画/过渡；原生 Win32 动效必须检测系统动画开关并同步降级 |

## 5. 修改与审查验收清单

- [ ] **双主题与高对比**：浅色、深色及 Windows 高对比模式（`forced-colors`）下文字对比度、边框与选中态均清晰可读。
- [ ] **多宽度与高 DPI**：控制台在宽屏（`>1060px`）、中窄窗（`<=880px`）与超窄窗（`<=460px`）无溢出；原生浮窗在 100% / 150% / 200% 多屏 DPI 下位置与字号准确。
- [ ] **零焦点干扰**：Translate HUD 出现、刷新译文、弹出暂停菜单或提示气泡时，宿主编辑器光标与输入法候选框不丢失焦点且不被遮挡。
- [ ] **动效克制且无闪烁**：遵守 `prefers-reduced-motion: reduce`，无布局重排抖动，长列表与高频流式更新流畅不卡顿。
- [ ] **隐私锁与 CSP**：锁定态不泄露统计、报告、词表、自定义 Prompt 或 `daemon_error`；控制台无 CSP 报错或未授权内联脚本/样式/DOM 注入。
