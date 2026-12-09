# Typeriary

Typeriary 是面向 Windows 10/11 的本地优先工作记忆工具。它在后台收集输入法上屏并按回车提交的文字，连同应用、窗口和可识别的联系人一起保存在本机。你可以用关键词找回一段工作记录，也可以让 AI 根据脱敏后的记录生成日报、周报或交接文档。使用小狼毫（Weasel）时，还可以边输入边看译文，在原输入框发送原文或译文。

## 安装与启动

**预编译版**适用于 Windows 10/11 x86_64。在对应 tag 的 Release 下载 `typeriary-windows-x86_64.zip` 与 `SHA256SUMS.txt`，用 `Get-FileHash -Algorithm SHA256 .\typeriary-windows-x86_64.zip` 对照清单中同名文件的哈希，通过后解压并运行 `typeriary-gui.exe`。桌面窗口使用 WebView2 Runtime。[下载 GitHub Release](https://github.com/hohohin/typeriary/releases)

**一键安装**可在源码仓库根目录运行以下任一命令。脚本将两个 exe 安装到 `%LOCALAPPDATA%\Typeriary\bin`，并幂等更新当前用户 PATH。`-InstallDir` 可指定其他位置，卸载时传入相同位置。卸载移除两个程序及其 PATH 项，个人数据保存在数据目录中。

```powershell
.\packaging\install.ps1                  # 最新正式发布，下载并校验 SHA-256
.\packaging\install.ps1 -Version v0.9.0  # 对应 tag 发布后可用
.\packaging\install.ps1 -FromLocal       # 使用当前工作区构建并安装
.\packaging\install.ps1 -Uninstall       # 卸载
```

**从源码运行**需 Rust 1.90.0（MSVC）、Visual Studio C++ 构建工具与 Windows SDK。在工作区根目录打开 PowerShell：

```powershell
cargo build --release --bin typeriary-gui --bin typeriary
cargo run --release --bin typeriary-gui
```

构建产物在 `.\target\release\`。控制面板默认启动采集，`typeriary gui --no-daemon` 仅打开面板。v0.9 RC 的 B、C1、C2 由并行轨道提供。下文标为集成版的功能需要包含相应轨道的构建，可用 `typeriary --help` 核对命令。[各轨道变更](CHANGELOG.md)

## 免模型验证

无需下载默认模型约 **6.6 GB** 的权重。CLI 的离线 Mock 能从合成输入走完导入、检索、脱敏、入队和报告生成；选择兼容 API 也可以使用同一链路。安装后在 PowerShell 运行以下示例。从源码构建且未安装时，可先执行 `Set-Alias typeriary (Resolve-Path .\target\release\typeriary.exe).Path`。

```powershell
$demoDir = Join-Path $env:TEMP ("typeriary-demo-" + [guid]::NewGuid())
$null = New-Item -ItemType Directory -Path $demoDir
$fixture = Join-Path $demoDir 'capture.ndjson'
$event = '{"type":"commit","timestamp_ms":1000,"data":{"session_id":1,"text":"Review the release checklist","reason":"SendClear","origin":"Typing","context":{"process_name":"editor.exe","window_title":"Demo"}}}'
[IO.File]::WriteAllText($fixture, $event + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
typeriary --data-dir $demoDir import-ndjson $fixture
typeriary --data-dir $demoDir stats
typeriary --data-dir $demoDir recall "release"
$previousKey = $env:TYPERIARY_VAULT_KEY
try {
    $env:TYPERIARY_VAULT_KEY = typeriary generate-vault-key
    typeriary --data-dir $demoDir compile --perspective daily --register-peers
} finally {
    $env:TYPERIARY_VAULT_KEY = $previousKey
}
```

在这个一次性目录中应看到 `inserted` 为 1、检索命中示例文本，并生成日报。示例仅为这次验证生成临时密钥；使用已有假名库时必须沿用原有密钥。若选择真实推理，在面板设置兼容 API 地址、模型和 API Key，测试连接后执行「开始分析」。

## 日常使用

1. 在 **采集与小狼毫** 安装 Weasel 或部署已有小狼毫插件。雾凇拼音可单独安装。B 集成版在没有 `git.exe` 或克隆失败时回退到 HTTPS ZIP，也支持 `TYPERIARY_RIME_ICE_URL` 指向离线 ZIP 或已解包目录。
2. 用 `Win+Space` 切换到小狼毫，在其他应用输入一句话并回车。进入 **记忆库与日志导入** 搜索刚输入的关键词。
3. 使用本机推理时，在 **模型配置与分析** 检查 Ollama。默认地址为 `http://127.0.0.1:11434`，默认模型为 `qwen3.5:9b`。B 提供基于物理内存的模型档位建议。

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
- 集成版桌面内嵌 `/recall` HUD。按 **`Alt+Shift+Space`** 打开检索浮窗，载入最新记忆，可将选中的记录粘贴回原输入框。独立命令 `typeriary hud` 默认载入最近 200 条有效记忆，库为空时显示示例。

## 常用 CLI

下表用 `typeriary` 表示已加入 `PATH` 的命令。在仓库根目录也可以将它替换为 `.\target\release\typeriary.exe`。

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

CLI 的 `compile` 需要库中已有有效记忆。Track A 基线 CLI 从 `TYPERIARY_VAULT_KEY` 读密钥；C1 集成版也可读取本地受保护的 `vault.key`。默认使用离线 Mock。要调用实际模型，可提供 `--endpoint`（含 API 前缀的兼容服务基础地址）和 `--model`，或在 C1 集成版使用 `--use-config` 读取面板中已保存的模型设置。

## Agent 接入与桌面治理

在集成版运行 `typeriary doctor --json` 检查 Weasel/Rime、数据库、密钥状态和模型后端。控制面板的 Ollama 硬件提示给出物理内存与推荐档位。`typeriary stats --json` 和 `typeriary recall --json "发布清单"` 便于脚本读取。MCP 客户端可用 `typeriary` 加参数 `["mcp"]` 启动 stdio 服务，初始化后从 `tools/list` 发现可用工具。[Agent 指南](AGENTS.md) · [安装与接入 Skill](skills/typeriary/SKILL.md)

C2 的单实例控制面板支持最小化到系统托盘、开机自启和内嵌检索浮窗。可从治理面板登记或遗忘假名、删除单条提交、设置保留天数以在启动时清理过期记忆，也可配置进程黑名单和应用适配文件。删除提交或遗忘映射后，备份与已有报告仍可能含原文。[本地数据边界](SECURITY.md)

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
| [mvp/](mvp/) | 桌面控制面板、CLI、后台、记忆库与实时翻译 |
| [poc/capture-win/](poc/capture-win/) | Windows UIA 采集、应用适配与门控 |
| [poc/privacy-gateway/](poc/privacy-gateway/) | 脱敏、假名库、队列和模型编译 |
| [poc/hud-win/](poc/hud-win/) | Windows 检索浮窗与回填 |
| [poc/wechat-header-ocr/](poc/wechat-header-ocr/) | 微信窗口、裁剪与 OCR |
| [ARCHITECTURE.md](ARCHITECTURE.md) | 数据流与运行边界 |
| [AGENTS.md](AGENTS.md) · [CLAUDE.md](CLAUDE.md) | 开发及本机操作规范 |
| [docs/protocols/](docs/protocols/) | Rime、HTTP、存储及适配器协议 |
| [docs/archive/legacy-design-v0.1.md](docs/archive/legacy-design-v0.1.md) | v0.1 历史设计归档 |
| [skills/typeriary/SKILL.md](skills/typeriary/SKILL.md) | 可随发布包交付的 Agent Skill |
| [packaging/install.ps1](packaging/install.ps1) · [.github/workflows/](.github/workflows/) | Windows 安装、CI 与发布 |
| [SECURITY.md](SECURITY.md) | 隐私边界与私密漏洞披露 |
| [CONTRIBUTING.md](CONTRIBUTING.md) | 贡献流程与 PR 检查清单 |
| [CHANGELOG.md](CHANGELOG.md) · [LICENSE](LICENSE) | 版本变更与 MIT 许可证 |

## 工作区测试

```powershell
cargo check --workspace --all-targets
cargo test --workspace
```
