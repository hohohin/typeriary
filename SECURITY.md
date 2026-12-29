# 安全与漏洞披露

Typeriary 在用户的 Windows 会话中采集、检索和处理工作记忆。选择复盘后端（内置本机、外部本机或公网 HTTPS API）与实时翻译本机目标时，请分别核实它们能读取哪些数据。

| 边界 | 实际处理 |
| --- | --- |
| 密码框、黑名单 | UIA `UIA_IsPasswordPropertyId`、内置 `SENSITIVE_PROCESSES` 和额外 `blocked_processes` 在读取输入前阻断。UIA 只产生 `[BLOCKED:PASSWORD]` 占位语境，丢弃输入，不入库、不发送。对已知存在 Qt5 `QWindowsUia` 崩溃/卡死缺陷的进程（`DingTalk.exe` / `DingTalkLauncher.exe`），Typeriary 启用**零 UIA 模式**（绝不调用 `IUIAutomation`，改走 Rime 命名管道采字与翻译），并改用纯 Win32 进程名/完整性校验、登录与锁屏窗口标题识别及原生编辑框 `ES_PASSWORD` 样式门控阻断敏感输入。用户黑名单同时贯通 Rime、UIA 与微信标题 OCR 等采集入口；独立 `typeriary daemon` 启动时也会合并 `config.json` 的 `blocked_processes`、`adapters_path`、`disable_wechat` 与 `retention_days`。 |
| 权限与自排除 | 高完整性或访问拒绝的窗口降级为 `[Elevated-App]`；Rime 无法安全确认前台时丢弃事件；微信标题 OCR 在采集前校验目标进程令牌完整性（`TokenIntegrityLevel <= 当前进程`），高完整性或无法访问进程直接跳过。排除 `typeriary.exe`、`typeriary-gui.exe`、`msedgewebview2.exe`，避免回采控制面板。 |
| 本机通道与剪贴板 | Rime 命名管道 `\\.\pipe\typeriary-rime-v1` 使用当前进程 `TokenUser` SID 构造显式 DACL（仅允许当前用户 `FILE_ALL_ACCESS`），首实例带 `FILE_FLAG_FIRST_PIPE_INSTANCE`，设置 `PIPE_REJECT_REMOTE_CLIENTS` 且 `nMaxInstances = 4`。Recall HUD 与 Translate HUD 在暂存待粘贴文本时写入 `ExcludeClipboardContentFromMonitorProcessing = 0` 与 `CanIncludeInClipboardHistory = 0`，避免临时文本进入 Windows `Win+V` 剪贴板历史，并在粘贴后恢复原剪贴板快照。 |
| 本机明文 | `memory.sqlite3` 保存采集原文、窗口语境与已编译报告。可选 NDJSON 采集日志也可能含原文。请按私人工作资料保护这些文件、WAL 和备份。 |
| 本机密文 | `vault.sqlite3` 中实体规范名与别名使用 SHA-256 派生密钥和 AES-256-GCM 认证加密，开启 `PRAGMA secure_delete = ON`，`vault_meta.privacy_revision` 在登记/遗忘时递增。假名和计数可见。遗忘映射后，已有原文和报告仍在记忆库中，但会按修订号使受影响队列任务失效。 |
| 配置与密钥 | Windows 对 `config.json` v2 的 `external_local.api_key`、`remote_api.api_key`、`translate.cloud.{doubao,deepseek,glm,custom}.api_key` 与 `runtime-state.json` 临时 `LLAMA_API_KEY` 均使用 DPAPI（`CryptProtectData` / `CryptUnprotectData`）。外部、公网与自定义翻译密钥分别绑定确认过的服务来源（`api_key_origin`），更改来源自动清空旧密钥且绝不转发；内置云端翻译密钥按官方域名分槽位隔离保存，支持一键复用同来源的复盘密钥且明文不回传前端。CLI 已移除明文 `--api-key`，并拒绝 `config set` 写入明文密钥（临时密钥须走 `--api-key-stdin`）。`PublicConfig`、进程命令行、诊断与控制面 HTTP 响应均不暴露完整凭据。主密钥为 32 字节（优先 `TYPERIARY_VAULT_KEY`，否则 DPAPI 保护的 `vault.key`）。 |
| 本机推理与网络隔离 | `net_util.rs` 强制校验端点：内置 `llama-server` 仅绑定 `127.0.0.1` 动态端口，启用 `LLAMA_API_KEY`（32 字节 CSPRNG）、`--no-webui`、禁用落盘提示词缓存；外部本机服务仅接受回环或本机网卡地址，并核验 `GetExtendedTcpTable` 监听 PID、进程创建时间及非代理进程身份，禁用代理与 HTTP 重定向。公网 HTTPS 复盘校验实际解析地址，拒绝回环、RFC1918、CGNAT、链路本地、ULA 与组播地址，并通过 `PinnedSocketResolver` 固定解析 IP 防止 DNS 重绑定。 |
| 共享服务监控与卸载 | 实时翻译接入本机 Strata 等服务前检查请求记录策略（如 API Request Monitor）：`Enabled`（内存保留提示词/回答正文）时阻断翻译，`Unknown` 时须用户显式信任对应服务身份。探测不附带已有密钥或草稿；禁止读取其他客户端历史。`POST /v1/unload` 仅在绑定服务身份授权且实时确认全部客户端空闲时发出。 |
| 编译出站与队列隔离 | 本机正则与熵值规则将命中秘密替换为 `[SECRET]`，假名库替换已登记实体。`queue-v2.sqlite3`（`journal_mode = DELETE`、`PRAGMA secure_delete = ON`）按 `(target_kind, service_identity, model_id, routing_revision, auth_scope)` 隔离任务，仅存储来源引用与受保护结果，不存密钥或可直接重发提示词；升级时隔离并清空旧 `queue.sqlite3` 未完成载荷。每次发送与保存前核验 `source_revision` / `destructive_revision` / `privacy_revision`；本机还原报告时继续保留 `[SECRET]`。未登记姓名和业务细节可能保留在文本中。 |
| 实时翻译出站 | 旧版扁平 `translate.{provider_mode,local_model,api_endpoint,api_model,api_key,clear_api_key}` 已移除并拒绝写入。实时翻译支持在「本机模型（`VerifiedLocalTarget`）」与「云端 API（`VerifiedCloudTranslateTarget`）」间独立切换：内置 3 链路（火山豆包 `doubao-seed-2-1-lite-260915`、DeepSeek `deepseek-chat`、智谱 GLM `glm-4.5-flash`）硬编码官方 HTTPS 域名并启用 TLS 证书校验、`https_only` 与 `max_redirects(0)`（兼容系统 HTTPS 代理及 TUN/Fake-IP 网络），拒绝自定义地址或模型覆盖；客制化统一收口于 `+ 自定义` 通道（支持 HTTP/HTTPS 节点、自定义模型及来源绑定可选密钥，禁用重定向）。云端与自定义通道均仅在全部输入停止超过 1000 ms 后触发单段直译，出站前执行本机秘密拦截（复用 `privacy-gateway` `scrubber`），命中疑似凭据/私钥/令牌/手机号/身份证号/卡号/高熵秘密时本地阻断且绝不发往远端。复盘期间 `CompileCoordinator` 仍统一强制暂停所有本机与云端翻译路径，完成或取消后不补发暂停期间草稿。 |
| 桌面隐私锁与后台调度 | 隐私锁仅保护历史记忆查看与记忆库治理：锁定时仅拦截检索、复盘、词表、记忆删除/清理/导入与报告编辑接口返回 HTTP `423`；`POST /api/config` 仅拦截 `LOCKED_MEMORY_CONFIG_DENYLIST`（`prompts`、`daily_review`、`analysis_think`、`register_peers`、`retention_days`、`clear_retention_days`）；`GET /api/state` 仅裁剪历史记忆、报告、Prompt 与复盘详情。实时翻译悬浮条、离线语音、模型管理、输入法管理、`GET /api/doctor`、采集启停与非记忆设置不受隐私锁限制；Recall HUD 与基于历史共现词的 Rime 语境重排保持锁定。已启用的每日自动复盘在锁定时照常通过内部调度器执行并保存结果，客户端不得伪造 `execution_source`，锁定时不暴露敏感详情。 |
| 模型下载与导入校验 | 内置运行时与模型清单锁定版本、字节数与 SHA-256；解压前校验重解析点/符号链接与路径穿越，拒绝未验签或未验证的 GGUF（本地离线导入同样校验元数据并自动排除视觉投影层 `mmproj*.gguf`）。 |
| 离线语音输入 | 长按右 Alt 语音输入默认使用本机 `<data_dir>/voice/` 下的 `sherpa-onnx` 运行时与 SenseVoiceSmall int8 模型（首次可一键下载或经 `TYPERIARY_VOICE_RUNTIME_URL` / `TYPERIARY_VOICE_MODEL_URL` 指定本地归档，归档解压前经 `tar.exe` 路径穿越校验）。录音仅在内存 `Zeroizing<Vec<f32>>` 中保存并随解码结束立即清零，不写入任何音频临时文件；不联网、不触发 Windows `Win+H`。 |

字段、密钥优先级与版本差异见 [存储协议](docs/protocols/storage-schema.md)。鉴权的本机检索和报告接口仍能读取私人工作内容，请保管控制面板会话地址与 token。

> [!NOTE]
> 以下安全与兼容性路径已完成代码与单元测试，仍需真机/实模端到端验收：物理 GPU 上的 CUDA/Vulkan/CPU 驱动回退链、Qwen3.5 9B 翻译质量盲评。

## 报告漏洞

在仓库 **Security → Advisories → Report a vulnerability** 通过 Private vulnerability reporting 私下联系维护者。提供受影响版本、Windows 版本、影响和使用合成数据的最小复现。维护者可在同一私有 advisory 中确认修复，协调公开时间。如果仓库尚未启用该入口，可在普通 Issue 中仅询问私密联系方式。请勿公开真实凭据、`vault.key`、数据库、会话 URL、输入样本或含隐私的日志。[仓库 Security Advisories](https://github.com/hohohin/typeriary/security/advisories) · [GitHub 私密报告说明](https://docs.github.com/en/code-security/how-tos/report-and-fix-vulnerabilities/report-privately)
