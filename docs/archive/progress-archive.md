# 进展归档

> 本文件承接从 [PROJECT.md](../../PROJECT.md#最近里程碑) 滚出的历史里程碑记录（按时间倒序插入 `## 归档条目` 顶部）。早期 v0.1 原始技术方案见 [v0.1 历史设计归档](legacy-design-v0.1.md)。

## 归档条目

- **2026-12-10 · 全仓隐私与安全不变量治理、组词态翻译冻结、历史包袱清理与 README 重构**：修补编译网关脱敏与 `vault_key_check` 防覆盖、扩展凭据/高熵密码与大小写/词边界假名规则、统一 `cli daemon` 配置合并及微信标题 OCR 权限完整性校验、改为递归级联删除草稿与清理过期报告、实现每请求独立 CSP Nonce/`Host`/`Origin`/持久化隐私锁冷却/扩展 423 门控、命名管道当前用户 DACL、`Win+V` 剪贴板历史隔离与本地时区对齐；下线独立 PoC 二进制、`Whisper` 假联系人轮询及微信输入框视觉 OCR（净减 ~4,700 行）；新增 Rime `composing` 边沿事件及候选窗兜底，实现选词前抑制预编辑串并冻结翻译与精翻防抖；重构现代门面版 `README.md` 并将 `AGENTS.md`/`CLAUDE.md` 移出 Git 跟踪（374/374 全工作区测试通过）。
- **2026-12-10 · 控制台复盘工作台、开箱体验与小狼毫精装化（横排/多打纠错/万象语法模型，`5ebae5a`）**：记忆库调整为「复盘 / 隐私词表 / 记忆检索」并默认进入复盘，将思考开关迁入复盘板块且非 Ollama 自动隐藏，支持本地时区今日/昨日、报告预览/编辑与纯文本/Markdown 双格式复制；修复 `hardware_hint` 硬件内存建议显示与侧栏假就绪状态，新增 3 步开箱引导条、开始菜单快捷方式及桌面优先 README/FAQ（清理公开文档内部轨道代号）；小狼毫默认开启横排候选条、补齐纠错器多打删键与提权排序，并新增万象中文语法模型（`wanxiang-lts-zh-hans.gram`）流式安装与条件挂载（387/387 全工作区测试通过）。
- **2026-12-09 · 记忆库隐私锁与限幅快精翻（`a7a9e9c`）**：新增基于 `PBKDF2-SHA256` 的记忆库隐私锁（开启/解锁/立即锁定/改密/关闭、托盘自动上锁、5 次连续失败指数冷却 429、锁定态 423 门控、Recall HUD 联动暂停），在控制台统一隐私锁交互，并收紧实时翻译快精翻的边界控制。
- **2026-12-09 · v0.96 翻译条精修、停留追踪、Fluent 控制台与两阶段精翻（`1452a90`）**：落地可编辑焦点停留追踪（`focus_dwells` / `dwell_ms`）与复盘汇总、跨应用切换草稿暂存与粘贴翻译、独立思考开关与停顿自动精翻、高 DPI 翻译悬浮条 Weasel 避让与暂停菜单、深浅色 Fluent 控制台重构及全链路品牌图标。
- **2026-12-09 · v0.9 底座、CLI/MCP 与托盘治理（`764d921`）**：实现 `memory.sqlite3` FTS5 trigram 索引与 `secure_delete`、DPAPI 凭据保护、`doctor`/`rime`/`vault`/`config`/`memory`/`mcp` 子命令与 stdio MCP、单实例系统托盘、开机自启、内嵌实时重载 Recall HUD 及隐私治理面板。
- **2026-12-09 · Rime-Ice HTTPS ZIP 回退与 Ollama 硬件内存档位建议（`afe26d1`）**：为雾凇拼音部署补充无 `git.exe` 或克隆失败时的 HTTPS ZIP 下载与离线 `TYPERIARY_RIME_ICE_URL` 目录/归档回退，并在 Ollama 准备流程加入基于物理内存（`SystemMemoryHint`）的千问模型档位建议。
- **2026-12-09 · v0.9 统一 Cargo Workspace、开源基础文档、Windows CI/Release 与 Agent Skill（`14fb836`）**：合并 5 个 crate 至单一工作区与根 `Cargo.lock`（Rust `1.90.0`、Edition `2024`），补齐 `LICENSE`、`SECURITY.md`、`CONTRIBUTING.md`、`ARCHITECTURE.md`、4 份底层协议文档、`packaging/install.ps1`、`skills/typeriary/SKILL.md` 及 GitHub Windows CI/Release 工作流。
- **2026-12-09 · 精简控制台 UI 并移除遗留微信 OCR/dogfood 视图（`ed052f3`）**：清理控制台早期 `dogfood_files` 与遗留微信 OCR 调试界面，收拢前端与回环服务结构，为后续 v0.9/v0.96 界面重构铺路。
