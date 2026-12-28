# 本地存储协议

默认数据根为 `%USERPROFILE%\.typeriary\`。CLI 的 `--data-dir DIR` 可将整组数据指向独立目录。文件在使用相应功能时创建。SQLite 的 WAL/SHM 等侧文件属于同一隐私边界；备份应使用一致的数据库快照。

## 目录总览（含 `<llm_root>` 独立模型库）

```text
<data_dir>/
  memory.sqlite3                 明文记忆、停留记录、复盘报告及 §8.4 溯源列
  vault.sqlite3                  AES-256-GCM 假名库及 vault_meta.privacy_revision
  vault.key                      独立 32 字节主密钥（Windows 默认 dpapi: 保护）
  queue-v2.sqlite3               目标隔离任务队列、目标健康度与每日计划去重表
  queue.sqlite3                  旧版队列（升级时由 quarantine_legacy_queue 隔离清空）
  config.json                    v2 配置、修订号与来源绑定 DPAPI 凭据
  privacy-lock-state.json        错密冷却持久化（解锁/关闭后删除）
  compile-lease.json             跨进程复盘独占租约与翻译暂停协调
  llm/
    runtime-state.json           受 DPAPI 令牌保护的内置 llama-server 实例状态
  voice/                         离线 sherpa-onnx 运行时与 SenseVoiceSmall int8 模型
  updates/                       GitHub Release 自动更新缓存（state.json 与经 SHA-256 校验的安装包）

<llm_root>/                      默认 <data_dir>/llm/，可独立配置到其他本地磁盘
  runtime/<build>/<backend>/     llama-server（b13368）及配套 DLL
  models/                        独立受管 GGUF 文本权重（排除 mmproj）
  manifests/                     来源、版本、字节数、SHA-256 与许可证清单
  staging/                       下载/导入临时目录（校验通过后原子就位）
```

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
  report_json TEXT NOT NULL, report_markdown TEXT NOT NULL, edited_markdown TEXT,
  range_start_ms INTEGER, range_end_ms INTEGER, tz_name TEXT, project_filter TEXT,
  is_complete INTEGER NOT NULL DEFAULT 0, backend_kind TEXT NOT NULL DEFAULT 'unknown',
  service_identity TEXT, model_id TEXT, prompt_version TEXT,
  privacy_revision INTEGER, source_revision INTEGER,
  source_commit_ids_json TEXT, source_dwell_ids_json TEXT, parent_summary_ids_json TEXT
);
CREATE INDEX idx_compilations_created ON compilations(created_at_ms DESC, id DESC);
CREATE TABLE store_revisions (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  source_revision INTEGER NOT NULL DEFAULT 1,
  destructive_revision INTEGER NOT NULL DEFAULT 1
);
```

- `superseded_by IS NULL` 表示有效提交。唯一约束和 `duplicate_commits` 支持幂等导入，`session_id` 保留原始 64 位位型。
- `compilations` §8.4 溯源与覆盖列：`range_start_ms`、`range_end_ms`（毫秒闭区间）、`tz_name`、`project_filter`、`is_complete`（是否完整覆盖请求范围）、`backend_kind`（默认 `'unknown'`，区分真实推理与 `offline_mock`）、`service_identity`、`model_id`、`prompt_version`、`privacy_revision`、`source_revision`、`source_commit_ids_json`、`source_dwell_ids_json`、`parent_summary_ids_json`。`edited_markdown` 为用户手动修订副本（`NULL` 表示原稿）。打开旧库时自动通过 `COMPILATION_EXTRA_COLUMNS` 补齐缺失列。
- `store_revisions` 单行表维护两个单调递增修订号：`source_revision` 反映任何来源变动（写入、替换、删除、清理），`destructive_revision` 专门反映删除/过期清理；保存报告前在来源库事务内校验 `destructive_revision`，不匹配则返回 `StaleDestructiveRevision`。
- 停留记录 `focus_dwells` 与 `commits.dwell_ms` 逻辑保持不变（阈值 1000 ms，空闲 5 分钟回溯，上限 300000 ms）。连接启用 `PRAGMA secure_delete = ON`、`PRAGMA journal_size_limit = 16777216`（16 MiB）、`PRAGMA temp_store = MEMORY`，维护 FTS5 trigram 索引 `commits_fts` 与后台 `PASSIVE` WAL checkpoint。
- `purge_older_than` 删除截止点之前的 `focus_dwells`、`compilations` 与 `commits`，并联动清理 `queue-v2.sqlite3`（及兼容时的旧 `queue.sqlite3`）过期任务。

```sql
CREATE VIRTUAL TABLE commits_fts USING fts5(
  text, peer_name, window_title, app, tokenize='trigram'
);
```

实现见 [MemoryStore](../../mvp/src/store.rs) 和 [编译入口](../../mvp/src/compile/mod.rs)。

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
CREATE TABLE vault_meta (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  privacy_revision INTEGER NOT NULL CHECK (privacy_revision >= 1)
);
```

`vault_meta.privacy_revision` 在建库时自动初始化为 `1`，并在每次 `register` 与 `forget` 事务内单调递增，供 `QueueV2` 与 `compilations` 校验脱敏规则是否变更。AES-256-GCM 密钥由 ASCII 域分隔串 `typeriary/privacy-gateway/aes-256-gcm/v1`、NUL 字节及 32 字节主密钥经 SHA-256 派生。实体明文为含 `canonical` 与 `aliases` 的 JSON，AAD 为代号字节。若 `entities` 非空而 `vault_key_check` 缺失，`Vault::open` / `verify_key` 拒绝继续。见 [Vault](../../poc/privacy-gateway/src/vault.rs)。

## queue-v2.sqlite3 与旧队列隔离

队列连接启用 `PRAGMA journal_mode = DELETE` 与 `PRAGMA secure_delete = ON`。第一期起所有新任务仅进入 `queue-v2.sqlite3`：

```sql
CREATE TABLE jobs_v2 (
  job_id TEXT PRIMARY KEY,
  purpose TEXT NOT NULL,
  execution_source TEXT NOT NULL,
  target_kind TEXT NOT NULL,
  service_identity TEXT NOT NULL,
  model_id TEXT NOT NULL,
  routing_revision INTEGER NOT NULL,
  auth_scope TEXT NOT NULL,
  range_start_ms INTEGER NOT NULL,
  range_end_ms INTEGER NOT NULL,
  tz_name TEXT NOT NULL,
  project_filter TEXT,
  perspective TEXT NOT NULL,
  prompt_version TEXT NOT NULL,
  privacy_revision INTEGER NOT NULL,
  source_revision INTEGER NOT NULL,
  source_refs_json TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN (
    'PENDING', 'RUNNING', 'RETRY_WAIT', 'CANCELLING', 'CANCELLED', 'DONE', 'FAILED'
  )),
  attempts INTEGER NOT NULL DEFAULT 0,
  lease_generation INTEGER NOT NULL DEFAULT 0,
  due_at_ms INTEGER NOT NULL DEFAULT 0,
  lease_until_ms INTEGER,
  deadline_ms INTEGER NOT NULL,
  protected_intermediate_json TEXT,
  protected_result_json TEXT,
  last_error TEXT,
  created_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_jobs_v2_target_state
  ON jobs_v2 (target_kind, service_identity, model_id, routing_revision, auth_scope, state, due_at_ms);

CREATE TABLE queue_target_health (
  target_kind TEXT NOT NULL,
  service_identity TEXT NOT NULL,
  model_id TEXT NOT NULL,
  routing_revision INTEGER NOT NULL,
  auth_scope TEXT NOT NULL,
  offline INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (target_kind, service_identity, model_id, routing_revision, auth_scope)
);

CREATE TABLE scheduled_runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  schedule_id TEXT NOT NULL,
  local_date TEXT NOT NULL,
  job_id TEXT,
  status TEXT NOT NULL,
  reason TEXT,
  range_start_ms INTEGER,
  range_end_ms INTEGER,
  created_at_ms INTEGER NOT NULL,
  UNIQUE(schedule_id, local_date)
);
```

- **目标隔离**：`claim`、`renew_lease`、`queue_target_health` 与重试均严格匹配 `(target_kind, service_identity, model_id, routing_revision, auth_scope)`，禁止跨目标重放。`jobs_v2` 只保存来源引用（`source_refs_json`）与受保护中间/最终结果，不保存明文密钥或可直接重发的提示词。
- **取消与失效**：`CANCELLING` 与 `CANCELLED` 任务在租约过期后绝不被重新派发；删除提交、过期清理或假名库变更后调用 `invalidate_by_revision` 使受影响任务失效。
- **每日计划去重（Phase 2）**：`scheduled_runs` 依赖 `UNIQUE(schedule_id, local_date)` 保证同日重复触发、进程重启或时钟回拨最多执行一次，并记录跳过原因与覆盖区间。
- **旧队列隔离**：升级时 `quarantine_legacy_queue` 将旧 `queue.sqlite3` 中未完成的 `PENDING` / `RETRY_WAIT` / `RUNNING` 行标记作废并清空 `payload` 为空串，绝不自动导入或回写旧库。见 [QueueV2](../../poc/privacy-gateway/src/queue.rs)。

## 运行时与互斥状态文件

| 文件 | 关键字段与语义 |
| --- | --- |
| `<data_dir>/compile-lease.json` | `{ last_generation, active: Option<{ job_id, lease_generation, source, phase, owner_pid, owner_create_time, started_at_ms, heartbeat_at_ms, cancel_requested }> }`。受 `(SID, 规范化 data_dir)` 命名互斥量串行保护，按 `(job_id, lease_generation)` 围栏更新/释放，并通过 PID + 进程创建时间识别崩溃或 PID 复用。 |
| `<data_dir>/llm/runtime-state.json` | `{ generation, instance_id, pid, process_creation_time, exe_path, host, port, model_id, model_path, backend, runtime_build, ctx_size, idle_seconds, protected_api_key, started_at_ms }`。`protected_api_key` 为当前用户 DPAPI 保护的 32 字节临时令牌，不出现在任何公开状态 API 中。 |
| `<data_dir>/privacy-lock-state.json` | `{ failed_attempts, locked_until_unix_ms }`，用于跨进程重启保持错密冷却（重启加载上限 30 秒）；成功解锁、改密或关闭后删除。 |

## config.json v2 与 vault.key

`config.json` v2（`schema_version: 2`）在加载时执行严格的 v2 结构规范化与字段校验。核心字段：

- **并发修订号**：`config_revision`（整份配置版本）、`routing_revision`（仅在路由/凭据/授权变化时递增）、内部逐字段戳 `field_revisions`（支持 `GuiConfig::update_serialized` 在无关字段上无冲突合并，在重叠字段过期时返回 `409 Conflict`）。
- **主引擎与本机目标**：`mode`（`builtin_local` / `external_local` / `remote_api`）、`builtin`（`preset`: `qwen3.5-9b`|`qwen3.5-4b`, `llm_root`, `idle_minutes`: `5|10|30|60|null` 默认 `10`, `ctx_size` 默认 `32768`）、`external_local`（`base_url`, `model`, DPAPI `api_key`, `api_key_origin`, `local_confirmed_identity`, `trusted_unknown_log_policy_identity`, `strata_unload_authorized_identity`）、`remote_api`（`endpoint`, `model`, DPAPI `api_key`, `api_key_origin`）、`last_local_target`（记录最近一次启用的本机目标供远程复盘时继续翻译）。
- **每日自动复盘（Phase 2）**：`daily_review`（`enabled`: 默认 `false`, `local_time`: 默认 `"21:00"`, `target`: `follow_main` | `{ kind: "builtin", preset }` | `external_local` | `remote_api`）。
- **实时翻译配置（`translate`）**：旧版扁平字段 `provider_mode`、`local_model`、`api_endpoint`、`api_model`、`api_key`、`clear_api_key` 仍被拒绝写入（HTTP `400`）。新增 `backend`（`local` | `cloud`，默认 `local`）、`cloud_debounce_ms`（默认 `1000`，范围 `1000..=5000`）与 `cloud`（`provider`: `doubao` | `deepseek` | `glm` | `custom`）：内置槽位 `doubao`/`deepseek`/`glm` 仅存 DPAPI 保护的 `api_key`（官方 HTTPS 地址与模型固定为 `doubao-seed-2-1-lite-260915` / `deepseek-chat` / `glm-4.5-flash`）；客制化槽位 `custom` 存 `endpoint`（HTTP/HTTPS）、`model`、DPAPI 保护的 `api_key` 与来源绑定 `api_key_origin`。
- **v1 → v2 启动静默迁移**：老版本（缺 `schema_version` 或 `< 2` 且含旧字段/旧模式）在 `GuiConfig::load_and_migrate`（`GuiServer::start` 与 `daemon::run` 启动时）自动无损升级为 v2 并原子回写：丢弃所有已移除的扁平 `translate.*` 远程字段（保证不会把旧自定义地址带入新版），将旧 `local_model` 映射至 `builtin.preset`，将旧 `custom_api` 的有效 HTTPS 复盘配置迁入 `remote_api`（同时绑定 `api_key_origin` 并经 DPAPI 保护），其余无效/非 HTTPS 端点回落至 `builtin_local`。`GuiConfig::load` 保持只读不修改磁盘。
- **桌面与隐私锁字段**：`privacy_lock`、`analysis_think`、`blocked_processes`、`retention_days`、`adapters_path`、`autostart`、`minimize_to_tray`、`recall_hud_enabled`、`recall_hud_hotkey`、`ui_theme`、`ui_color_mode`、`onboarding_dismissed`、`window_bounds`、`rime_fuzzy`、`voice_input`、`update`（`auto_check`、`auto_download`，均默认 `true`）、`prompts`。

Windows 保存配置时，外部本机与公网 API Key 分别使用当前用户 DPAPI 保护（`dpapi:` 十六进制前缀），并严格绑定 `api_key_origin`（更改来源自动清空）。`PublicConfig` 仅暴露 `has_api_key`、`api_key_hint` 与 `api_key_origin`。主密钥 `load_or_create_vault_key` 优先解析 `TYPERIARY_VAULT_KEY`（64 位十六进制），缺失时读取 DPAPI 保护的 `vault.key`（兼容旧版纯文本）。见 [配置与密钥](../../mvp/src/config.rs)。
