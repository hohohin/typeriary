# Changelog

## Unreleased (post-v0.9.0 / v0.96+)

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
