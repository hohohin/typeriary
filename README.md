# Typeriary

Typeriary 是面向 Windows 10/11 的本地优先工作记忆工具。它在后台收集输入法上屏并按回车提交的文字，连同应用、窗口和可识别的联系人一起保存在本机。你可以用关键词找回一段工作记录，也可以让 AI 根据脱敏后的记录生成日报、周报或交接文档。使用小狼毫（Weasel）时，还可以边输入边看译文，在原输入框发送原文或译文。

## 快速开始

在 Windows 10/11 交互式桌面上准备好 Rust MSVC 工具链，在仓库根目录打开 PowerShell。小狼毫用于输入法采集和实时翻译，本地 Ollama 用于模型推理，两者均可按需安装。

```powershell
cargo build --release --manifest-path mvp/Cargo.toml --bin typeriary-gui --bin typeriary
cargo run --release --manifest-path mvp/Cargo.toml --bin typeriary-gui
```

构建后也可以直接运行 `.\mvp\target\release\typeriary-gui.exe`。控制面板默认启动后台采集。

1. 打开 **采集与小狼毫**。首次使用可点「一键安装小狼毫」，已有小狼毫则点「部署 / 重装插件」。要使用雾凇拼音（`rime-ice`），点「安装 / 更新雾凇拼音」。这一步需要在 `PATH` 中能找到 `git.exe`，用于下载方案和词库，下载完成后控制面板会重新部署小狼毫。
2. 按 `Win+Space` 切换到小狼毫，在其他应用输入一句话并按回车提交。回到 **记忆库与日志导入**，用刚才输入的关键词查找这条记录。
3. 要在本机生成复盘，打开 **模型配置与分析**。默认 Ollama 地址是 `http://127.0.0.1:11434`，模型是 `qwen3.5:9b`。可通过「一键安装并拉取模型」准备环境，模型就绪后选择「每日复盘」并点「开始分析」。

## 核心功能

### 输入采集与窗口语境

默认的 `rime-hybrid` 模式以小狼毫 Lua 插件为主。插件通过 Windows 命名管道（Named Pipe）`\\.\pipe\typeriary-rime-v1` 传送上屏文本、退格、清空和回车等事件。后台按当前窗口语境维护草稿，普通回车提交时写入记忆库，取消或切换语境会丢弃未提交的草稿。

Windows UI 自动化（UIA）同时跟踪前台焦点，识别应用、窗口标题及可用的文件名或标签页。微信 4.x 在混合模式下使用 `header_only` OCR，只识别会话标题。钉钉通过窗口标题及 Qt 聊天标题栏识别联系人或群名。

UIA 还为语音上屏、粘贴等批量输入提供补采。观察到批量输入且输入框随后清空时，后台会筛选至少含两个有效字符的提交，并与近期小狼毫事件去重。需要使用旧版 UIA 与微信视觉 OCR 采集时，可切换到 `legacy` 模式。

### 小狼毫输入与流式翻译

雾凇全拼的 Lua 纠错器会先查原拼写。已有整段词组或精确英文候选时保留原候选，否则尝试为漏打、相邻字母错序或邻键误触补充候选，例如 `adzi → dazi`。平翘舌、前后鼻音、`n/l` 等模糊音可按组调整，标点可设为直接上屏。

在 **采集与小狼毫** 勾选「启用实时翻译与悬浮发送条」并保存。翻译默认关闭，启用后默认中英自动互译、回车发送原文。两种翻译后端都能在请求完成前显示已返回的译文。

- **本地 Ollama** 使用原生 `/api/chat`，设置 `think: false`，按 NDJSON 文本片段更新译文。后台支持模型预热，并通过 `/api/ps` 查询已加载模型的上下文长度，在长度至少为 4096 时复用为 `num_ctx`，避免因改变上下文长度而重载模型。
- **OpenAI 兼容 API** 在配置的基础地址后追加 `/chat/completions`，按 SSE 文本片段更新译文。翻译可复用分析模型，也可单独指定端点和模型。

紧凑悬浮窗根据 UIA 控件矩形优先显示在输入框上方，在长编辑器中可用 TextPattern 选区定位到光标行。上方空间不足时会尝试下方，自动定位时会避让窗口类名为 `Weasel` 的候选框。拖动悬浮窗可临时调整位置，输入框仍保有焦点。点「钉住」保存屏幕坐标，点「已钉住」恢复跟随。悬浮窗可切换回车发送原文或译文，也可用按钮发送另一种文本。

### 隐私复盘与记忆检索

- 小狼毫和 UIA 采集通过**密码框标记**（`IsPassword`）和**进程黑名单**，跳过密码框、密码管理器等受保护目标的输入。
- **AI 复盘**使用按会话整理的有效记忆，经本地隐私网关脱敏、入队，再交给所选模型。每日复盘按「主要做了什么」「遇到了什么问题」「支线内容」归纳。控制面板也支持周报和交接文档，可分别编辑视角 Prompt，并在「本地隐私审计 Diff」中查看命中位置、掩码及规则。
- 启动 `typeriary hud` 后，按 **`Alt+Shift+Space`** 打开全局 `/recall` 检索浮窗，可将选中的记忆粘贴回原输入框。浮窗启动时默认载入最近 200 条有效记忆，库为空时显示示例。CLI 的 `recall` 可直接查询本地数据库。

## 常用 CLI

下表用 `typeriary` 表示已加入 `PATH` 的命令。在仓库根目录也可以将它替换为 `.\mvp\target\release\typeriary.exe`。

| PowerShell 示例 | 用途 |
| --- | --- |
| `typeriary gui` | 打开控制面板。加 `--no-daemon` 可只开面板，加 `--browser` 可使用默认浏览器。 |
| `typeriary daemon` | 单独启动采集，按 `Ctrl+C` 停止。加 `--capture-mode legacy` 可运行旧版采集。 |
| `typeriary stats` | 查看已存储和仍有效的提交数、联系人数量及各应用的提交数。 |
| `typeriary recall "发布清单" --limit 5` | 搜索有效记忆。也可以单独用 `--peer` 或 `--app` 筛选。 |
| `typeriary compile --perspective daily --register-peers --audit` | 登记本次记录中的联系人，输出日报 Markdown，并将脱敏审计写到标准错误。其他视角为 `weekly` 和 `handoff`。 |
| `typeriary hud` | 启动全局检索浮窗的快捷键监听。 |
| `$env:TYPERIARY_VAULT_KEY = typeriary generate-vault-key` | 首次为新假名库生成密钥并设为当前会话环境变量。后续使用同一份密钥。 |
| `typeriary import-ndjson .\capture.ndjson` | 将已有采集日志导入记忆库。文件名换成实际日志路径。 |

CLI 的 `compile` 需要库中已有有效记忆，并显式设置 `TYPERIARY_VAULT_KEY`。若控制面板已为该库生成 `vault.key`，请用文件中的密钥设置该变量。CLI 默认使用离线 Mock，可验证编译流程。要调用实际模型，须同时提供 `--endpoint`（含 API 前缀的兼容服务基础地址）和 `--model`。

## 数据存储与隐私边界

默认数据目录为 `%USERPROFILE%\.typeriary\`，可用 `--data-dir DIR` 指定其他目录。文件随相应功能创建。

| 文件 | 保存内容 |
| --- | --- |
| `config.json` | 控制面板、模型和翻译设置。Windows 使用 DPAPI 加密保存自定义分析及翻译 API Key。 |
| `memory.sqlite3` | SQLite WAL 数据库，保存采集原文、应用与窗口语境、联系人及生成的报告。 |
| `vault.sqlite3` | 用 AES-256-GCM 加密的实体名称和别名。编译前将已登记实体替换为假名，读取详细报告时在本机还原。 |
| `queue.sqlite3` | 隐私网关的脱敏编译任务、执行状态及结果。 |
| `vault.key` | 控制面板优先使用 `TYPERIARY_VAULT_KEY`，未设置时从此文件读取或为新库生成密钥。 |

复盘网关用本地正则与熵检测识别疑似凭据等敏感片段，命中后替换为 `[SECRET]`，在本地报告中也保留掩码。假名库支持按代号、名称或别名遗忘实体。遗忘会删除该实体的假名映射，采集原文仍在记忆库中。操作示例见[隐私网关说明](poc/privacy-gateway/README.md)。

本地模型和输入法资源就绪后，采集、检索、复盘和翻译均可在本机离线运行。选用远程端点时，复盘会发送经过上述规则处理的会话。**远程实时翻译会直接发送待译草稿原文**，包括尚未按回车提交的文字。

## 仓库结构

| 路径 | 内容 |
| --- | --- |
| [mvp/](mvp/) | 集成程序，包含控制面板、CLI、采集后台、记忆库和实时翻译。 |
| [poc/capture-win/](poc/capture-win/README.md) | Windows UIA 采集、应用适配、提交规则与焦点检查示例。 |
| [poc/privacy-gateway/](poc/privacy-gateway/README.md) | 本地脱敏、假名库、任务队列和模型编译示例。 |
| [poc/hud-win/](poc/hud-win/) | Windows 原生检索浮窗、焦点恢复和剪贴板回填。 |
| [poc/wechat-header-ocr/](poc/wechat-header-ocr/) | 微信窗口定位、标题栏裁剪、OCR 与输入区变化检测。 |
| [typeriary_windows (1).md](typeriary_windows%20%281%29.md) | Windows MVP 的技术设计与分阶段开发方案。 |

## 测试与开发

在仓库根目录分别运行 MVP 与隐私网关的测试。

```powershell
cargo test --manifest-path mvp/Cargo.toml
cargo test --manifest-path poc/privacy-gateway/Cargo.toml
```
