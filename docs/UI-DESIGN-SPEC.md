# UI 设计与验收规范

> **修改或审查界面必读入口**：
> - WebView2 控制台：[gui.html](../mvp/src/gui.html)、[theme.rs](../mvp/src/theme.rs)、[gui_window.rs](../mvp/src/gui_window.rs)、[app_icon.rs](../mvp/src/app_icon.rs)、[rime.rs](../mvp/src/rime.rs)（小狼毫外观补丁）
> - Win32 原生浮窗：[translate_hud.rs](../mvp/src/translate_hud.rs)、[win_hud.rs](../poc/hud-win/src/win_hud.rs)、[layout.rs](../poc/hud-win/src/layout.rs)

## 1. 体验设计原则

界面设计服从项目第一性体验准则——**复杂留给系统，用户体验至高无上**：

- **系统能判断的，不留给用户**：默认跟随系统深浅色与物理内存档位推荐，翻译悬浮条自动避让输入框与小狼毫候选框。
- **此刻没用的，就不出现**：未启用思考精翻、未钉住位置、未触发暂停或隐私锁未开启时，对应辅助条与按钮保持 `[hidden]`。
- **按下去有回应，再按能收回**：高耗时操作（模型拉取、Rime 部署、复盘编译）立即展示阶段与日志，暂停/静音/锁定操作均可随时恢复或收回。
- **不打断人手上的事**：所有浮窗严禁抢夺宿主输入焦点；隐私锁自动锁定仅锁浏览治理面，不阻断后台采集。
- **常用的好做，会丢东西的难误碰**：删除记忆与清理操作使用弱化或需明确数值输入，且与「遗忘假名映射」清晰隔离。
- **界面自己说明自己**：以状态徽章、内联说明与明确报错（如冷却秒数、锁定拦截原因）自解释，不依赖外部手册。

## 2. WebView2 本地记忆控制台（[gui.html](../mvp/src/gui.html)）

### 信息架构与导航
- **左侧导航栏（244px）**：品牌标识（动态跟随主题图标色板）+ 5 个主标签页（`模型配置`、`记忆库`、`实时翻译`、`输入法与采集`、`系统与安全`）+ 底部常驻区（`后台采集` 状态卡与启停按钮，按小狼毫插件部署与管道连接区分高亮微光 `.dot.on` 与告警 `.dot.warn` 避免假就绪；只读 `数据目录`；`主题工坊` 快捷入口 `#theme-picker-open` 与深浅色开关 `#theme-toggle`）。
- **顶部栏**：当前页面标题、可点击跳转至「模型配置」的活跃模型胶囊按钮（`#active-model`）与全局状态反馈（`#global-message`）。
- **首次上手就绪提示条（`#onboarding-banner`）**：位于 `.canvas` 顶部，包含 3 项可点击直达对应页面的进度芯片（部署小狼毫、验证首条记忆、准备 AI 模型 / API）与轻量「暂不显示」关闭按钮（持久化至 `localStorage` `typeriary.onboardingDismissed`）。仅在未锁定、未手动关闭且 3 项尚未全部就绪时展示；全部就绪或记忆库隐私锁上锁时立即自动隐藏。
- **`记忆库` 二级分区**：以带滑动指示器的分段标签（`#memory-tabs`，`.segmented.sliding` + `.seg-thumb`）依次切换 **`复盘`**、**`隐私词表`**、**`记忆检索`**，右侧统一挂载 `.memory-lock-bar`（状态徽章、隐私锁开关、立即锁定、修改密码）：
  - **`复盘`（默认首屏）**：左侧复盘设置支持分析视角（每日复盘 / 周报 / 交接文档）、本地时区时间范围（今日 / 昨日 / 近 7 天 / 全部）、自定义视角 Prompt、复盘思考模式开关（`#analysis-think`，仅本地 Ollama 时可见，非 Ollama 自动 `[hidden]`）及近期编译历史；右侧报告区提供滑动分段视图切换（`#report-mode-switch`：`预览` / `编辑`）、`恢复原稿`、一键 `复制纯文本` / `复制 Markdown` 操作条，以及「本地隐私审计 Diff」。
  - **`隐私词表`**：登记受保护人物/项目的规范名及别名，并管理已登记词表与遗忘映射。
  - **`记忆检索`**：左侧提供关键词、联系人、应用筛选与 Recall HUD 快捷键提示（`#recall-hud-tip`，随启用状态显隐），右侧提供记忆统计、保留天数与立即清理、历史 NDJSON 导入。
- **`输入法与采集` 小狼毫外观切换（[gui.html](../mvp/src/gui.html) / [rime.rs](../mvp/src/rime.rs)）**：提供「单行真胶囊 / 双层拼色胶囊 / 小狼毫默认」3 档滑动分段开关（`#rime-theme-segmented` + 纯 CSS 缩略预览条），对应 `RimeThemeMode`（`firefly_inline` / `firefly_stacked` / `default`），通过 `# typeriary-theme` 托管行写入 `weasel.custom.yaml`，支持任意切换与卸载干净回退。

### 视觉 Token 与动效变量（与源码实盘对齐）
- **字体与数字**：正文字体 `"Segoe UI Variable", "Segoe UI", "Microsoft YaHei UI", sans-serif`（14px/1.55）；路径、模型标签、密钥与代码使用 `--mono`（`"Cascadia Mono", Consolas, monospace`）；统计数值与时间戳必须启用 `font-variant-numeric: tabular-nums` 防止数字跳动抖动。
- **深浅色与可扩展多主题系统（[theme.rs](../mvp/src/theme.rs)）**：基于 CSS `color-scheme: dark light`、`light-dark()`、`html[data-ui-theme]` 与 `html[data-theme="light"|"dark"]`（配置持久化至 `config.json` 的 `ui_theme` / `ui_color_mode`，首屏防闪烁预载至 `localStorage`），支持 GUI 内部**零重启全链路热更替**（控制台画布 + Win11 DWM 标题栏 + 窗口/任务栏/托盘图标 + `/favicon.ico` + Translate HUD + Recall HUD），并通过 `data_dir/themes/*.json` 自动扫描安全校验后的扩展主题包：
  - 内置 3 套主题（深浅色均通过 WCAG AA ≥ 4.5:1 对比度自动化断言）：① `firefly_cockpit`（默认，**萤光撞色舱**：黑曜石撞色侧栏 × 柔紫雾/深紫炭画布 + 荧光青绿 `#d4f542` 激活胶囊与全胶囊控件）；② `firefly_aster`（**紫菀轻工作台**：薰衣草柔雾/深炭紫轻分层 + 电光薰衣草紫 `#5e4cd8` 胶囊主色 + 荧光青绿微光灯点）；③ `classic_fluent`（**经典蓝**：保留原 `#2563eb` Fluent 蓝与圆角）。
  - 语义与几何 Token：侧栏与画布解耦（`--bg-sidebar`、`--sidebar-text/muted/hover/active-bg/active-text/card-bg`）、画布层级（`--bg-app` → `--bg-surface` → `--bg-elevated` → `--bg-field`）、高亮微光（`--spark` / `--spark-on`）及圆角梯次（`--r-panel` / `--r-control` / `--r-input` / `--r-card` / `--r-pill` / `--r-badge`）。
  - 悬浮「主题工坊」（`#theme-drawer`）：半透明遮罩下边预览边热更替，内置「跟随系统 / 浅色 / 深色」三态滑块、`一键同步小狼毫外观`（非侵入式按需触发）与「重新扫描主题包」扩展入口。
- **动效 Token 与滑动分段控件**：
  - 统一曲线与时长变量：`--ease-out: cubic-bezier(0.22, 1, 0.36, 1)`、`--ease-spring: cubic-bezier(0.32, 0.72, 0, 1)`、`--dur-fast: 150ms`、`--dur-mid: 240ms`。
  - `.segmented.sliding` 通过 `--seg-count` 与 `data-active="0|1|2"`（`--seg-index`）驱动 `.seg-thumb` 仅做 `transform: translateX(...)` 弹簧滑动（`var(--dur-mid) var(--ease-spring)`），覆盖 `记忆库` 三分页、`模型配置` 后端切换与报告 `预览` / `编辑` 切换；`@media (forced-colors: active)` 下隐藏 `.seg-thumb` 改用系统 `Highlight` 边框。

### 响应式断点、无障碍与安全约束
- **布局断点**：
  - `> 1060px`：左侧固定导航 + 右侧双栏（`记忆检索` 为 `1.25fr : 1fr`，最大内容宽 `1440px`；`模型配置`/`实时翻译` 居中收敛为 `880px`）。
  - `881px–1060px`：双栏收敛为单栏，减少横向挤压。
  - `<= 880px`：侧栏切换为顶部网格导航，工作区恢复整体滚动。
  - `<= 680px` / `<= 460px`：导航紧凑换行或纵向图标化，筛选区切为单列，保证窄窗口可用且无横向溢出。
- **无障碍与高对比**：严格维护 `role="tablist"`/`"tabpanel"`/`"status"`/`"alert"`、`aria-selected`/`aria-pressed`/`aria-describedby`、`:focus-visible` 轮廓，以及 `@media (forced-colors: active)` 下开关与控件的系统色适配。
- **CSP 零违规**：页面强制 `script-src 'nonce-<nonce>'`、`style-src 'nonce-<nonce>'`，严禁编写任何内联 `onclick`、`style="..."` 或外部资源请求。

### 隐私锁统一状态机反馈
- **未开启**：显示开关关闭，隐藏门禁与子面板操作条，保留标准 `记忆库` 三分页。
- **开启且已锁定**：隐藏 `#memory-tabs` 与 `#memory-content`，展示 `#memory-lock-gate` 解锁表单；所有受保护操作返回 HTTP `423` 时即时引导至解锁态，不泄露 `stats`、自定义 Prompt 或最新报告。
- **密码校验交互**：支持 `data-password-for` 一键显隐；HTTP `403` 提示口令错误，连续 5 次失败触发 HTTP `429` 指数冷却并清晰展示剩余等待秒数。

## 3. Win32 原生浮窗与托盘

### 翻译悬浮条（[translate_hud.rs](../mvp/src/translate_hud.rs)）
- **零抢焦点与真胶囊呈现**：窗口扩展样式保持 `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED`，通过 `DibSurface::apply_capsule_mask` SDF 抗锯齿光栅 + `UpdateLayeredWindow` (`ULW_ALPHA`) 绘制真胶囊外观（单行全半圆 `r = height / 2`，多行平滑过渡为 `18 DIP` 胶囊卡，胶囊外像素全透明穿透），且绝不激活或截断输入法上屏。
- **firefly 萤光派对拼色视觉**：与小狼毫 `firefly_glow_light` / `firefly_glow_dark` 共享紫 × 沉静黑 × 萤光黄绿三段撞色语言——浅色为柔雾紫白译文舱 + 沉静黑胶囊描边 + 沉静黑嵌套工具胶囊舱（`pod_bg`）+ 萤光黄绿主按钮；深色为沉静黑译文舱 + 灵感紫胶囊描边 + 暗紫工具胶囊舱 + 萤光黄绿主按钮；所有按钮均采用圆形/胶囊形态且严格满足 WCAG AA ≥ 4.5:1 对比度。
- **定位与避让**：按 `选区 → 光标/单行文本矩形 → 有效输入控件矩形 → 小狼毫候选窗窗口相对回退 → 目标窗口底部` 优先级定位，过滤退化成整窗大小的大容器 UIA 矩形，使用 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` 缩放边距与字号，自动避让窗口类名为 `Weasel` 的候选框与状态窗。
  - 在微信等应用中使用小狼毫窗口相对回退时，候选窗顶部向上预留 48 DIP 输入行净空。翻译条优先停靠在输入行和候选框左侧，留出 8 DIP 间距，按可用宽度自动折行。扣除间距后若左侧不足 `MIN_CARD_WIDTH`（280 DIP），则移到输入行净空上方。上方也放不下时，移到候选框下方。
  - 无可用锚点时，翻译条在目标窗口底部水平居中，底边距取窗口高度的一半，限制在 110–185 DIP。
- **拖动与钉住**：拖动时直接跟手并做工作区边界钳位（`clamp_position`），拖动即记录钉住坐标；控制台与悬浮条双向同步「钉住 / 恢复跟随」状态。
- **主题同步**：通过 `ThemePalette::for_shared()` 与 `WM_THEME_REFRESH` 响应系统深浅色/高对比（`SPI_GETHIGHCONTRAST`）及控制台 `ui_theme` / `ui_color_mode` 实时热切换，同步重绘主胶囊、菜单与提示气泡。
- **两阶段译文与暂停菜单**：开启思考精翻时先呈现完整快翻并允许直接发送，停顿后平滑替换为精翻结果；提供独立暂停菜单（仅当前对话静音 / 暂停至下次重开 / 永久停用）。
- **翻译范围**。有有效选区时优先翻译选中文本，松开鼠标左键后采纳拖拽选区。可编辑框在发生输入、粘贴或文本变化后翻译光标所在逻辑行，按换行符切分，软折行仍属于同一行。单纯移动光标不触发翻译。已编辑输入框取消选区后恢复当前行，优先显示缓存译文。只读和未编辑的场景取消选区后隐藏悬浮条。
- **划词与复制**。允许窗口中的只读选区显示「划词」，超长输入也可预览有效选区或当前行。主按钮复制译文到系统剪贴板，显示约一秒「已复制」，禁用回车模式切换。这些范围无需模拟按键或写入记忆。
- **选区发送**。选区与完整可发送文本不同时，主操作由 24 DIP 扩展至 48 DIP，左右各有独立命中、悬停和按下反馈，并适配 DPI 与高对比主题。左侧仅粘贴译文替换当前选区，并还原原剪贴板。右侧发送完整译文，优先复用整段缓存，其次按行拼接缓存，缺失时翻译完整文本一次。选区覆盖全文时保留单个替换按钮。
- **发送验收**。多行当前行预览的发送按钮和译文回车模式都使用完整译文。选区、只读划词和超长文档的回车交由目标应用处理。验收时检查 4096 字节和 20 行上限、焦点变化时撤销操作，以及左侧替换动作只产生 Ctrl+V。

### 记忆检索浮窗与系统托盘（[win_hud.rs](../poc/hud-win/src/win_hud.rs)、[gui_window.rs](../mvp/src/gui_window.rs)、[app_icon.rs](../mvp/src/app_icon.rs)）
- **Recall HUD**：`Alt+Shift+Space` 呼出，基于工作区尺寸与 `PerMonitorV2` DPI 计算定位（基准尺寸 `RECALL_SIZE_DIP = 492×296`）；采用自定义着色、DWM 圆角边框与胶囊选中行（`LBS_OWNERDRAWFIXED`），每次呼出实时读取当前激活的 `HudTheme`（无感热切换）；选中记录后先暂存剪贴板、恢复原宿主焦点粘贴再恢复原剪贴板。隐私锁锁定时暂停响应。
- **品牌图标与托盘**：托盘、窗口标题栏、任务栏、EXE 资源与 `/favicon.ico` 共用 `app_icon_render` 参数化色板（`IconPalette`）与多尺寸（`16..256`）矢量位图渲染，切主题时通过 `Shell_NotifyIconW(NIM_MODIFY)` 与 DWM 属性实时热更新。

## 4. 动效语言与状态变化标准

所有 UI 改动均从**状态变化**（出现、消失、切换、移动、缩放、文本更新、加载、完成、出错）审视，遵循统一、克制、跟手且低开销的标准：

| 状态变化类型 | 推荐节奏与曲线 | 实现与约束 |
| --- | --- | --- |
| 控件微反馈（悬停、按下、开关拨动、焦点切换） | `--dur-fast`（`150ms`）`--ease-out` | 仅动画 `background-color`、`border-color`、`color`、`transform`、`opacity`，禁止改写宽高或边距引发布局重排 |
| 分段指示器滑动（`.segmented.sliding` `.seg-thumb`） | `--dur-mid`（`240ms`）`--ease-spring` | 仅通过 `transform: translateX(...)` 平移指示块，连续切换自然打断无抖动 |
| 区域出现 / 消失 / Tab 切换 / 门禁与弹窗显隐 | `180ms` `--ease-out` | 交代方向与层级关系（如 `panelIn` / `dialogIn`），禁止长距离飞入或弹跳抢戏；高频连续切换必须支持即时打断 |
| 流式译文与快翻→精翻更新 | 即时增量刷新 + 轻量状态提示 | 禁止每收到一个 delta 就整块闪烁或重排高度；保持发送按钮位置稳定可点 |
| 数值与统计变化 | 保持等宽数字（`tabular-nums`） | 数值刷新不得造成卡片或表格列宽横向抖动 |
| 原生浮窗拖动与跟随重定位 | 0ms 实时跟手（拖动）；直接边界钳位（重定位） | 拖动期间暂停自动重定位，防止坐标打架 |
| 减少动态效果降级 | `0ms` 即时切换 | WebView2 已通过 `@media (prefers-reduced-motion: reduce)` 全局归零动画/过渡；原生 Win32 动效必须检测系统动画开关并同步降级 |

## 5. 修改与审查验收清单

- [ ] **双主题与高对比**：浅色、深色及 Windows 高对比模式（`forced-colors`）下文字对比度、边框与选中态均清晰可读。
- [ ] **多宽度与高 DPI**：控制台在宽屏（`>1060px`）、中窄窗（`<=880px`）与超窄窗（`<=460px`）无溢出；原生浮窗在 100% / 150% / 200% 多屏 DPI 下位置与字号准确。
- [ ] **零焦点干扰**：Translate HUD 出现、刷新译文、弹出暂停菜单或提示气泡时，宿主编辑器光标与输入法候选框不丢失焦点且不被遮挡。
- [ ] **动效克制且无闪烁**：遵守 `prefers-reduced-motion: reduce`，无布局重排抖动，长列表与高频流式更新流畅不卡顿。
- [ ] **隐私锁与 CSP**：锁定态不泄露统计、报告、词表或自定义 Prompt；控制台无 CSP 报错或未授权内联脚本/样式。
