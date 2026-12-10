# Typeriary 仓库与本机操作指南

Typeriary 是面向 Windows 10/11 的本地优先工作记忆与实时翻译工具。修改系统边界、协议或界面前，请按下方入口直达对应事实来源；本机支持的命令以当前构建的 `typeriary --help` 为准。

## 开工必读

| 任务 | 入口 |
| --- | --- |
| 所有任务 | 先读 [PROJECT.md「目前进展」](PROJECT.md#目前进展) 和相关「关键约定」，并从其 [按领域查阅](PROJECT.md#按领域查阅) 直达目标专项（不普查无关章节）。 |
| 修改系统边界、隐私门控或通信/存储协议 | 先读 [ARCHITECTURE.md](ARCHITECTURE.md)、[SECURITY.md](SECURITY.md) 与 [docs/protocols/](docs/protocols/) 对应协议。 |
| 新增跨模块公共能力或 UI | 先查 [公共复用入口速查](docs/REUSE-INDEX.md)，再核对目标源码、导出与调用方。 |
| 设计讨论、新增跨模块概念、重命名界面或领域术语 | 先读 [GLOSSARY.md](GLOSSARY.md) 对齐用词。发现口径冲突时，立即向用户确认。 |
| 桌面控制台与原生浮窗设计、修改或审查 | 读 [UI 设计与验收](docs/UI-DESIGN-SPEC.md)。 |
| 安装二进制、部署输入法、打包发版或接入 MCP | 读 [Typeriary Skill](skills/typeriary/SKILL.md)、[packaging/install.ps1](packaging/install.ps1) 与 [.github/workflows/release.yml](.github/workflows/release.yml)。 |

## 工作原则（Working Principles）

1. **复杂应该留给我们系统，不要留给用户，用户体验至高无上。**
   - 系统能判断的，不留给用户
   - 此刻没用的，就不出现
   - 能替人做的，就直接做
   - 同一件事，处处一样
   - 按下去有回应，再按能收回
   - 不打断人手上的事
   - 常用的好做，会丢东西的难误碰
   - 界面自己说明自己

2. **涉及动效的部分，要整体做到苹果那种细腻、丝滑的水准。**
   从"状态变化"出发，而非通过部件去划分。界面上任何东西的状态一变——出现、消失、移动、变大小、换内容、换图标、数值跳动、按下、悬停、加载、完成、出错——都问一句：这个变化用户看得懂吗？是突然跳过去的，还是有来有去、交代清楚了？顺着这个思路，大到页面切换，小到一个图标、一个数字、一个勾，都在范围里。

   好动效的标准：
   - 动效是在解释发生了什么：东西从哪来、到哪去、和什么有关，而不是装饰。
   - 整个项目一套语言：同一类变化用同一种曲线和节奏，项目里已有的统一下来，不要每处自己发明。
   - 克制：快、轻、不抢戏；用户反复做的操作要更快，宁可少动也不乱动。
   - 跟手、可打断：拖动和调整大小时直接跟手，动画进行中再次操作也能自然接上。
   - 不付性能代价：只动必要的东西，长内容里也要稳定满帧，自己量过再交付。
   - 不引入新问题：不抖、不闪、不重排、不溢出，尊重系统的"减少动态效果"。
   - 窄窗口、宽屏、高 DPI、深浅色与原生浮窗都要成立。

3. **接到任务后，首先要做的不是派单、开发，而是：**
   - 先问一些不清晰的问题，对齐我的喜好，然后再出 2 个不同的方案。
   - 不要默认我提出的问题定义就是正确的。先根据第一性原理分析我真正想解决的底层需求，判断我有没有把症状误认为原因、把手段误认为目标。如果存在更值得解决的问题，直接指出来。
   - 不要只考虑这个改动产生的直接效果。继续推演它的二阶、三阶影响，尤其关注对其他模块、用户行为、系统复杂度和长期维护成本的潜在影响。
   - 先看其他领域里有没有类似的方案，用跨领域的方式全面思考，找到最优解。

## 复用检查

- 用户说"检查复用"时，先检查并直接补齐、修正 [公共复用入口速查](docs/REUSE-INDEX.md)；将需要业务开发的细项、范围和验证方式交用户确认，确认后再实施修复。
- 涉及新增跨模块功能或 UI 时，先查 [公共复用入口速查](docs/REUSE-INDEX.md)，再核实当前源码、导出入口和实际调用方式。
- 速查表未收录不代表仓库不存在；仍须按相关功能词和同义词跨板块检索，不限于 `shared`、`common` 或 `lib` 目录。
- 实现前简要说明相关候选路径、复用决定，以及确需新建的原因。
- 优先使用合适的公共接口，遵守模块和运行时依赖边界；不强行抽象，不直接跨模块导入内部专用实现。
- 修改公共实现后检查现有调用方；仅新增、迁移或废弃跨模块公共入口时同步更新速查表。

## 文档维护

- [PROJECT.md](PROJECT.md) 保留现行状态、有效约定、活跃缺口、领域索引和最近 3 条里程碑。规则变化覆盖更新，在对应历史记录保留原文及替代关系。
- 测试计数、发布包 SHA-256、逐轮复审和临时证据路径进入项目日志或专项的历史区。专项开头先给当前协议和入口。仅在新增、迁移或废弃跨模块公共入口时同步更新 [公共复用入口速查](docs/REUSE-INDEX.md)，不复制专项正文或过程流水。
- [GLOSSARY.md](GLOSSARY.md) 只维护纯领域定义与 `_Avoid:_` 排除词。概念边界敲定或术语更名时立即更新。实现细节、技术规格与过程日志分别维护在专项文档和历史记录。
- 索引维护阅读入口、触发条件和验证命令。项目内容在 [PROJECT.md](PROJECT.md) 更新，技术细节沿链接维护。

## 用户要求存档时

1. 更新 [PROJECT.md](PROJECT.md) 对应章节。新里程碑插入顶部，仅保留最近 3 条，被挤出的整条原样移入 [进展归档](docs/archive/progress-archive.md#归档条目) 顶部。已定位故障写根因、处理和剩余缺口。
2. 新增、删除、改名或移动重要文档时同步索引。
3. 核对本次测试和最终 diff 后，把相关代码和文档放进同一个 Git commit。

## 目录地图与构建命令

| 路径 | 职责与修改入口 |
| --- | --- |
| [PROJECT.md](PROJECT.md) | 目前进展、关键约定、活跃缺口、按领域查阅索引与最近 3 条里程碑 |
| [GLOSSARY.md](GLOSSARY.md) | 领域术语定义与 `_Avoid:_` 排除词 |
| `docs/` | [公共复用入口速查](docs/REUSE-INDEX.md)、[UI 设计与验收](docs/UI-DESIGN-SPEC.md)、[底层协议](docs/protocols/) 与 [历史归档](docs/archive/) |
| `mvp/` | 集成 CLI、WebView2 控制台/HTTP、后台、Rime、记忆与停留存储、模型配置、翻译与 Translate HUD |
| `poc/capture-win/` | Windows UIA 采集、应用语境适配器与采集隐私门控 |
| `poc/privacy-gateway/` | 秘密检测、假名库、口令 PBKDF2 校验、任务队列与模型后端 |
| `poc/hud-win/` | 原生检索浮窗（Recall HUD）、热键及剪贴板回填 |
| `poc/wechat-header-ocr/` | 微信窗口定位、标题裁剪与 Windows OCR |
| `skills/typeriary/` | 随发行包分发的 Agent 安装/操作指南 |
| `packaging/` · `.github/workflows/` | Windows 用户级安装脚本、CI 与 Tag 发版 |

在工作区根目录，使用 `rust-toolchain.toml` 固定的 Rust `1.90.0` 与单一 `Cargo.lock`：

```powershell
cargo check --workspace --all-targets
cargo test --workspace
cargo build --release --bin typeriary-gui --bin typeriary
```

## 开发不变量

- 密码框、黑名单进程、高权限窗口与自排除进程的输入必须丢弃，并同步终止停留计时。UIA 和 Rime 共用隐私边界；访问拒绝或完整性级别不符时降级。使用合成文本检查阻断同时覆盖入库、翻译与发送路径。
- 凭据、`vault.key`、`api_key`、记忆库隐私锁口令及其校验材料（`privacy_lock` 盐/哈希）与原始敏感 span 禁止写入日志、错误、HTTP 或 MCP 诊断返回。配置使用公开投影；隐私锁锁定期间受保护 HTTP 路由必须返回 423 并同步暂停 Recall HUD。记忆原文、实体清单和还原后的报告属于私人本机数据，仅按用户授权读取相应记录，避免在工具日志或聊天中转储全文。
- 远端编译必须经过本机隐私网关。先登记需要保护的人名、项目与别名；不得绕过网关把未注册实体明文直接送入远端。`[SECRET]` 在本机还原时也必须保留。远程实时翻译会直接发送未提交草稿原文，严格隐私会话使用回环 Ollama 或关闭实时翻译。禁止引入遥测。见 [SECURITY.md](SECURITY.md)。
- 新增应用适配优先扩展 `adapters.json` 规则并验证命名捕获和标题栏路径；新增黑名单走 `blocked_processes`。更改 wire 格式、DDL 或路由时同步更新 `docs/protocols/`。优先复用现有 crate 与 [公共复用入口速查](docs/REUSE-INDEX.md) 中的入口，避免为单点功能引入非必要外部依赖。

## 操作本机记忆（CLI / MCP）

先确认目标数据目录。默认 `%USERPROFILE%\.typeriary`，操作测试数据时给每条命令加全局 `--data-dir DIR`。供程序消费的输出优先用 `--json`；按当前构建的 `typeriary --help` 选择子命令。

| 要做的事 | 命令或判断 |
| --- | --- |
| 环境与采集诊断 | `typeriary doctor --json`，然后按检查结果运行 `typeriary rime status --json` 确认 Weasel/插件就绪。 |
| 统计与检索 | `typeriary stats --json`；`typeriary recall --json "发布清单" --limit 5`。可用 `--peer` 或 `--app` 缩小查询。 |
| 假名和配置 | `typeriary vault list --json` 查看本机映射，`typeriary config show --json` 查看公开配置。`typeriary vault register --kind project "示例项目" --alias "示例简称"` 登记需保护的实体。 |
| 报告 | `typeriary compile --perspective daily --register-peers --format json` 默认使用离线 Mock。可指定 `--range last_7_days`，需要按已配置模型推理时加 `--use-config`。 |
| 删除与保留 | `typeriary memory delete ID` 作用于指定提交；`typeriary memory purge --older-than-days N` 清理超龄提交。执行前核实用户指定的数据目录、ID 或天数。`typeriary vault forget SELECTOR` 仅遗忘映射。 |
| MCP | 客户端以 `typeriary` 为 command、`["mcp"]` 为 args 启动 stdio。初始化后读取 `tools/list`，使用返回的参数 schema。区分读取与会登记、编译、删除数据的调用。 |
