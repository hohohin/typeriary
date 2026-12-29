# 桌面回环 HTTP API

控制面运行期间，`tiny_http` 监听 `127.0.0.1:0`，由操作系统选择端口。桌面窗口打开 `GET /?token=<会话令牌>`；服务端校验查询参数后，在返回内嵌 HTML 时注入本次启动随机生成的 token、每请求独立的 CSP `nonce`，以及当前生效的 `data-ui-theme`、`data-theme`（`system`/`light`/`dark`）、`data-initial-tab`（`memory`/`model`）与全量主题 CSS（`ThemeRegistry::render_all_themes_css()`），实现首屏零闪烁且不受 WebView2 临时端口 `localStorage` 隔离影响。除 `(GET, "/")`（校验 `?token=`）与 `(GET, "/favicon.ico")` 外，所有请求（包括全部 `/api/*` 及其他路径）都必须携带 `X-Typeriary-Token` 请求头，传查询参数不能替代此头。令牌和完整入口 URL 都应按凭据处理。长期 Agent 接入可使用 stdio MCP。

页面使用 `Cache-Control: no-store`、`Referrer-Policy: no-referrer` 和 `X-Content-Type-Options: nosniff`。页面的 CSP 如下，`<nonce>` 为每次 `GET /` 请求独立生成的 16 字节随机十六进制值（与会话 `token` 分离）。

```text
default-src 'none'; script-src 'nonce-<nonce>'; style-src 'nonce-<nonce>'; img-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'
```

`GET /favicon.ico` 无需令牌，返回应用图标（`image/x-icon`）。无参数时返回默认编译时图标（`Cache-Control: public, max-age=86400`）；带 `?theme=<id>` 时按对应主题图标色板实时渲染（`Cache-Control: no-store`）。

所有请求在令牌校验前先校验 `Host` 与 `Origin` 请求头：必须携带恰好一个合法 `Host`（`127.0.0.1:<port>` 或 `localhost:<port>`，`localhost` 不区分 ASCII 大小写），以及可选的单个合法 `Origin`（`http://127.0.0.1:<port>` 或 `http://localhost:<port>`）；缺失 `Host`、值非法或出现重复头时直接返回 **403**。`GET /?token=` 与请求头 `X-Typeriary-Token` 均采用恒定时间字节比较，校验失败返回 **401**。

JSON/流响应使用 `no-store` 和 `nosniff`。配置返回 `PublicConfig`，仅提供 `external_local` / `remote_api` API Key 的存在标记、掩码提示与绑定来源。常规 JSON 请求体上限为 64 KiB（`POST /api/compilations/edit` 上限为 512 KiB）。服务将耗时测试/流式/探测/卸载接口（`POST /api/translate/test`、`/api/translate/test/stream`、`/api/test-connection`、`/api/llm/discover`、`/api/llm/unload`）与常规控制面接口隔离并发配额，且**绝不在网络等待期间持有 `privacy_lock`、`controls` 或配置写锁**。常规成功状态为 200；常见错误为 `400` 参数错误、`401` 令牌错误、`403` 来源/Host 非法或口令错误、`404` 未匹配方法/路径或记录不存在、`409` 配置版本重叠冲突、`413` 请求体超限、`423` 记忆库已锁定、`429` 错密冷却中、`503` 并发请求已满。

> **协议变更**：模型准备与安装统一由 `GET/POST /api/llm/setup` 提供（支持 `"install"` 与 `"cancel"`，本地 GGUF 离线导入通过 CLI `typeriary llm import` 执行）；原 `translate.{provider_mode,local_model,api_endpoint,api_model,api_key,clear_api_key}` 与未知 `mode`（如旧 `custom_api` 等非三态值）写入一律返回 HTTP `400`。

## 状态与模型

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/state` | 无请求体。返回 `data_dir`、`config_revision`、`routing_revision`、`daemon_running`、`daemon_error`、`translate_pause`（含 `compile_paused` 与未锁定的 `compile_pause_reason`）、公开 `config`（`translate.cloud.{doubao,deepseek,glm}` 仅含固定 `model`、`effective_model`、`has_api_key`、`api_key_hint`、`can_reuse_review_key`；`translate.cloud.custom` 另含 `endpoint` 与 `api_key_origin`）、`privacy_lock`、`default_prompts`、`stats`、`local_llm`（含 `installed_backends` 与可选 `runtime.fallback` 回退通知）、`external_local`、`active_local_target`、`active_translate_target`、`translate_cloud_providers`（火山豆包、DeepSeek、智谱 GLM 与 `+ 自定义` 链路元数据）、`setup_job`、`compile_job`（解锁态省略重型 `trace` 正文仅保留 `has_trace`；兼容回退需下载时含 `fallback_download_required`）、`trace_report_ids`（仅解锁态，当前运行内存中保留智能体轨迹的报告 ID 列表）、`latest_compilation`、`update`（当前版本、GitHub Release 状态、校验和、进度与策略）、`daily_review_status`（锁定时仅保留非敏感状态摘要）、`daily_review_impact_warning`（锁定时为 `false`）；Windows 另提供 `rime`、`rime_setup_job`、`voice`、`voice_setup_job`。 |
| `GET /api/themes` | 返回 `active_theme`、`color_mode`、`themes_dir`、`themes` 与 `custom_css_rules`。 |
| `POST /api/themes/reload` | 重新扫描 `<data_dir>/themes/*.json`，通过安全 CSS 颜色校验后刷新服务端注册表与原生窗口/浮窗。 |
| `GET /api/config` | 返回当前 `PublicConfig`（包含 `config_revision` 与 `routing_revision`）。 |
| `POST /api/config` | JSON 为部分 `ConfigUpdate`，可选传 `expected_revision`（整数）。采用 `GuiConfig::update_serialized`：无关字段变化时自动合并；**若本次触及字段自 `expected_revision` 以来已被其他进程修改，则返回 HTTP `409` 冲突**。`mode` 仅接受 `builtin_local` / `external_local` / `remote_api`；拒绝已移除的 `translate.*` 独立 API 字段（`400`）。`builtin.idle_minutes` 可取 `5`/`10`/`30`/`60`/`null`（缺省 `10`）。锁定时仅拦截记忆域字段 `LOCKED_MEMORY_CONFIG_DENYLIST`（`prompts`、`daily_review`、`analysis_think`、`register_peers`、`retention_days`、`clear_retention_days`）返回 `423`，其余非记忆设置正常可写。Phase 2 切换 `mode` 至 `remote_api` 且 `daily_review.enabled && target == follow_main` 时返回 `daily_review_impact_warning: true`。 |
| `POST /api/daemon` | `{"action":"start"}` 或 `{"action":"stop"}`，返回 `daemon_running`、`daemon_error`。 |
| `POST /api/llm/discover` | 仅在用户主动触发时探测已保存地址、本机监听端口与常用端口（8080/8000/1234），不附带密钥或草稿，禁止局域网扫描；返回 `{"candidates":[...]}` 并更新 20 秒展示缓存（不隐式切换）。 |
| `POST /api/test-connection` | 验证用户指定的目标（省略 `mode` 时默认 `remote_api`），遵守本机/公网 HTTPS（IP 固定 + `RemoteStrict`）校验；`external_local` 执行严格模型存在性校验、未加载显存唤醒确认门控（`requires_wake_confirm` / `allow_wake`）以及真实 1-token `POST /v1/chat/completions` 推理探测（严禁隐式替换单模型），返回 `ok`、`latency_ms`、`inference_ms`、`requires_wake_confirm`、`message`。 |
| `GET /api/llm/setup` | 可选查询参数 `task_id`。返回安装/取消任务状态。 |
| `POST /api/llm/setup` | `action` 支持 `"install"` 与 `"cancel"`（按 `task_id` 去重/取消）；可选 `preset`、`backend`（`cuda-13.5` / `cuda-12.4` / `vulkan` / `cpu`；`cancel` 传入则返回 `400`）、`llm_root`、`mirror_url`。完成后提交配置前重新核验未锁定且路由未漂移；本地 GGUF 离线导入使用 `typeriary llm import --path <gguf-path>`。 |
| `POST /api/llm/unload` | `{"target":"builtin"|"external_local","model_id?":"...","authorize_once?":bool}`。`builtin` 停止经核验的受管实例；`external_local` **严禁使用 20 秒展示缓存**，必须直读实时 Strata 状态，仅在绑定服务身份授权且全部客户端空闲时发出 `POST /v1/unload`。 |
| `POST /api/llm/remove` | `{"filename":"..."}`。仅允许删除 `<llm_root>/models/` 下已确认且未在使用的受管 GGUF 文件，不接受任意路径。 |
| `POST /api/translate/resume` | 清除本次运行的会话暂停和已静音对话框；**无法清除活跃的 `compile_paused` 复盘租约**。 |
| `POST /api/translate/test` | `{"text":"示例","translate":{}}`。使用当前生效的翻译通道（本机 `VerifiedLocalTarget` 或云端 `VerifiedCloudTranslateTarget`），禁止请求体覆盖目标/端点/凭据；云端强制单段直译并在出站前执行本机秘密拦截；复盘中拒绝请求。返回 `ok`、`translated`、`ttft_ms`、`latency_ms`、`message`。 |
| `POST /api/translate/test/stream` | 同上，返回 `application/x-ndjson`（`event:"delta"` / `event:"done"`；若兼容回退后端尚未安装，`done` 含 `fallback_download_required` 结构化提示）。 |

## 记忆库隐私锁

隐私锁默认关闭，**仅保护历史记忆查看与记忆库治理**（记忆库页、Recall HUD 及基于历史共现词的 Rime 语境重排），不阻断实时翻译、离线语音、模型管理、输入法管理、健康自检或非记忆设置。开启后，桌面控制台启动或隐藏到托盘都会上锁。记忆检索、复盘和隐私词表共用当前服务会话的解锁状态。锁定期间，桌面检索浮窗暂停，采集、实时翻译、离线语音与已启用的第二期自动复盘继续运行。

以下接口都要求会话令牌，成功时返回 `{"enabled":bool,"unlocked":bool,"locked":bool}`：

| 方法和路径 | 请求与效果 |
| --- | --- |
| `GET /api/privacy-lock` | 查询当前会话状态。 |
| `POST /api/privacy-lock/enable` | 传入 `password`（4–128 Unicode 字符，含非控制字符）。保存后立即解锁，重复开启返回 `400`。 |
| `POST /api/privacy-lock/unlock` | 传入 `password`。校验成功后解锁并清除失败计数。 |
| `POST /api/privacy-lock/lock` | 立即锁定已开启的隐私锁。 |
| `POST /api/privacy-lock/change` | 传入 `current_password` 和 `new_password`。验证当前密码后更新哈希并解锁。 |
| `POST /api/privacy-lock/disable` | 传入 `password`。验证通过后关闭并清除口令校验材料。 |

密码错误返回 **403**；连续 5 次失败触发指数冷却（5s → 10s → 20s → 30s 上限），冷却期返回 **429**，状态持久化至 `privacy-lock-state.json`。

锁定期间，仅以下记忆域请求返回 **423**（`{"error":"记忆库已锁定，请先输入密码解锁","locked":true}`）：
- `GET`: `/api/recall`、`/api/compilations`、`/api/compile`、`/api/vault`。
- `POST`: `/api/commits/delete`、`/api/commits/purge`、`/api/import-ndjson`、`/api/compile`、`/api/compile/cancel`、`/api/compilations/edit`、`/api/daily-review/catch-up`、`/api/vault/register`、`/api/vault/forget`。
- `POST /api/config` 仅拦截 `LOCKED_MEMORY_CONFIG_DENYLIST` 六键（`prompts`、`daily_review`、`analysis_think`、`register_peers`、`retention_days`、`clear_retention_days`），含任一上述键整笔返回 **423**；其余非记忆字段正常放行。

`GET /api/state` 锁定时将 `stats`、`latest_compilation` 裁剪为 `null`，隐藏 `prompts`、`daily_review`、`daily_review_impact_warning` 与 `compile_pause_reason`，并将 `compile_job`、`daily_review_status` 裁剪为不含敏感详情的摘要；`local_llm`、`external_local`、`active_local_target`、`setup_job` 与 `daemon_error` 等非记忆状态正常返回。

## 输入法与离线语音部署（Windows）

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/rime/setup` | 返回部署任务状态（含 `step_index`、`step_total`、`step_label`、`warning`）和 `rime` 检测结果（含 `weasel_version`、`weasel_version_warning`、`weasel_ipc_warning`、`weasel_needs_signout`、`grammar_installed`、`grammar_size_bytes`）。 |
| `POST /api/rime/setup-all` | 一键配齐「小狼毫（锁定经验证稳定版 `0.17.4`）→ 雾凇拼音 → 可选万象语法模型（默认 `include_grammar: true`）→ 单次部署插件与最佳配置」；已装项自动跳过，语法下载失败时写 `warning` 并保底部署雾凇与插件。 |
| `POST /api/rime/install` | 启动 Weasel 安装流程（`winget` 锁定 `--version 0.17.4` 并在不可用时回退官方 GitHub Release SHA-256 校验静默安装包，规避 `0.18.0` 跨 DPI 候选框裁切与卡死回归）。 |
| `POST /api/rime/switch-weasel` | 用户显式确认后将异常版本小狼毫（`0.18.0` 或系统目录 `weasel.dll` 错配状态）单次 UAC 静默替换为经 SHA-256 校验的 `0.17.4` 官方安装包并重新部署（保留 `%APPDATA%\Rime` 全部词库与配置）；为避免在活跃桌面会话中静默造成新旧 `weasel.dll` / `WeaselServer` `Boost.Serialization` IPC 冲突弹窗（`IPC exception`），应用安装包更新过程不再静默热替换小狼毫。 |
| `POST /api/rime/signout-windows` | 用户显式确认后调用 `ExitWindowsEx(EWX_LOGOFF, 0)` 注销当前 Windows 会话，彻底释放已打开进程中驻留的旧版 `weasel.dll` 组件以消除跨版本 `IPC exception` 弹窗（Rime 配置任务运行中时拒绝）。 |
| `POST /api/rime/install-ice` | 安装/更新雾凇拼音；支持 Git 失败回退 ZIP 与 `TYPERIARY_RIME_ICE_URL` 离线源。 |
| `POST /api/rime/install-grammar` | 下载并挂载万象中文语法模型（`wanxiang-lts-zh-hans.gram`）后重新部署；支持 `TYPERIARY_RIME_GRAMMAR_URL`。 |
| `POST /api/rime/deploy` | 部署 Typeriary 插件、横排样式、`default.custom.yaml`（含 `ascii_commit_code` 与 `lock_half_shape`）、`typeriary_context` 滤镜、粤语混输词表、`auto_pair_punct`、大写拼写方案 `recognizer/patterns/uppercase` 冲突清理及条件语法补丁。 |
| `POST /api/rime/uninstall` | 移除 Typeriary 托管插件与补丁（保留用户自有词库与 `.gram` 文件）。 |
| `GET /api/voice/setup` | 返回离线语音安装任务状态和 `voice` 检测结果。 |
| `POST /api/voice/install` | 安装 `sherpa-onnx` 运行时与 SenseVoiceSmall int8 模型到 `<data_dir>/voice/`。 |

## 编译、每日复盘、检索与导入

| 方法和路径 | 请求与返回 |
| --- | --- |
| `POST /api/compile` | `{"perspective":"daily"|"weekly"|"handoff","range?":"today"|"yesterday"|"last_7_days"|"all","since_ms?":u64,"until_ms?":u64}`。**拒绝客户端传入 `execution_source` 字段（HTTP `400`）**，执行来源固定由服务端标记。返回含 `job_id` 的任务快照。 |
| `GET /api/compile` | 423 门控。查询 `running`、`phase`、`job_id`、`perspective`、`error`、`report`、`audit`（凭据掩码为 `[credential hidden]`）、Phase 2 分段进度（`chunk_index`、`chunk_total`、`coverage_gaps`）、`started_at_ms`、`completed_at_ms`、`has_trace` 与**仅保留在当次运行内存中的** `trace`（含多步 `steps[]` 的 `system_prompt` / 脱敏 `user_payload` / 流式 `thinking` / `raw_output` / `ttft_ms` / `duration_ms`，以及不含 `[SECRET]` 的 `entity_map`）。支持可选查询参数 `?report_id=<i64>` 或 `?job_id=<str>` 回查内存 FIFO 环形历史（上限 16 条，未命中返回 `404`）。删除单条记忆、过期清理或遗忘假名实体时同步擦除内存中已完成任务的 `trace` 与 `audit`。 |
| `POST /api/compile/cancel` | `{"job_id":"..."}`。按 `job_id` 幂等取消；未知 ID 返回 `404`，旧 ID 不影响新任务。进入 `cancelling` 后停止新分段与重试，收尾完成后才释放复盘租约并恢复翻译。 |
| `POST /api/daily-review/catch-up` | 423 门控。解锁状态下手动触发当期缺失/跳过每日复盘的补做（服务端以 `ManualGui` 来源执行，拒绝客户端伪造 `execution_source` 返回 `400`）。 |
| `POST /api/compilations/edit` | `{"id":1,"edited_markdown":"..."}` 或 `{"id":1,"edited_markdown":null}` 恢复原稿。请求体上限 512 KiB。 |
| `GET /api/recall` | 支持 `q`、`peer`、`app`、`limit`（默认 20）；传入 `paginated=1` 与 `offset` 时返回分页对象 `{"items":[...],"total":usize,"offset":usize,"limit":usize}`。 |
| `POST /api/import-ndjson` | `{"path":"D:\\TyperiaryData\\capture.ndjson"}`。返回 `parsed`、`inserted`、`duplicates`、`superseded`、`active_commits`。 |

## 诊断、词表与记忆治理

以下接口使用与其他 `/api/*` 相同的会话鉴权，其中记忆域与词表接口在隐私锁锁定时返回 **423**（`GET /api/doctor` 不受隐私锁限制）：

| 接口 | 用途 |
| --- | --- |
| `GET /api/doctor` | 读取环境、硬件、内置/外部模型后端、数据目录和密钥状态诊断（不受隐私锁限制）。 |
| `GET /api/vault` | 读取本机假名映射列表。 |
| `POST /api/vault/register` | 登记人员或项目的规范名、别名（递增 `vault_meta.privacy_revision` 并使受影响队列任务失效）。 |
| `POST /api/vault/forget` | 遗忘指定实体映射（递增 `vault_meta.privacy_revision` 并使受影响队列任务失效）。 |
| `POST /api/commits/delete` | 删除指定 ID 的提交（递增 `store_revisions` 并使受影响队列任务失效）。 |
| `POST /api/commits/purge` | 按保留时间清理过期提交并联动清理/失效 `queue-v2.sqlite3`。 |

## 软件更新（GitHub Release，不受隐私锁限制）

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/update` | 返回当前版本、更新源（`github_release` / `hohohin/typeriary`）、`phase`、`has_update`、`ready_to_install`、`latest_version`、`release_notes`、`expected_sha256`、`bytes_done`、`bytes_total`、`last_checked_at_ms`、`error` 及 `auto_check` / `auto_download`。 |
| `POST /api/update/check` | 可选 `{"auto_download":bool}`。异步触发 GitHub Release 检测（`ETag` `304` + 限流 `302` 回退）；若发现新版且启用 `auto_download` 则自动流式下载并校验 `SHA256SUMS.txt`。 |
| `POST /api/update/download` | 手动启动已发现新版本的后台下载与 `SHA256SUMS.txt` 校验。 |
| `POST /api/update/cancel` | 取消当前下载并清理 `.part` 临时文件（对 `ready_to_install` 为安全空操作）。 |
| `POST /api/update/install` | 可选 `{"force":bool}`。存在活跃复盘/模型/输入法/语音任务且 `force != true` 时返回 **409** 及 `busy_tasks`；否则重新核验磁盘安装包 SHA-256，分离启动静默安装器（`/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /AUTORELAUNCH=1`）并触发应用干净退出重启。 |
| `POST /api/update/open-release` | 仅允许打开 `https://github.com/hohohin/typeriary/releases` 前缀的发布页 URL（系统默认浏览器）。 |
| `GET /api/compilations` | 读取已保存的编译报告列表（含 §8.4 溯源与覆盖字段）。 |

协议依据为 [请求分派与响应](../../mvp/src/gui_server.rs)、[配置类型](../../mvp/src/config.rs) 和 [存储结构](storage-schema.md)。
