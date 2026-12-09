# 本地存储协议

默认数据根为 `%USERPROFILE%\.typeriary\`。CLI 的 `--data-dir DIR` 可将整组数据指向独立目录。文件在使用相应功能时创建。SQLite 的 WAL/SHM 等侧文件属于同一隐私边界；备份应使用一致的数据库快照。

## memory.sqlite3

以明文保存提交、应用与会话语境、重新还原实体后的报告。连接启用 WAL、`synchronous = NORMAL` 和外键。下列为逻辑建表定义，省略重复建库保护。

```sql
CREATE TABLE commits (
  id INTEGER PRIMARY KEY,
  timestamp_ms INTEGER NOT NULL, app TEXT NOT NULL, window_title TEXT NOT NULL,
  peer_name TEXT, session_id INTEGER NOT NULL, origin TEXT NOT NULL,
  reason TEXT NOT NULL, text TEXT NOT NULL,
  superseded_by INTEGER REFERENCES commits(id),
  UNIQUE (timestamp_ms, app, session_id, text)
);
CREATE INDEX idx_commits_session ON commits(app, session_id, timestamp_ms);
CREATE INDEX idx_commits_repeat ON commits(app, peer_name, text, timestamp_ms)
  WHERE superseded_by IS NULL;
CREATE TABLE duplicate_commits (
  timestamp_ms INTEGER NOT NULL, session_id INTEGER NOT NULL,
  commit_id INTEGER NOT NULL REFERENCES commits(id),
  PRIMARY KEY (timestamp_ms, session_id, commit_id)
);
CREATE TABLE compilations (
  id INTEGER PRIMARY KEY, created_at_ms INTEGER NOT NULL,
  perspective TEXT NOT NULL, date_label TEXT NOT NULL, commit_count INTEGER NOT NULL,
  report_json TEXT NOT NULL, report_markdown TEXT NOT NULL
);
```

`superseded_by IS NULL` 表示有效提交。唯一约束和 `duplicate_commits` 支持幂等导入，`session_id` 保留原始 64 位位型。`compilations` 是已保存的报告快照。

**v0.9 C1 扩展**在连接上设置 `PRAGMA secure_delete = ON`，并增加以下全文索引。仅有 Track A 的构建仍使用基础三表。FTS5 可用时按 `rowid = commits.id` 写入并补索引；每个查询词都至少三个字符时可用 trigram 筛出候选，短词或缺少 FTS5/trigram 时回退到有效记录匹配。删除提交和按保留期清理同步维护重复记录引用与 FTS 索引。`CompileRange` 使用毫秒时间边界选择有效提交。

```sql
CREATE VIRTUAL TABLE commits_fts USING fts5(
  text, peer_name, window_title, app, tokenize='trigram'
);
```

实现见 [MemoryStore](../../mvp/src/store.rs) 和 [编译入口](../../mvp/src/compile.rs)。

## vault.sqlite3

`journal_mode = DELETE`、`PRAGMA secure_delete = ON`。假名及计数器可见；实体规范名与别名只以认证密文存储。

```sql
CREATE TABLE vault_key_check (
  id INTEGER PRIMARY KEY CHECK (id = 1), nonce BLOB NOT NULL, ciphertext BLOB NOT NULL
);
CREATE TABLE entity_counters (
  prefix TEXT PRIMARY KEY, serial INTEGER NOT NULL CHECK (serial > 0)
);
CREATE TABLE entities (
  token TEXT PRIMARY KEY, nonce BLOB NOT NULL, ciphertext BLOB NOT NULL
);
```

对 ASCII 域分隔串 `typeriary/privacy-gateway/aes-256-gcm/v1`、一个 NUL 字节及 32 字节主密钥依次做 SHA-256，所得 32 字节作为 AES-256-GCM 密钥。每次加密随机生成 12 字节 nonce；`ciphertext` BLOB 含密文和 GCM 认证标签。实体明文为含 `canonical` 与 `aliases` 的 JSON，AAD 为代号字节（如 `[P1]`、`[PROJ_1]`）。校验行的明文及 AAD 均为 `typeriary privacy vault v1`，错误密钥会导致认证失败。遗忘实体删除映射，历史明文提交及已还原的报告仍属记忆库。见 [Vault](../../poc/privacy-gateway/src/vault.rs)。

## queue.sqlite3

队列连接启用 `PRAGMA secure_delete = ON`。

```sql
CREATE TABLE jobs (
  id INTEGER PRIMARY KEY, payload TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('PENDING','RUNNING','DONE','RETRY_WAIT','FAILED')),
  attempts INTEGER NOT NULL DEFAULT 0, due_at INTEGER NOT NULL DEFAULT 0,
  lease_until INTEGER, result TEXT, last_error TEXT
);
CREATE TABLE queue_health (
  id INTEGER PRIMARY KEY CHECK (id = 1), offline INTEGER NOT NULL
);
```

`payload` 是经秘密检测与实体替换的编译请求 JSON。初始为 `PENDING`；领取时进入 `RUNNING` 并增加 `attempts`，租约 5 分钟。成功写入经保护的 `result` 并进入 `DONE`；临时错误转 `RETRY_WAIT`，在 `due_at` 后可再次领取（1 秒起指数退避，上限 5 分钟）；永久错误为 `FAILED`。过期运行租约允许重领，完成时核对尝试次数。`due_at` 与 `lease_until` 为 Unix 毫秒。健康表保存单行离线标记。读取结果时在本机还原已登记实体，`[SECRET]` 继续保留。见 [Queue](../../poc/privacy-gateway/src/queue.rs)。

## config.json 与 vault.key

Windows 保存配置时，对顶层 `api_key` 与 `translate.api_key` 使用当前用户 DPAPI（`CryptProtectData`）；JSON 表示为 `dpapi:` 加密文的十六进制，空值可为 `null`。读取用 `CryptUnprotectData`，旧版明文配置在下一次正常保存时受保护。`PublicConfig` 对两组凭据分别仅暴露 `has_api_key` 和 `api_key_hint`。

主密钥独立于数据库。`load_or_create_vault_key` 优先解析 `TYPERIARY_VAULT_KEY`（32 字节，64 个十六进制字符）；设置了无效值会报错。未设置时读取同一数据目录的 `vault.key`，文件缺失则生成新密钥并原子发布。请保留与假名库匹配的密钥并限制文件 ACL。Track A 基线文件保存 64 个十六进制字符；C1 的 Windows 写入路径使用 DPAPI 并兼容旧文件。基线 CLI 的 `compile` 显式读取环境变量，GUI 使用上述环境变量/文件优先级。见 [配置与密钥](../../mvp/src/config.rs)。
