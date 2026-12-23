# 安全与漏洞披露

Typeriary 在用户的 Windows 会话中采集、检索和处理工作记忆。选择模型后端和实时翻译后端时，请分别考虑它们能读取哪些数据。

| 边界 | 实际处理 |
| --- | --- |
| 密码框、黑名单 | UIA `UIA_IsPasswordPropertyId`、内置 `SENSITIVE_PROCESSES` 和额外 `blocked_processes` 在读取输入前阻断。UIA 只产生 `[BLOCKED:PASSWORD]` 占位语境，丢弃输入，不入库、不发送。用户黑名单同时贯通 Rime、UIA 与微信标题 OCR 等采集入口；独立 `typeriary daemon` 启动时也会合并 `config.json` 的 `blocked_processes`、`adapters_path`、`disable_wechat` 与 `retention_days`。 |
| 权限与自排除 | 高完整性或访问拒绝的窗口降级为 `[Elevated-App]`；Rime 无法安全确认前台时丢弃事件；微信标题 OCR 在采集前校验目标进程令牌完整性（`TokenIntegrityLevel <= 当前进程`），高完整性或无法访问进程直接跳过。排除 `typeriary.exe`、`typeriary-gui.exe`、`msedgewebview2.exe`，避免回采控制面板。 |
| 本机通道与剪贴板 | Rime 命名管道 `\\.\pipe\typeriary-rime-v1` 使用当前进程 `TokenUser` SID 构造显式 DACL（仅允许当前用户 `FILE_ALL_ACCESS`），首实例带 `FILE_FLAG_FIRST_PIPE_INSTANCE`，设置 `PIPE_REJECT_REMOTE_CLIENTS` 且 `nMaxInstances = 4`。Recall HUD 与 Translate HUD 在暂存待粘贴文本时写入 `ExcludeClipboardContentFromMonitorProcessing = 0` 与 `CanIncludeInClipboardHistory = 0`，避免临时文本进入 Windows `Win+V` 剪贴板历史，并在粘贴后恢复原剪贴板快照。 |
| 本机明文 | `memory.sqlite3` 保存采集原文、窗口语境与已编译报告。可选 NDJSON 采集日志也可能含原文。请按私人工作资料保护这些文件、WAL 和备份。 |
| 本机密文 | `vault.sqlite3` 中实体规范名与别名使用 SHA-256 派生密钥和 AES-256-GCM 认证加密，开启 `PRAGMA secure_delete = ON`。假名和计数可见。遗忘映射后，已有原文和报告仍在记忆库中。 |
| 配置与密钥 | Windows 对 `config.json` 内分析、翻译的 API Key 分别使用 DPAPI（`CryptProtectData` / `CryptUnprotectData`）。`PublicConfig` 及控制面 HTTP 响应隐藏完整凭据。与 SQLite 分开存储的主密钥为 32 字节，环境变量 `TYPERIARY_VAULT_KEY` 的编码为 64 个十六进制字符。文件方式使用 `vault.key`。请结合 Windows DPAPI、当前用户文件权限与独立备份保护密钥。 |
| 编译出站 | 本机正则与熵值规则将命中秘密替换为 `[SECRET]`，假名库替换已登记实体；`queue.sqlite3` 保存脱敏载荷、执行状态和受保护结果。本机还原报告时保留秘密掩码。未登记姓名和业务细节可能保留在文本中。 |
| 实时翻译出站 | **自定义或远程实时翻译会直接发送待译草稿原文，包括未按回车提交的文字。** 离线或严格隐私场景请选择本机 Ollama，或关闭实时翻译。 |
| 离线语音输入 | 长按右 Alt 语音输入默认使用本机 `<data_dir>/voice/` 下的 `sherpa-onnx` 运行时与 SenseVoiceSmall int8 模型（首次可一键下载或经 `TYPERIARY_VOICE_RUNTIME_URL` / `TYPERIARY_VOICE_MODEL_URL` 指定本地归档，归档解压前经 `tar.exe` 路径穿越校验；`POST /api/voice/install` 与 `voice_input` 配置变更在隐私锁锁定时返回 `423`）。录音仅在内存 `Zeroizing<Vec<f32>>` 中保存并随解码结束立即清零，不写入任何音频临时文件；不联网、不触发 Windows `Win+H`。 |

字段、密钥优先级与版本差异见 [存储协议](docs/protocols/storage-schema.md)。鉴权的本机检索和报告接口仍能读取私人工作内容，请保管控制面板会话地址与 token。

## 报告漏洞

在仓库 **Security → Advisories → Report a vulnerability** 通过 Private vulnerability reporting 私下联系维护者。提供受影响版本、Windows 版本、影响和使用合成数据的最小复现。维护者可在同一私有 advisory 中确认修复，协调公开时间。如果仓库尚未启用该入口，可在普通 Issue 中仅询问私密联系方式。请勿公开真实凭据、`vault.key`、数据库、会话 URL、输入样本或含隐私的日志。[仓库 Security Advisories](https://github.com/hohohin/typeriary/security/advisories) · [GitHub 私密报告说明](https://docs.github.com/en/code-security/how-tos/report-and-fix-vulnerabilities/report-privately)
