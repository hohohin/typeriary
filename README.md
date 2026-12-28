<div align="center">

# Typeriary

**面向 Windows 10/11 的本地优先工作记忆与实时翻译工具**

把每次真正发送出去的文字变成可找回的本机记忆，让复盘与双语沟通悄然完成。

[![Release](https://img.shields.io/github/v/release/hohohin/typeriary?style=flat-square&label=Release)](https://github.com/hohohin/typeriary/releases)
[![Windows CI](https://img.shields.io/github/actions/workflow/status/hohohin/typeriary/ci.yml?branch=dev&style=flat-square&label=Windows%20CI)](https://github.com/hohohin/typeriary/actions)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D4?style=flat-square)](#3-步开箱上手)
[![Rust](https://img.shields.io/badge/Rust-1.90.0-CE422B?style=flat-square)](rust-toolchain.toml)
[![License](https://img.shields.io/badge/License-MIT-2EA043?style=flat-square)](LICENSE)

[3 步开箱上手](#3-步开箱上手) · [核心能力](#核心能力) · [数据流与隐私边界](#数据流与隐私边界) · [常见问题](#常见问题) · [命令行与 MCP](#命令行与-mcp) · [进阶安装与开发](#进阶安装与开发)

</div>

---

Typeriary 在 Windows 后台安静记录经输入法确认上屏并按回车发送的工作文字，连同应用、窗口、联系人语境及专注停留时长保存在本机。所有推理请求统一走 OpenAI 兼容 `/v1` 接口：**内置按需托管的 `llama-server`（`Qwen3.5 9B/4B`）、经核实的本机 `/v1` 服务（如本机 Strata），以及仅供脱敏复盘使用的公网 HTTPS `/v1` 接口**。需要跨语种交流时，小狼毫输入伴随悬浮翻译条提供选词后防误触的边打边译，默认走已验证的本机模型，也可独立切换至内置的 3 个官方 HTTPS 云端链路（火山豆包 / DeepSeek / 智谱 GLM，停顿 >1000 ms 单段直译且出站前拦截凭据/秘密），不抢焦点、不污染 `Win+V` 剪贴板历史。

## 30 秒看懂核心能力

| 模块 | 解决什么问题 | 关键体验 |
| --- | --- | --- |
| **无感工作记忆与停留追踪** | 聊天、文档、工具里的产出事后找不到、每天做了什么想不起 | 小狼毫（Weasel）Lua 管道 + UIA 补采粘贴/语音，记录可编辑焦点 `focus_dwells` 停留时长，按 `Alt+Shift+Space` 秒搜回填 |
| **本地隐私网关、分层摘要与自动复盘** | 想让大模型帮写日报/周报/交接，但不想把密钥、真实人名和项目名裸发云端 | 本机正则/高熵脱敏（`[SECRET]`）+ AES-256-GCM 假名库（`[P1]`/`[PROJ_1]`）出站替换与本机还原；支持脱敏后上下文预算校验、长范围分层摘要与证据回查，以及默认关闭的每日自动复盘 |
| **小狼毫精装、离线语音与边打边译** | 原版小狼毫横排/纠错不顺手，语音依赖系统云端，切换翻译软件打断输入心流 | 一键部署横排候选条、全拼多/漏/错序纠错、万象语法模型与长按右 `Alt` 本地 `sherpa-onnx` 离线语音输入；悬浮翻译条**仅在选词上屏后触发翻译**，默认走已验证本机模型（支持快翻/思考精翻），也可选内置官方云端链路（火山豆包 / DeepSeek / 智谱 GLM，单段直译 + 本机秘密拦截） |

## 数据流与隐私边界

```mermaid
flowchart LR
    subgraph Local["本机控制与数据边界（100% 留在本机）"]
        IME["小狼毫 Lua + UIA + 本地语音 + 微信标题 OCR"] --> Gate["隐私门控（密码框 / 黑名单 / 高权限 / 自排除）"]
        Gate --> DB[("memory.sqlite3 + FTS5")]
        DB --> Recall["Recall HUD（Alt+Shift+Space · 隔离 Win+V）"]
        Draft["实时翻译草稿（仅已选词或粘贴）"] --> VerifiedLocal["已验证本机 /v1 目标（内置 llama-server / 本机 Strata）"]
        DB --> Vault["隐私网关 + AES-256-GCM 假名库 + 上下文预算"]
        Vault --> BuiltinReview["内置 llama-server / 本机 /v1（全本机）"]
        BuiltinReview --> Report["本机还原报告（[SECRET] 保留掩码）"]
    end

    subgraph Outbound["可选远端出站边界（仅脱敏复盘）"]
        Vault -. "已脱敏会话 + 假名（公网 HTTPS /v1）" .-> RemoteCompile["公网 HTTPS /v1（仅限复盘）"]
        RemoteCompile -. "脱敏结构化结果" .-> Report
    end
```

> [!IMPORTANT]
> **出站边界一言以蔽之**：**实时翻译严格仅使用已验证的本机模型**（内置按需 `llama-server` 的 `Qwen3.5 9B/4B` 或经核实身份与请求记录策略的本机 `/v1` 服务如 Strata），独立远程翻译 API 已彻底移除，未提交草稿绝不会发送至公网。**公网 HTTPS `/v1` 接口仅用于经本地隐私网关脱敏后的复盘分析**，凭据与已登记实体出站前必经 `[SECRET]` 与假名替换；主引擎切为公网复盘时，实时翻译继续复用上次已确认的本机目标（若无则自动暂停）。

## 3 步开箱上手

适用环境：**Windows 10 / 11（x86_64）**，系统需具备 WebView2 Runtime（Windows 11 默认自带）。[下载 GitHub Release](https://github.com/hohohin/typeriary/releases) · [版本变更](CHANGELOG.md)

1. **下载与启动**
   在 [GitHub Releases](https://github.com/hohohin/typeriary/releases) 下载最新 **`Typeriary-Setup-<version>-x64.exe`** 一键安装（自动静默清理散落的旧绿色版残留与失效 `PATH`/自启项，完整保留全部历史记忆、隐私词表与已下载模型；安装后可在控制台 **`软件更新`** 标签页自动检测并后台校验 GitHub Release 新版本，仅在你点击「立即重启更新」时执行升级）。
   也可以下载 `typeriary-windows-x86_64.zip` 解压即用，或直接在 PowerShell 运行安装脚本：
   ```powershell
   .\packaging\install.ps1
   ```
2. **部署小狼毫并完成连通测试**
   打开控制台 **输入法与采集**，按引导安装小狼毫（Weasel）、可选安装雾凇拼音、万象中文语法模型与本地离线语音模型（长按右 `Alt` 语音输入），点击 **部署 / 重装插件**（默认启用横排候选条）。按 `Win+Space` 切换到小狼毫，在任意输入框打一句文字并按回车，控制台「已收到事件」数字增加即完成连通。
3. **接通 `/v1` 模型并体验复盘、检索与翻译**
   - 在 **模型配置** 三态面板中按需选择：
     - **内置模型（`builtin_local`）**：根据 64 位 DXGI / NVML / Vulkan / CPU 硬件探测建议，一键下载校验内置 `llama-server` 与 `qwen3.5-9b`（或轻量 `qwen3.5-4b`）至独立 `<llm_root>`，或用 `typeriary llm import --path <gguf-path>` 离线导入本地 GGUF 文本权重；按空闲时长（默认 10 分钟）自动休眠释放资源。
     - **本机引擎（`external_local`）**：主动探测并连接本机已部署的 `/v1` 服务（如本机 Strata，不扫描局域网、不附带密钥），校验本机身份与请求记录策略后启用。
     - **远程 API（`remote_api`）**：配置公网 HTTPS `/v1` 接口（DPAPI 加密且绑定来源），**仅供脱敏复盘使用**；实时翻译继续绑定已验证本机目标。
   - 在 **记忆库 → 复盘** 选择「今日 / 昨日 / 近 7 天 / 全部」与视角，点击 **开始分析**（支持长范围分层摘要、覆盖缺口提示、以及默认关闭的每日自动复盘）；生成后可切换 **预览 / 编辑** 并一键 **复制纯文本** 或 **复制 Markdown**。
   - 全局按 **`Alt+Shift+Space`** 随时呼出记忆检索浮窗回填历史记录；在 **实时翻译** 勾选启用悬浮发送条即可边打边译。

## 核心能力

### 1. 输入采集、离线语音与焦点语境
- **混合采集链路（`rime-hybrid`）**：小狼毫插件 `typeriary_capture.lua` 通过受当前用户 DACL 保护的命名管道 `\\.\pipe\typeriary-rime-v1` 传送上屏、粘贴、退格、组词状态与回车事件。切换窗口或联系人后，未发送草稿会在内存中按作用域暂存，切回即恢复。
- **跨应用补采、停留统计与本地离线语音**：UIA 负责批量输入补采与焦点停留追踪（`focus_dwells`，系统键鼠空闲满 5 分钟自动截断回溯）。小狼毫激活态纯长按右 `Alt`（阈值 0–5000 ms 可调）调用本地 `sherpa-onnx` SenseVoiceSmall int8 完成纯内存离线语音识别并直接上屏（零音频临时文件、不依赖 `Win+H` 或网络代理）。微信 4.x 通过仅裁剪标题栏的高权限隔离 OCR 识别联系人，钉钉通过 Qt 标题栏解析联系人/群名。

### 2. 小狼毫输入精装与本机实时翻译悬浮条
- **不改习惯、少敲错字**：部署时通过 `weasel.custom.yaml` 默认开启**横排候选条**（已有手动配置不覆盖），支持萤光派对单行/双层真胶囊外观与小狼毫默认外观切换；支持一键流式安装**万象中文语法模型**（`wanxiang-lts-zh-hans.gram`）增强长句语境命中；Lua 纠错器仅在原拼音无整句直出时介入错序、漏打与多打连按/邻键误触补全。
- **选词后再译、组词自动冻结**：`typeriary_capture.lua` 实时同步组词状态（辅以可见 `Weasel` 候选框探测兜底）。**只要还在候选框内打拼音选词、未按数字/空格确认上屏，就不会读取行内预编辑拼音、不弹窗、不启动防抖或思考精翻**；上屏选词并收起候选框后才开始计时翻译，英文直打（无候选窗）照常即时翻译。
- **统一 `/v1` 两阶段快翻 + 思考精翻**：翻译严格仅调用已验证本机目标（`VerifiedLocalTarget`）的 `/v1/chat/completions` SSE 流式接口。开启思考精翻时，先迅速输出可直接发送的快译结果，继续停顿达到设定时长后自动升级为思考精翻版本；复盘执行期间跨进程租约自动暂停翻译，外部服务忙碌时仅保留最新有效草稿。悬浮条通过 `WS_EX_NOACTIVATE` 保持永不抢焦点、自动避让 Weasel 候选框、支持拖动/钉住/按对话静音。

| 推理用途 | 内置模型（`builtin_local`） | 外部本机 `/v1`（`external_local`） | 公网 HTTPS `/v1`（`remote_api`） |
| --- | --- | --- | --- |
| **隐私复盘（默认先经网关）** | 100% 本机离线，支持按需唤醒与空闲休眠 | 仅发往经校验的本机服务，先经隐私网关脱敏 | 仅发送 `[SECRET]` 与假名替换后的脱敏文本 |
| **实时翻译（悬浮发送条）** | 100% 本机离线，支持两阶段快翻/精翻 | 核验本机身份与请求记录策略后使用（开启正文记录时阻断） | **禁止使用**（沿用上次已验证本机目标；无则暂停） |

### 3. 记忆库工作台、分层摘要、自动复盘与隐私锁
- **三大栏目协同**：**复盘**（本地时区今日/昨日/近 7 天/全部、每日复盘/周报/交接三视角自定义 Prompt、脱敏后上下文预算校验与建议范围、长范围分层摘要与证据回查、可选默认关闭的每日自动复盘与手动补做、可编辑报告与双格式复制、本地隐私审计 Diff）、**隐私词表**（登记/遗忘人物与项目及其别名）、**记忆检索**（FTS5 trigram + 短词回退分页搜索、单条删除、按保留天数联动清理队列、NDJSON 导入）。
- **记忆库隐私锁与双端隔离**：支持设置 `PBKDF2-SHA256` 记忆锁，最小化到托盘或重启自动上锁；连续 5 次输错触发持久化指数冷却（429），锁定期间阻断受保护控制面与检索浮窗（423），同时保持后台采集与已启用的每日自动复盘运行（解锁后可见报告）。回填剪贴板时自动写入系统隐私标志，**不会污染 `Win+V` 剪贴板历史或云剪贴板**。

## 数据存储与隐私边界

默认数据目录为 `%USERPROFILE%\.typeriary\`（可通过全局 `--data-dir DIR` 指定独立目录；模型库 `<llm_root>` 默认位于 `<data_dir>/llm/`，可独立改到其他本地磁盘）：

| 文件 / 目录 | 职责与安全边界 |
| --- | --- |
| `config.json` | v2 配置、并发修订号与隐私锁校验材料；Windows 上外部本机与公网 API Key 均经当前用户 DPAPI 加密且绑定 `api_key_origin`。 |
| `memory.sqlite3` | SQLite WAL + `PRAGMA secure_delete = ON` + FTS5 trigram 索引，保存明文提交、语境、停留记录、复盘报告及溯源/覆盖字段。 |
| `vault.sqlite3` | `journal_mode = DELETE` + `PRAGMA secure_delete = ON`，使用主密钥派生的 AES-256-GCM 认证密文保存规范名与别名。 |
| `vault.key` | 32 字节（64 位十六进制）独立主密钥；优先读取环境变量 `TYPERIARY_VAULT_KEY`，否则 DPAPI 保护存储。 |
| `queue-v2.sqlite3` | 按目标身份、模型与修订号严格隔离的复盘任务队列、目标健康度与每日自动复盘去重表（`scheduled_runs`）。 |
| `compile-lease.json` | 跨进程复盘独占租约，确保复盘期间与翻译/取消收尾互不干扰。 |
| `llm/runtime-state.json` | 受 DPAPI 保护的内置 `llama-server` 临时 `LLAMA_API_KEY` 与实例状态，不暴露给任何公开接口。 |
| `voice/` | 可选离线 `sherpa-onnx` 运行时与 SenseVoiceSmall int8 模型。 |
| `privacy-lock-state.json` | 持久化记忆库隐私锁错误计数与冷却截止时间，防止重启绕过冷却。 |

更多协议细节请参阅 [系统架构](ARCHITECTURE.md)、[隐私与安全边界](SECURITY.md) 与 [底层协议目录](docs/protocols/)。

## 常见问题

- **Windows SmartScreen 提示「已保护你的电脑」怎么放行？**
  当前发布包暂未附带商业代码签名证书。建议先用下方校验命令核对 `SHA256SUMS.txt` 一致后，在弹窗点击 **「更多信息」→「仍要运行」**。
- **安装小狼毫后为什么没在输入法列表看到？**
  小狼毫是 Windows TSF 输入法服务，部分系统需**注销并重新登录 Windows** 才会完成系统注册；之后按 `Win+Space` 切到「小狼毫」即可。
- **后台已启动，但没有记录到我打的字？**
  请检查：① 是否在 **输入法与采集** 部署了插件，并已用 `Win+Space` 切换到小狼毫输入（侧栏会区分「已连小狼毫」与「仅补采」）；② 当前是否在密码框、`blocked_processes` 黑名单或高权限管理员窗口内（这些场景由隐私门控主动丢弃）。
- **开启了实时翻译却没看到悬浮条，或打拼音时不翻译？**
  这是预期设计：**当小狼毫处于选词组词态时不会触发翻译**，请在候选框选定词语上屏（或英文直打）后查看悬浮条；如仍未出现，请确认已配置并启用了已验证的本机模型（公网接口不可用于翻译），且当前对话未被从悬浮条菜单静音。
- **本地 9B 模型太大或没有独立显卡怎么办？**
  在 **模型配置 → 内置模型** 中选择轻量预设 **`qwen3.5-4b`**，或使用 `typeriary llm import --path <gguf-path>` 离线导入已有本地 GGUF 文本权重；也可在 **本机引擎** 连接本机 Strata 等 `/v1` 服务。如仅需复盘、无需实时翻译，可在 **远程 API** 配置百炼、DeepSeek、OpenAI 等公网 HTTPS `/v1` 接口。
- **忘记记忆库隐私锁密码怎么办？**
  完全退出 Typeriary（包含托盘图标）后，打开 `%USERPROFILE%\.typeriary\config.json` 删除整个 `"privacy_lock"` 字段并保存，重启即可恢复访问，**已有记忆、报告与隐私词表均完整保留**。

## 命令行与 MCP

已通过安装脚本加入 `PATH` 后可直接调用 `typeriary`（或使用源码构建产物 `.\target\release\typeriary.exe`）：

| 命令示例 | 用途 |
| --- | --- |
| `typeriary gui [--no-daemon] [--browser]` | 打开控制台（可选不启动采集后台或用默认浏览器打开） |
| `typeriary daemon` | 单独运行采集后台（自动合并 `config.json` 黑名单、适配器与保留期） |
| `typeriary doctor --json` | 自检小狼毫插件、硬件推荐、数据库、密钥、凭据加密与 `/v1` 模型后端状态 |
| `typeriary llm status --json` | 查看内置运行时、已安装模型、硬件推荐与当前活动目标 |
| `typeriary llm install --preset qwen3.5-9b` | 按需下载并校验内置 `llama-server` 与 preset 权重（可选 `--llm-root DIR`） |
| `typeriary llm import --path <gguf-path>` | 校验并离线导入本地 GGUF 文本权重（排除视觉投影层，可选 `--llm-root DIR`） |
| `typeriary llm discover --json` | 主动探测本机监听与常用 `/v1` 端口（8080/8000/1234），不扫描局域网 |
| `typeriary llm unload` | 停止受管内置实例（外部共享服务须满足身份授权与全空闲校验） |
| `typeriary stats --json` · `typeriary recall "发布清单" --limit 5` | 统计记忆量或按关键词、`--peer`、`--app` 检索有效提交 |
| `typeriary compile --perspective daily --register-peers --audit` | 使用离线 Mock 或 `--use-config` 生成复盘报告并打印脱敏审计（临时密钥仅支持 `--api-key-stdin`，严禁明文 `--api-key`） |
| `typeriary rime setup-all [--no-grammar]` | 一键配齐小狼毫、雾凇拼音、可选万象语法模型并单次部署插件 |
| `typeriary rime install-grammar` | 从 CLI 流式安装并挂载万象中文语法模型 |
| `typeriary voice status\|install\|check` | 查看、安装或自检离线 `sherpa-onnx` 语音输入组件 |
| `typeriary hud` | 独立运行全局记忆检索浮窗监听 |
| `typeriary mcp` | 以 stdio 提供 MCP 工具服务（客户端读取 `tools/list` schema） |

## 进阶安装与开发

### 安装脚本与哈希核验

普通用户可直接下载 Release 中的 `Typeriary-Setup-1.2.0-x64.exe` 双击一键安装；命令行或便携场景可用下方脚本与压缩包：

```powershell
# 手动校验 Release 压缩包
Get-FileHash -Algorithm SHA256 .\typeriary-windows-x86_64.zip

# install.ps1 常用参数
.\packaging\install.ps1                  # 拉取最新 Release、校验 SHA-256 并创建开始菜单快捷方式
.\packaging\install.ps1 -Version v1.2.0  # 安装指定 tag 版本
.\packaging\install.ps1 -NoShortcut      # 安装但跳过开始菜单快捷方式
.\packaging\install.ps1 -FromLocal       # 从当前本地工作区编译安装
.\packaging\install.ps1 -Uninstall       # 卸载程序、清理 PATH、快捷方式与自启项（保留个人数据）
```

<a id="免模型验证"></a>
<details>
<summary>免模型全链路离线验证脚本（PowerShell）</summary>

无需下载任何模型即可在独立临时目录走完导入、检索、脱敏、入队与复盘生成：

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

### 源码构建与工作区测试

依赖环境：Rust `1.90.0`（MSVC，见 [rust-toolchain.toml](rust-toolchain.toml)）、Visual Studio C++ 构建工具与 Windows SDK。

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release --bin typeriary-gui --bin typeriary
```

<details>
<summary>仓库目录与核心文档地图</summary>

| 路径 | 职责 |
| --- | --- |
| [mvp/](mvp/) | 主应用、CLI、MCP、WebView2 控制台/回环服务、统一 `/v1` 与本机模型管理、分层编译与自动复盘、SQLite 存储、小狼毫管道、离线语音与实时翻译 |
| [poc/capture-win/](poc/capture-win/) | Windows UIA 采集、应用语境适配器与隐私门控 |
| [poc/privacy-gateway/](poc/privacy-gateway/) | 秘密检测、AES-256-GCM 假名库、PBKDF2 校验、目标隔离队列与 `/v1` 模型后端 |
| [poc/hud-win/](poc/hud-win/) | 原生检索浮窗（Recall HUD）及剪贴板无痕回填 |
| [poc/wechat-header-ocr/](poc/wechat-header-ocr/) | 微信 4.x 会话标题裁剪与高权限隔离 WinRT OCR |
| [PROJECT.md](PROJECT.md) · [GLOSSARY.md](GLOSSARY.md) | 现行状态/里程碑索引与领域术语表 |
| [ARCHITECTURE.md](ARCHITECTURE.md) · [SECURITY.md](SECURITY.md) | 系统架构边界、漏洞披露与安全约定 |
| [docs/protocols/](docs/protocols/) · [docs/REUSE-INDEX.md](docs/REUSE-INDEX.md) | Rime 管道/HTTP/存储/适配器协议与跨模块复用入口 |
| [docs/UI-DESIGN-SPEC.md](docs/UI-DESIGN-SPEC.md) · [docs/archive/](docs/archive/) | UI/动效验收规范与历史里程碑归档 |
| [skills/typeriary/SKILL.md](skills/typeriary/SKILL.md) | 随发行包分发的 Agent 安装与操作指南 |
| [packaging/install.ps1](packaging/install.ps1) · [.github/workflows/](.github/workflows/) | 用户级安装脚本、Windows CI 与 Tag 发版 |

</details>

## 参与贡献

欢迎阅读 [CONTRIBUTING.md](CONTRIBUTING.md) 了解分支规范与提交前检查，涉及安全敏感问题请优先通过 [SECURITY.md](SECURITY.md) 指引私密报告。本项目以 [MIT License](LICENSE) 开源。
