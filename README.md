# Typeriary

Typeriary 是面向 Windows 10/11 的本地优先工作记忆与实时翻译工具。它在后台收集输入法上屏并按回车提交的文字，连同应用、窗口、可识别的联系人与可编辑焦点停留时长一起保存在本机。你可以用关键词找回一段工作记录，也可以让 AI 根据脱敏后的记录生成日报、周报或交接文档。使用小狼毫（Weasel）时，还可以边输入边看译文，在原输入框发送原文或译文。

## 快速上手（3 步开箱）

适用环境：Windows 10/11（x86_64），系统需具备 WebView2 Runtime（Windows 11 默认自带）。[下载 GitHub Release](https://github.com/hohohin/typeriary/releases) · [版本变更](CHANGELOG.md)

1. **下载并启动**：在 [GitHub Releases](https://github.com/hohohin/typeriary/releases) 下载最新正式版 `typeriary-windows-x86_64.zip`，解压后直接双击 `typeriary-gui.exe` 打开本地记忆控制台；或在源码仓库根目录运行 `.\packaging\install.ps1` 自动下载校验、安装至 `%LOCALAPPDATA%\Typeriary\bin`、加入当前用户 `PATH` 并创建「开始菜单 → Typeriary」快捷方式。
2. **连通输入采集**：在控制台进入 **输入法与采集**，按页面引导安装小狼毫（Weasel）、雾凇拼音（可选）与万象语法模型（可选，用于长句与上下文候选优化），点击 **部署 / 重装插件**（默认即启用横排候选条）。按 `Win+Space` 切换到小狼毫，在任意输入框打一句文字并按回车，回到控制台看到「已收到事件」增加即完成连通。
3. **体验复盘、检索与翻译**：
   - 在 **模型配置** 按本机内存建议选择本地 Ollama 千问预设（如 `qwen3.5:9b` 或轻量 `qwen3.5:4b`）一键拉取，或切到 **自定义 API（OpenAI 兼容）** 填写接口地址、模型与密钥。
   - 打开 **记忆库 → 复盘**，选择分析视角与时间范围（今日 / 昨日 / 近 7 天 / 全部），点击 **开始分析**；报告生成后可直接切换预览/编辑，并一键复制纯文本或 Markdown。
   - 随时按 **`Alt+Shift+Space`** 呼出全局记忆检索浮窗（Recall HUD）回填历史记录；需要边打边译时，在 **实时翻译** 开启悬浮发送条即可。

## 核心功能

### 输入采集、停留追踪与窗口语境

默认的混合采集模式（`rime-hybrid`）以小狼毫 Lua 插件为主。插件通过 Windows 命名管道（Named Pipe）`\\.\pipe\typeriary-rime-v1` 传送上屏文本、退格、粘贴提示、清空和回车等事件。采集后台按当前窗口与控件作用域在内存中暂存近期草稿，切换应用后切回仍可继续编辑；普通回车提交时作为有效提交写入记忆库，取消或显式清空会丢弃未提交草稿。

Windows UI 自动化（UIA）同时跟踪前台焦点，识别应用、窗口标题及可用的文件名或标签页，并记录可编辑焦点的独立停留记录（`focus_dwells`，系统键鼠空闲满 5 分钟自动截断回溯）。微信 4.x 在混合模式下使用 `header_only` OCR，只识别会话标题。钉钉通过窗口标题及 Qt 聊天标题栏识别联系人或群名。

UIA 还为语音上屏、粘贴等批量输入提供补采。观察到批量输入且输入框随后清空时，采集后台会筛选至少含两个有效字符的提交，并与近期小狼毫事件去重。需要使用旧版 UIA 与微信视觉 OCR 采集时，可切换到兼容采集模式（`legacy`）。

### 小狼毫输入与流式翻译

控制面板在 **输入法与采集 → 输入体验与纠错** 中默认通过 `weasel.custom.yaml` 开启**横排候选条**（不覆盖用户手动配置），并提供**万象中文语法模型（`wanxiang-lts-zh-hans.gram`，约 366 MB）**的一键下载与 `librime-octagram` 上下文挂载（支持 `TYPERIARY_RIME_GRAMMAR_URL` 指向离线文件）。全拼的 Lua 纠错器会先查原拼写，已有整段词组或精确英文候选时保留原候选，否则尝试为错序（`adzi → dazi`）、漏打（`ceng → cheng`）、多打重复/误触键（`nihaoo → nihao`）与邻键误触补充候选。平翘舌、前后鼻音、`n/l` 等模糊音可按组调整，标点可设为直接上屏。

在 **实时翻译** 勾选「启用实时翻译与悬浮发送条」并保存。翻译默认关闭，启用后默认中英自动互译、回车发送原文，也支持按快捷键粘贴文本后即时出译。两种翻译后端都能在请求完成前显示已返回的译文：

- **本地 Ollama** 使用原生 `/api/chat`，按 NDJSON 文本片段更新译文，支持模型预热与上下文复用。启用「实时翻译思考精翻」时，输入停顿先给出完整快翻供立即发送，继续停顿达到设定时长后自动执行思考精翻。
- **OpenAI 兼容 API** 在配置的基础地址后追加 `/chat/completions`，按 SSE 文本片段更新译文。翻译可复用分析模型，也可单独指定端点和模型。

翻译悬浮条（Translate HUD）根据 `Weasel` 候选窗、光标选区或 UIA 控件矩形自动定位，避让窗口类名为 `Weasel` 的候选框，绝不抢占输入框焦点，支持多屏高 DPI 与系统深浅色自适应。拖动悬浮条可钉住位置，也可随时恢复自动跟随或从悬浮条菜单按对话静音/暂停翻译。

### 记忆库、隐私锁与全局检索浮窗

控制台 **记忆库** 分为 **复盘**、**隐私词表**、**记忆检索** 三个栏目：

- **复盘**：按会话整理本地时区 **今日 / 昨日 / 近 7 天 / 全部** 的有效提交与停留汇总，经本地隐私网关脱敏入队后再交给所选模型。支持 **每日复盘**（按「主要做了什么」「遇到了什么问题」「支线内容」归纳）、**周报** 与 **交接文档** 三种分析视角，可分别自定义 Prompt；使用本地 Ollama 时可直接在复盘页开关「复盘思考模式」。报告区支持预览/编辑切换、恢复原稿、一键 **复制纯文本** 或 **复制 Markdown**，并在「本地隐私审计 Diff」中查看脱敏位置、掩码及规则。
- **隐私词表**：登记受保护的人物、项目规范名及其别名，出站编译前自动替换为可还原假名代号（如 `[P1]`、`[PROJ_1]`），报告返回本机后再还原；随时可单独遗忘映射。
- **记忆检索与全局检索浮窗**：可在控制台按关键词、联系人、应用检索有效提交，并管理自动保留天数、历史清理与 NDJSON 导入。全局按 **`Alt+Shift+Space`** 呼出内嵌记忆检索浮窗（Recall HUD），实时载入最新有效记忆并将选中记录回填至原输入框。独立命令 `typeriary hud` 默认载入最近 200 条有效记忆，库为空时显示示例。
- **隐私门控与记忆库隐私锁**：小狼毫与 UIA 共用隐私门控，通过密码框标记（`IsPassword`）、进程黑名单（`blocked_processes`）、高权限窗口与自排除检查跳过敏感输入。可选开启的 **记忆库隐私锁** 采用本地 `PBKDF2-SHA256` 校验口令，开启后控制台启动或最小化到托盘自动上锁，锁定时阻止查阅记忆、复盘报告与隐私词表并暂停检索浮窗，同时后台采集保持运行。

## 常见问题（FAQ）

- **Windows SmartScreen 提示「已保护你的电脑」怎么放行？**
  当前发行包暂未附带商业代码签名证书，首次运行未签名 exe 时 Windows SmartScreen 可能会拦截。建议先按下方「进阶安装与免模型验证」对照 `SHA256SUMS.txt` 核验压缩包哈希一致，再点击弹窗中的 **「更多信息」→「仍要运行」** 即可放行。
- **安装小狼毫后为什么要注销 / 重新登录或切换输入法？**
  小狼毫（Weasel）是 Windows TSF 输入法服务，首次安装注册系统组件后，部分系统需注销并重新登录 Windows 才会将其加载到输入法列表；就绪后按 `Win+Space`（或点击任务栏语言图标）切换到「小狼毫」即可。
- **为什么后台采集已启动，却没有记录到我打的字？**
  默认混合采集模式（`rime-hybrid`）依赖小狼毫插件回传打字事件。如果尚未部署插件，或当前未使用小狼毫打字，后台仅会通过 UIA 补采粘贴和语音等批量输入（控制台侧栏也会提示未连小狼毫）。请前往 **输入法与采集** 完成部署，并按 `Win+Space` 切到小狼毫输入一句后回车验证；此外密码框与进程黑名单中的输入会被隐私门控主动丢弃。
- **为什么开启了实时翻译却没有弹出翻译悬浮条？**
  翻译悬浮条（Translate HUD）依赖小狼毫插件实时传回草稿事件。请确认：① 已在 **输入法与采集** 部署插件且后台采集运行中；② 已用 `Win+Space` 切换到小狼毫输入（或按粘贴快捷键触发）；③ 在 **实时翻译** 已勾选「启用实时翻译与悬浮发送条」并保存，且当前对话未被静音或暂停。
- **本地模型约 6.6 GB 太大，或电脑没有独立显卡怎么办？**
  无需强行拉取 9B 模型。在 **模型配置** 中，16 GB 以下内存或轻薄本可选择轻量预设 **`qwen3.5:4b`**（约 3.4 GB），或直接切换到 **自定义 API（OpenAI 兼容）** 接入阿里云百炼、DeepSeek、OpenAI 等远端服务；仅体验验证全链路也可使用下方的免模型离线 Mock。
- **忘记记忆库隐私锁密码怎么恢复？**
  口令仅以 `PBKDF2-SHA256` 哈希保存在本机数据目录的 `config.json` 中（默认 `%USERPROFILE%\.typeriary\config.json`）。完全退出 Typeriary（包含系统托盘图标）后，用文本编辑器打开 `config.json`，删除整个 `"privacy_lock"` 字段并保存，重新启动即可解锁访问，**已有记忆、复盘报告与隐私词表都会保留**。

## 进阶安装与免模型验证

### 手动下载校验与脚本参数

在对应 tag 的 Release 下载 `typeriary-windows-x86_64.zip` 与 `SHA256SUMS.txt`，运行 `Get-FileHash -Algorithm SHA256 .\typeriary-windows-x86_64.zip` 对照清单中同名文件的哈希一致后解压。

在仓库根目录可通过 `packaging/install.ps1` 管理本机用户级安装。默认拉取最新正式发布，将 `typeriary.exe` 与 `typeriary-gui.exe` 安装到 `%LOCALAPPDATA%\Typeriary\bin`，幂等更新当前用户 `PATH`，并创建开始菜单快捷方式；`-InstallDir` 可指定目录（卸载时传入相同目录），卸载不会删除个人数据目录：

```powershell
.\packaging\install.ps1                  # 默认拉取最新正式发布，校验 SHA-256 并创建开始菜单快捷方式
.\packaging\install.ps1 -Version v0.9.7  # 指定已发布的版本 tag
.\packaging\install.ps1 -NoShortcut      # 安装时跳过创建开始菜单快捷方式
.\packaging\install.ps1 -FromLocal       # 使用当前工作区构建并安装
.\packaging\install.ps1 -Uninstall       # 卸载程序、PATH 项与开始菜单快捷方式
```

**从源码构建与运行**需 Rust 1.90.0（MSVC）、Visual Studio C++ 构建工具与 Windows SDK。在工作区根目录打开 PowerShell：

```powershell
cargo build --release --bin typeriary-gui --bin typeriary
cargo run --release --bin typeriary-gui
```

构建产物在 `.\target\release\`。启动控制台默认附带后台采集，`typeriary gui --no-daemon` 仅打开控制台。可用 `typeriary --help` 核对当前构建支持的子命令。

### 免模型验证

无需下载本地模型权重。CLI 的离线 Mock 能从合成输入走完导入、检索、脱敏、入队和复盘报告生成；选择兼容 API 也可以使用同一链路。安装后在 PowerShell 运行以下示例（从源码构建且未安装时，可先执行 `Set-Alias typeriary (Resolve-Path .\target\release\typeriary.exe).Path`）：

<details>
<summary>展开免模型离线 Mock 验证脚本（PowerShell）</summary>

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

</details>

在这个一次性目录中应看到 `inserted` 为 1、检索命中示例文本，并生成日报。示例仅为这次验证生成临时密钥；使用已有假名库时必须沿用原有密钥。若选择真实推理，在控制台设置本地 Ollama 或兼容 API 并测试连接后，到 **记忆库 → 复盘** 点击「开始分析」。

## 常用 CLI

下表用 `typeriary` 表示已加入 `PATH` 的命令。在仓库根目录也可以将它替换为 `.\target\release\typeriary.exe`。

| PowerShell 示例 | 用途 |
| --- | --- |
| `typeriary gui` | 打开本地记忆控制台。加 `--no-daemon` 可只开控制台，加 `--browser` 可使用默认浏览器。 |
| `typeriary daemon` | 单独启动采集后台，按 `Ctrl+C` 停止。加 `--capture-mode legacy` 可运行兼容采集模式。 |
| `typeriary stats` | 查看已存储和仍有效的提交数、停留会话数、联系人数量及各应用的提交数。 |
| `typeriary recall "发布清单" --limit 5` | 搜索有效提交。也可以单独用 `--peer` 或 `--app` 筛选。 |
| `typeriary compile --perspective daily --register-peers --audit` | 登记本次记录中的联系人，输出日报 Markdown，并将脱敏审计写到标准错误。其他分析视角为 `weekly` 和 `handoff`。 |
| `typeriary hud` | 启动全局记忆检索浮窗的快捷键监听。 |
| `$env:TYPERIARY_VAULT_KEY = typeriary generate-vault-key` | 首次为新假名库生成密钥并设为当前会话环境变量。后续使用同一份密钥。 |
| `typeriary import-ndjson .\capture.ndjson` | 将已有采集日志导入记忆库。文件名换成实际日志路径。 |

CLI 的 `compile` 需要库中已有有效提交；未设置 `TYPERIARY_VAULT_KEY` 时可读取同数据目录下的本地 `vault.key`。默认使用离线 Mock，要调用实际模型可提供 `--endpoint` 和 `--model`，或使用 `--use-config` 读取控制台中已保存的模型设置。

## Agent 接入与桌面治理

运行 `typeriary doctor --json` 可检查 Weasel/Rime、数据库、密钥状态和模型后端。控制台的 Ollama 硬件提示给出物理内存与推荐档位。`typeriary stats --json` 和 `typeriary recall --json "发布清单"` 便于脚本读取。MCP 客户端可用 `typeriary` 加参数 `["mcp"]` 启动 stdio 服务，初始化后从 `tools/list` 发现可用工具。[Agent 指南](AGENTS.md) · [项目总控](PROJECT.md) · [安装与接入 Skill](skills/typeriary/SKILL.md)

单实例本地记忆控制台支持系统深浅色切换、最小化到系统托盘、开机自启、内嵌检索浮窗与记忆库隐私锁。雾凇拼音可单独安装，缺少 `git.exe` 或克隆失败时自动回退到 HTTPS ZIP，也支持 `TYPERIARY_RIME_ICE_URL` 指向离线 ZIP 或已解包目录；万象中文语法模型支持一键安装及 `TYPERIARY_RIME_GRAMMAR_URL` 离线源（CLI 可用 `typeriary rime install-grammar`）。可在控制台登记或遗忘假名、删除单条提交、设置保留天数以在启动时清理过期记忆，也可配置进程黑名单和自定义应用语境适配器文件。删除提交或遗忘映射后，备份与已有复盘报告仍可能含原文。[本地数据边界](SECURITY.md)

## 数据存储与隐私边界

默认数据目录为 `%USERPROFILE%\.typeriary\`，可用 `--data-dir DIR` 指定其他目录。文件随相应功能创建。

| 文件 | 保存内容 |
| --- | --- |
| `config.json` | 控制台、模型、翻译及记忆库隐私锁口令校验配置。Windows 使用 DPAPI 加密保存自定义分析及翻译 API Key。 |
| `memory.sqlite3` | SQLite WAL 数据库，保存有效提交原文、应用与窗口语境、联系人、停留记录及复盘报告。 |
| `vault.sqlite3` | 用 AES-256-GCM 加密的实体规范名和别名。编译前将已登记实体替换为假名代号，读取详细报告时在本机还原。 |
| `queue.sqlite3` | 隐私网关的脱敏编译任务、执行状态及结果。 |
| `vault.key` | 控制台优先使用 `TYPERIARY_VAULT_KEY`，未设置时从此文件读取或为新库生成密钥。 |

隐私网关用本地正则与熵检测识别疑似凭据等敏感片段，命中后替换为 `[SECRET]`，在本地报告中也保留掩码。假名库支持按代号、名称或别名遗忘实体。遗忘会删除该实体的假名映射，采集原文仍在记忆库中。操作示例见[隐私网关说明](poc/privacy-gateway/README.md)。

本地模型和输入法资源就绪后，采集、检索、复盘和翻译均可在本机离线运行。选用远程端点时，隐私复盘会发送经过上述规则处理的会话。**远程实时翻译会直接发送待译草稿原文**，包括尚未按回车提交的文字。

## 仓库结构

| 路径 | 内容 |
| --- | --- |
| [mvp/](mvp/) | 本地记忆控制台、CLI、采集后台、记忆库与实时翻译 |
| [poc/capture-win/](poc/capture-win/) | Windows UIA 采集、应用语境适配器与隐私门控 |
| [poc/privacy-gateway/](poc/privacy-gateway/) | 脱敏、假名库、口令校验、队列和模型编译 |
| [poc/hud-win/](poc/hud-win/) | Windows 记忆检索浮窗与回填 |
| [poc/wechat-header-ocr/](poc/wechat-header-ocr/) | 微信窗口、裁剪与 OCR |
| [PROJECT.md](PROJECT.md) · [GLOSSARY.md](GLOSSARY.md) | 当前进展、关键约定、领域索引与领域术语表 |
| [ARCHITECTURE.md](ARCHITECTURE.md) | 系统架构、数据流与运行边界 |
| [AGENTS.md](AGENTS.md) · [CLAUDE.md](CLAUDE.md) | 开发原则、文档维护及本机操作规范 |
| [docs/REUSE-INDEX.md](docs/REUSE-INDEX.md) · [docs/UI-DESIGN-SPEC.md](docs/UI-DESIGN-SPEC.md) | 跨模块公共复用入口速查与 UI/动效设计验收规范 |
| [docs/protocols/](docs/protocols/) | Rime、HTTP、存储及适配器协议 |
| [docs/archive/](docs/archive/) | 历史里程碑归档与 v0.1 早期设计 |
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
