# Changelog

## v0.9.0 — Release Candidate

本候选版由四条轨道组成。Track A 可单独构建；以下 B、C1、C2 条目描述并行轨道的集成交付范围。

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
