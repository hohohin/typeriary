---
name: typeriary
description: 在 Windows 安装或诊断 Typeriary，部署 Weasel/Rime，选择本机或远程模型，通过 CLI 或 stdio MCP 检索、编译和管理个人工作记忆。
---

# Typeriary 本机工作记忆

## 安装与能力检查

- **预编译**。在目标 tag 的 GitHub Release 下载 `typeriary-windows-x86_64.zip` 和同一版本的 `SHA256SUMS.txt`。用 `Get-FileHash -Algorithm SHA256 .\typeriary-windows-x86_64.zip` 核对清单中同名文件的哈希，相等后解压。两个 exe 可用绝对路径运行；桌面端需要 Windows 10/11 交互式桌面及 WebView2 Runtime。[Typeriary Releases](https://github.com/hohohin/typeriary/releases)
- **从源码目录安装**。在仓库根目录运行 `.\packaging\install.ps1` 默认下载校验并安装最新正式发布（如需指定已发布版本可传 `-Version <tag>`，如 `-Version v0.10.1`）；`.\packaging\install.ps1 -FromLocal` 用项目锁文件和工具链本地构建并安装。脚本会将两个 exe 安装到 `%LOCALAPPDATA%\Typeriary\bin`、幂等更新当前用户 PATH，并默认创建开始菜单快捷方式（无需快捷方式可加 `-NoShortcut`）。`-InstallDir` 可指定目录；卸载用 `-Uninstall` 和相同目录。仅需构建时，在配置了 MSVC C++ 工具与 Windows SDK 的机器运行 `cargo build --release --locked --bin typeriary-gui --bin typeriary`。
- 运行 `typeriary --help` 确认当前构建支持的诊断、治理、JSON 与 MCP 命令。测试时使用独立的 `--data-dir DIR`；连接用户已有假名库时必须沿用其原有密钥。

## 诊断、采集与模型

1. 运行 `typeriary doctor --json`。查看数据目录/SQLite、密钥可用性、配置、Weasel/Rime、WebView2 与模型后端检查。按具体检查的修复提示处理。结合控制面板的 Ollama `hardware_hint` 读取物理内存与模型档位；只有选择本地推理时才需拉取权重。已有假名库无法解锁时恢复对应密钥。
2. 需要采集时，打开本地记忆控制台安装 Weasel；失败可按引导从小狼毫发布页手动安装，按安装程序要求重新登录。`typeriary rime status --json` 检查状态，`typeriary rime deploy` 安装 Typeriary 插件并重新部署。安装雾凇拼音用 `typeriary rime install-ice`；缺少 `git.exe` 或克隆失败时会自动回退到 HTTPS ZIP 归档下载。离线场景在**启动安装进程前**设置 `$env:TYPERIARY_RIME_ICE_URL` 为已有本地 ZIP 的绝对路径或已解包方案目录，然后执行同一安装操作。用 `Win+Space` 切到小狼毫，输入合成短句并回车，用 `recall` 验证。
3. **离线 Mock**。使用独立目录，用 `typeriary import-ndjson FILE` 导入合成提交，再以同一目录运行 `typeriary stats`、`typeriary recall "检索词"`、`typeriary compile --perspective daily --register-peers`。CLI 默认用 Mock；导入数、检索命中与本机报告即可验证全链路。[README 中的可运行样例](../../README.md#免模型验证)
4. **真实推理**。本地记忆控制台的本地 Ollama 默认使用 `http://127.0.0.1:11434`，先确认模型已就绪。远程模式在控制台填写 OpenAI 兼容基础地址、模型和密钥并测试连接。运行 `typeriary compile --use-config --register-peers` 可使用控制台中已保存的模型后端。选远程编译前登记敏感实体及别名。远程实时翻译会直接发送尚未提交的草稿；严格隐私环境关闭实时翻译或使用本机 Ollama。

## 接入 Agent

优先借助 `typeriary stats --json` 判断是否有有效提交。`typeriary recall --json "发布清单" --limit 5` 可按 `--peer` 或 `--app` 过滤。`typeriary config show --json` 返回公开配置。`typeriary vault list --json` 读取本机映射，`typeriary vault register --kind project "示例项目" --alias "示例简称"` 登记实体。报告用 `typeriary compile --range last_7_days --register-peers --format json`。`typeriary memory delete ID` 和 `typeriary memory purge --older-than-days N` 会删除提交，仅对用户指定的 ID、目录和保留期执行。

MCP 客户端选择 **stdio**，程序设为 `typeriary`（PATH 尚未生效时用 exe 绝对路径），参数设为 `["mcp"]`。指定数据目录可将参数改为 `["--data-dir", "D:\\TyperiaryData", "mcp"]`。完成 `initialize` 后读取 `tools/list`，可先调用 `get_stats`，再调用 `recall_memories`。本机记忆与实体列表可能含私人原文，限定查询范围，避免将结果写入诊断日志。

## 扩展适配和隐私治理

从源码树 `poc/capture-win/adapters.example.json` 复制完整配置为用户自有 `adapters.json`，在控制台「系统与安全」或配置的 `adapters_path` 中指向其绝对路径。新增规则先按 `process_names` 匹配，再以 `title_regex` 的 `(?P<name>...)` 提取 `peer_name`、`file_name` 或 `tab_title`；必要时指定精确的标题栏控件路径。需排除的应用加入 `blocked_processes`。保存后用合成文本分别测试普通窗口可检索、密码框及排除进程无记录。保留天数在控制台设置中配置，遗忘假名映射与删除历史提交是独立操作。

保持密码框、访问受限窗口和自排除门控。任何诊断都只记录密钥状态与掩码，不输出 `vault.key`、API Key 或原始敏感片段。启用远程后端前核实目标与数据范围。
