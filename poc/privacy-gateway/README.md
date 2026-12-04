# Typeriary 隐私网关 PoC

在 `poc/privacy-gateway/` 运行。`--demo` 使用内置中英双语语料和本地 Mock，依次显示审计、出站载荷、断连进入 `RETRY_WAIT`、恢复排空和本地还原结果。

```powershell
cargo run -- --demo
cargo run -- --demo --perspective handoff
```

## 本地假名库与会话编译

首次设置时生成一次主密钥。重启后向进程提供同一份 `TYPERIARY_VAULT_KEY`。将密钥保存在数据库文件之外。

```powershell
$env:TYPERIARY_VAULT_KEY = cargo run --quiet -- --generate-vault-key
cargo run -- --register person '张三' --alias '张总'
cargo run -- --register project '核心项目X' --alias 'Project Atlas'
cargo run -- --input sessions.json --perspective daily --audit
cargo run -- --result 1
cargo run -- --forget '张总'
```

输入是 UTF-8 JSON 字符串数组，每项是一段会话。`--input -` 从标准输入读取。建议在会话里保留供摘要使用的时间、应用和上下文。

```json
[
  "09:00 微信：张总确认核心项目X。我会明天发清单。",
  "14:20 Slack: Project Atlas is ready for review."
]
```

默认状态目录是 `.privacy-gateway/`，可通过 `--state-dir` 指定。`vault.sqlite3` 单独保存用 AES-256-GCM 加密并认证的名称和别名，`queue.sqlite3` 保存处理后的任务与结果。审计对象里的 `original_span` 是本地敏感数据。CLI 审计表用 UTF-8 字节范围标识每条命中，并隐去凭据值。

已登记的人名、项目名及别名按区分大小写的字面最长匹配遮罩。还原时同一代号统一解析成规范名，例如 `张总` 经 `[P1]` 解析为 `张三`。`[P1]`、`[PROJ_1]`、`[SECRET]` 等格式属于保留标记。`daily.brief` 保持假名化供对外简报使用，详细视角在读取结果时本地还原。凭据始终保留为 `[SECRET]`。

遗忘支持按代号、规范名或任一别名删除。同一事务删除实体及其别名，SQLite 启用 `secure_delete`，每次遮罩或还原都按当前数据库读取映射。旧任务里的代号会保留，代号序号也会连续递增。外部备份、之前导出的本地审计和其他进程已读取的明文在这次删除的作用范围之外。

## 连接 OpenAI 兼容节点

`--endpoint` 接收带 API 前缀的基础 URL。客户端请求 `POST <base-url>/chat/completions`，默认用 `GET <base-url>/models` 探测。私有节点可以通过 `--health-url` 指定同源探测地址。认证使用 `TYPERIARY_API_KEY`，或显式传 `--api-key`。

```powershell
cargo run -- --input sessions.json --perspective weekly --endpoint 'https://gpu.example.net/v1' --model 'worker-model' --timeout-secs 20
cargo run -- --drain --endpoint 'https://gpu.example.net/v1' --model 'worker-model'
```

省略 `--endpoint` 会使用 Mock。恢复云端队列时应传入所需的节点和模型。网络故障及 HTTP 408、429、5xx 会进入指数退避，从 1 秒递增至 5 分钟。已观察到的健康探测故障恢复后，`--drain` 可立即尝试积压任务。探测持续成功而编译接口返回临时错误时，下一次尝试遵循退避时间。队列在调用 `drain()` 时推进。`RUNNING` 的租约为 5 分钟，崩溃恢复后同一任务可能再次调用远端。

这个 PoC 的零泄漏断言覆盖合成语料中登记过的名称、别名及列出的凭据样本。字面匹配与熵检测是启发式规则。真实语料中的未知名称需要事先登记。

## 自测

```powershell
cargo check --all-targets
cargo test
```

HTTP 集成测试仅使用回环接口上的 `TcpListener`，覆盖连接拒绝、503、重启后 SQLite 积压恢复、出站内容断言和本地还原。SQLite 通过 `rusqlite` 的 `bundled` 特性静态编译，TLS 使用 `ureq` 的 rustls 后端。
