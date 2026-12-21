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
  superseded_by INTEGER REFERENCES commits(id), dwell_ms INTEGER,
  UNIQUE (timestamp_ms, app, session_id, text)
);
CREATE INDEX idx_commits_session ON commits(app, session_id, timestamp_ms);
CREATE INDEX idx_commits_repeat ON commits(app, peer_name, text, timestamp_ms)
  WHERE superseded_by IS NULL;
CREATE INDEX idx_commits_active_time ON commits(timestamp_ms DESC, id DESC)
  WHERE superseded_by IS NULL;
CREATE INDEX idx_commits_superseded_by ON commits(superseded_by)
  WHERE superseded_by IS NOT NULL;
CREATE INDEX idx_commits_app_active ON commits(app, superseded_by);
CREATE INDEX idx_commits_active_peer ON commits(peer_name)
  WHERE superseded_by IS NULL AND peer_name IS NOT NULL;
CREATE TABLE duplicate_commits (
  timestamp_ms INTEGER NOT NULL, session_id INTEGER NOT NULL,
  commit_id INTEGER NOT NULL REFERENCES commits(id),
  PRIMARY KEY (timestamp_ms, session_id, commit_id)
);
CREATE INDEX idx_duplicate_commits_commit_id ON duplicate_commits(commit_id);
CREATE TABLE focus_dwells (
  id INTEGER PRIMARY KEY,
  started_at_ms INTEGER NOT NULL, ended_at_ms INTEGER NOT NULL, duration_ms INTEGER NOT NULL,
  app TEXT NOT NULL, window_title TEXT NOT NULL, peer_name TEXT,
  control_id INTEGER NOT NULL DEFAULT 0, commit_count INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_focus_dwells_time ON focus_dwells(ended_at_ms, app);
CREATE INDEX idx_focus_dwells_app_dur ON focus_dwells(app, duration_ms);
CREATE TABLE compilations (
  id INTEGER PRIMARY KEY, created_at_ms INTEGER NOT NULL,
  perspective TEXT NOT NULL, date_label TEXT NOT NULL, commit_count INTEGER NOT NULL,
  report_json TEXT NOT NULL, report_markdown TEXT NOT NULL, edited_markdown TEXT
);
CREATE INDEX idx_compilations_created ON compilations(created_at_ms DESC, id DESC);
```

`superseded_by IS NULL` 表示有效提交。唯一约束和 `duplicate_commits` 支持幂等导入，`session_id` 保留原始 64 位位型。`compilations` 是已保存的报告快照，`edited_markdown` 为用户手动修订并持久化的 Markdown 副本（`NULL` 表示展示原始 `report_markdown`）；打开旧库时自动执行 `ALTER TABLE compilations ADD COLUMN edited_markdown TEXT` 迁移。

打开旧库时自动补建 `focus_dwells` 表和索引，并给 `commits` 增加可空的 `dwell_ms` 列。Rime 提交、翻译条发送、UIA 清空提交都可附带从本次聚焦开始到发送时的毫秒数，最多 300000 ms。旧记录、无法匹配焦点或发送时不足 1000 ms 的记录使用 NULL。导出的 NDJSON 仅在有值时写入 `data.dwell_ms`，旧日志可直接导入。

每次正常权限的可编辑焦点持续至少 1000 ms，写入一条独立的停留记录。窗口、进程、控件或联系人切换会结算上一条，标题更新可沿用同一条。密码框、黑名单、自排除进程、高权限窗口和不可编辑焦点都会结束计时。系统键鼠空闲满 5 分钟时，结束时间回溯到最后一次系统输入，此次计入的时长上限为 5 分钟。恢复操作后重新计时。后台停止时结算当前会话。

`started_at_ms` 和 `ended_at_ms` 使用 Unix 毫秒，`duration_ms` 来自单调时钟。`commit_count` 记录该次聚焦内的发送次数，可以为零。全局及按应用的 `dwell_sessions` 和 `total_dwell_ms` 只汇总独立停留记录，避免重复累加每次提交的时长。区间查询按结束时间取闭区间，设置上限时取最近的若干条并按时间正序返回。`save_compilation` 使用本机时区写入 `date_label`（`date(?1 / 1000, 'unixepoch', 'localtime')`），`CompileWindow::Today` 按本机时区零点起算（Windows 通过 `GetTimeZoneInformation` 获取偏移）。`purge_older_than` 清理截止点之前的 `focus_dwells`（`ended_at_ms`）、`compilations`（`created_at_ms`）与 `commits`（`timestamp_ms`），返回值仍为删除的提交数。

复盘按应用与联系人汇总选定区间内的停留时长、次数与发送数。联系人缺失时依次采用窗口标题和应用名。原始语境留在本机，汇总与提交共同经过隐私网关后入队。启用联系人登记时，两种记录中的联系人均参与假名替换。停留复盘关闭自动登记时，已识别且未登记的联系人使用不可还原的 `[SECRET]` 掩码。

连接启用 `PRAGMA secure_delete = ON`、`PRAGMA journal_size_limit = 16777216`（16 MiB）与 `PRAGMA temp_store = MEMORY`，后台定期执行非阻塞 `PRAGMA wal_checkpoint(PASSIVE)`，并维护以下全文索引。FTS5 可用时按 `rowid = commits.id` 写入并启用 `secure-delete` 配置；每个查询词都至少三个字符时可用 trigram 筛出候选，短词或缺少 FTS5/trigram 时回退到有效记录匹配。`recall_for_context` 与 `search_hud_memories` 会按 `ORDER BY timestamp_ms DESC, id DESC` 限制候选扫描规模。`delete_commit` 通过递归 CTE 级联删除目标提交及其所有经 `superseded_by` 指向的被取代草稿，同步清理 `duplicate_commits` 与 `commits_fts`；`purge_older_than` 删除过期提交时解除剩余提交对已删行 `superseded_by` 的引用，并修剪 `commits_fts` 中已无对应 `commits` 行的孤立索引项。`CompileRange` 使用毫秒时间边界选择有效提交。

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

对 ASCII 域分隔串 `typeriary/privacy-gateway/aes-256-gcm/v1`、一个 NUL 字节及 32 字节主密钥依次做 SHA-256，所得 32 字节作为 AES-256-GCM 密钥。每次加密随机生成 12 字节 nonce；`ciphertext` BLOB 含密文和 GCM 认证标签。实体明文为含 `canonical` 与 `aliases` 的 JSON，AAD 为代号字节（如 `[P1]`、`[PROJ_1]`）。校验行的明文及 AAD 均为 `typeriary privacy vault v1`，错误密钥会导致认证失败；若 `entities` 表非空而 `vault_key_check` 缺失，`Vault::open` 与 `Vault::verify_key` 均拒绝继续并报错，避免覆盖现有加密映射。遗忘实体删除映射，历史明文提交及已还原的报告仍属记忆库。见 [Vault](../../poc/privacy-gateway/src/vault.rs)。

## queue.sqlite3

队列连接启用 `PRAGMA journal_mode = DELETE` 与 `PRAGMA secure_delete = ON`。

```sql
CREATE TABLE jobs (
  id INTEGER PRIMARY KEY, payload TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('PENDING','RUNNING','DONE','RETRY_WAIT','FAILED')),
  attempts INTEGER NOT NULL DEFAULT 0, due_at INTEGER NOT NULL DEFAULT 0,
  lease_until INTEGER, result TEXT, last_error TEXT,
  created_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE queue_health (
  id INTEGER PRIMARY KEY CHECK (id = 1), offline INTEGER NOT NULL
);
```

`payload` 是经秘密检测与实体替换的编译请求 JSON。初始为 `PENDING` 并记录 `created_at_ms`（Unix 毫秒，打开旧库时自动补列并默认 `0`）；领取时进入 `RUNNING` 并增加 `attempts`，租约 5 分钟。成功写入经保护的 `result` 并进入 `DONE`；临时错误转 `RETRY_WAIT`，在 `due_at` 后可再次领取（1 秒起指数退避，上限 5 分钟）；永久错误为 `FAILED`。过期运行租约允许重领，完成时核对尝试次数。`due_at` 与 `lease_until` 为 Unix 毫秒。`MemoryStore::purge_older_than` 会同步调用 `Queue::purge_older_than` 清理 `created_at_ms <= cutoff` 的 `DONE`/`FAILED`/`RETRY_WAIT` 历史任务；交互编译前也会通过 `cancel_retry_wait` 丢弃过期重试任务。健康表保存单行离线标记。读取结果时在本机还原已登记实体，`[SECRET]` 继续保留。见 [Queue](../../poc/privacy-gateway/src/queue.rs)。

## config.json、vault.key 与 privacy-lock-state.json

Windows 保存配置时，对顶层 `api_key` 与 `translate.api_key` 使用当前用户 DPAPI（`CryptProtectData`）；JSON 表示为 `dpapi:` 加密文的十六进制，空值可为 `null`。读取用 `CryptUnprotectData`，旧版明文配置在下一次正常保存时受保护。`PublicConfig` 对两组凭据分别仅暴露 `has_api_key` 和 `api_key_hint`。界面与桌面壳状态持久化字段包含 `ui_theme`、`ui_color_mode`、`onboarding_dismissed`（布尔，是否已关闭开箱引导条）与可选 `window_bounds`（`{x, y, width, height, maximized}`，启动时自动钳位至当前有效显示器工作区）。

开启记忆库隐私锁并发生密码校验失败时，桌面服务在数据目录原子写入 `privacy-lock-state.json`，记录 `failed_attempts` 与 `locked_until_unix_ms`，以便错密冷却跨进程重启生效；解锁、改密、关闭隐私锁成功或隐私锁关闭状态下启动服务时删除该状态文件。见 [桌面服务](../../mvp/src/gui_server.rs)。

主密钥独立于数据库。`load_or_create_vault_key` 优先解析 `TYPERIARY_VAULT_KEY`（32 字节，64 个十六进制字符）；设置了无效值会报错。未设置时读取同一数据目录的 `vault.key`，文件缺失则生成新密钥并原子发布。Windows 写入路径对新生成密钥使用 DPAPI 保护（`dpapi:` 前缀）并兼容读取旧版 64 位十六进制纯文本文件。请保留与假名库匹配的密钥并限制文件 ACL。CLI 的 `compile` 与控制台共用上述环境变量/文件优先级。见 [配置与密钥](../../mvp/src/config.rs)。
