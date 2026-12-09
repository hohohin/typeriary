# Typeriary 仓库与本机操作指南

修改系统边界时先读 [ARCHITECTURE.md](ARCHITECTURE.md)；安装二进制、部署输入法或接入 MCP 时使用 [Typeriary Skill](skills/typeriary/SKILL.md)。v0.9 的诊断/治理命令属于 C1，桌面常驻与治理面板属于 C2。仅含 Track A 的源码构建可用 `typeriary --help` 列出本机支持的命令。

## 目录地图

| 路径 | 修改入口 |
| --- | --- |
| `mvp/` | 集成 CLI、GUI/HTTP、daemon、Rime、记忆存储、模型配置与翻译 |
| `poc/capture-win/` | UIA、应用适配、采集隐私门控 |
| `poc/privacy-gateway/` | 秘密检测、假名库、任务队列与模型后端 |
| `poc/hud-win/` | 原生检索浮窗、热键及回填 |
| `poc/wechat-header-ocr/` | 微信窗口、图像裁剪与 OCR |
| `docs/protocols/` | 管道、适配器、存储和回环 HTTP 协议 |
| `skills/typeriary/` | 随发行包分发的 Agent 安装/操作指南 |
| `packaging/` | Windows 用户级安装脚本 |
| `.github/workflows/` | Windows CI 与标签发布 |

在工作区根目录，使用 `rust-toolchain.toml` 固定的 Rust 1.90.0 与单一 `Cargo.lock`：

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release --bin typeriary-gui --bin typeriary
```

## 开发不变量

- 密码框、黑名单进程、自排除进程的输入必须丢弃。UIA 和 Rime 共用隐私边界；访问拒绝或完整性级别不符时降级。使用合成文本检查阻断同时覆盖入库、翻译与发送路径。
- 凭据、`vault.key`、`api_key` 与原始敏感 span 禁止写入日志、错误、HTTP 或 MCP 诊断返回。配置使用公开投影。记忆原文、实体清单和还原后的报告属于私人本机数据；仅按用户授权读取相应记录，避免在工具日志或聊天中转储全文。
- 远端编译必须经过本机隐私网关。先登记需要保护的人名、项目与别名；不得绕过网关把未注册实体明文直接送入远端。`[SECRET]` 在本机还原时也必须保留。远程翻译会发送未提交草稿原文，严格隐私会话使用回环 Ollama 或关闭实时翻译。禁止引入遥测。见 [SECURITY.md](SECURITY.md)。
- 新增应用适配优先扩展 `adapters.json` 规则并验证命名捕获和标题栏路径；新增黑名单走 `blocked_processes`。更改 wire 格式、DDL 或路由时同步更新 `docs/protocols/`。优先复用现有 crate，避免为单点功能引入非必要外部依赖。

## 操作本机记忆（集成版）

先确认目标数据目录。默认 `%USERPROFILE%\.typeriary`，操作测试数据时给每条命令加全局 `--data-dir DIR`。供程序消费的输出优先用 `--json`；按已安装版本的 `typeriary --help` 选择子命令。

| 要做的事 | 命令或判断 |
| --- | --- |
| 环境与采集诊断 | `typeriary doctor --json`，然后按检查结果运行 `typeriary rime status --json` 确认 Weasel/插件就绪。 |
| 统计与检索 | `typeriary stats --json`；`typeriary recall --json "发布清单" --limit 5`。可用 `--peer` 或 `--app` 缩小查询。 |
| 假名和配置 | `typeriary vault list --json` 查看本机映射，`typeriary config show --json` 查看公开配置。`typeriary vault register --kind project "示例项目" --alias "示例简称"` 登记需保护的实体。 |
| 报告 | `typeriary compile --perspective daily --register-peers --format json` 默认使用离线 Mock。集成版可指定 `--range last_7_days`，需要按已配置模型推理时加 `--use-config`。 |
| 删除与保留 | `typeriary memory delete ID` 作用于指定提交；`typeriary memory purge --older-than-days N` 清理超龄提交。执行前核实用户指定的数据目录、ID 或天数。`typeriary vault forget SELECTOR` 仅遗忘映射。 |
| MCP | 客户端以 `typeriary` 为 command、`["mcp"]` 为 args 启动 stdio。初始化后读取 `tools/list`，使用返回的参数 schema。区分读取与会登记、编译、删除数据的调用。 |
