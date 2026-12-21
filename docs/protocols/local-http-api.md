# 桌面回环 HTTP API

控制面运行期间，`tiny_http` 监听 `127.0.0.1:0`，由操作系统选择端口。桌面窗口打开 `GET /?token=<会话令牌>`；服务端校验查询参数后，在返回内嵌 HTML 时注入本次启动随机生成的 token、每请求独立的 CSP `nonce`，以及当前生效的 `data-ui-theme`、`data-theme`（`system`/`light`/`dark`）、`data-initial-tab`（`memory`/`model`）与全量主题 CSS（`ThemeRegistry::render_all_themes_css()`），实现首屏零闪烁且不受 WebView2 临时端口 `localStorage` 隔离影响。除 `(GET, "/")`（校验 `?token=`）与 `(GET, "/favicon.ico")` 外，所有请求（包括全部 `/api/*` 及其他路径）都必须携带 `X-Typeriary-Token` 请求头，传查询参数不能替代此头。令牌和完整入口 URL 都应按凭据处理。长期 Agent 接入可使用 stdio MCP。

页面使用 `Cache-Control: no-store`、`Referrer-Policy: no-referrer` 和 `X-Content-Type-Options: nosniff`。页面的 CSP 如下，`<nonce>` 为每次 `GET /` 请求独立生成的 16 字节随机十六进制值（与会话 `token` 分离）。

```text
default-src 'none'; script-src 'nonce-<nonce>'; style-src 'nonce-<nonce>'; img-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'
```

`GET /favicon.ico` 无需令牌，返回应用图标（`image/x-icon`）。无参数时返回默认编译时图标（`Cache-Control: public, max-age=86400`）；带 `?theme=<id>` 时按对应主题图标色板实时渲染（`Cache-Control: no-store`）。

所有请求在令牌校验前先校验 `Host` 与 `Origin` 请求头：必须携带恰好一个合法 `Host`（`127.0.0.1:<port>` 或 `localhost:<port>`，`localhost` 不区分 ASCII 大小写），以及可选的单个合法 `Origin`（`http://127.0.0.1:<port>` 或 `http://localhost:<port>`）；缺失 `Host`、值非法或出现重复头时直接返回 **403**。`GET /?token=` 与请求头 `X-Typeriary-Token` 均采用恒定时间字节比较，校验失败返回 **401**。

JSON/流响应使用 `no-store` 和 `nosniff`。配置返回 `PublicConfig`，仅提供分析/翻译 API Key 的存在标记和掩码提示。普通 JSON 响应过滤已保存凭据，翻译测试也过滤本次覆盖的凭据；流式预览保留可能是密钥前缀的末尾片段。检索结果、报告和本机实体数据仍可能含个人原文。常规 JSON 请求体上限为 64 KiB（`POST /api/compilations/edit` 上限为 512 KiB）。服务将耗时测试/流式接口（`POST /api/translate/test`、`/api/translate/test/stream`、`/api/test-connection`，并发上限 8）与常规控制面接口（并发上限 32）隔离计数，避免慢请求饿死解锁/配置/状态接口；`GET /api/state` 中的 Ollama 探测结果带 3 秒 TTL 缓存（配置更改 `ollama_base_url` 或安装完成时立即失效）。常规成功状态为 200，错误对象含 `error`；常见错误为 400 参数错误、401 令牌错误、403 来源/Host 非法或口令错误、404 未匹配方法/路径或记录不存在、413 请求体超限、423 记忆库已锁定、429 错密冷却中、503 并发请求已满。

## 状态与模型

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/state` | 无请求体。返回 `data_dir`、`daemon_running`、`daemon_error`、`translate_pause`、公开 `config`、`privacy_lock`、`default_prompts`、`stats`、`ollama`、`setup_job`、`compile_job` 与 `latest_compilation`；Windows 还提供 `rime`、`rime_setup_job`、`voice`、`voice_setup_job`。 |
| `GET /api/themes` | 返回 `active_theme`、`color_mode`、`themes_dir`、`themes`（内置 3 套 + `themes/*.json` 合规扩展主题）与 `custom_css_rules`。 |
| `POST /api/themes/reload` | 重新扫描 `<data_dir>/themes/*.json`，通过安全 CSS 颜色校验后刷新服务端注册表与原生窗口/浮窗，返回最新主题列表与 `custom_css_rules`。 |
| `POST /api/config` | JSON 为部分 `ConfigUpdate`，成功保存后返回当前公开配置。支持 `ui_theme`、`ui_color_mode`、`window_bounds` 与 `onboarding_dismissed`（隐私锁锁定时仅允许这 4 个字段，其余字段返回 423）；主题变更即时热更新桌面窗口、托盘、图标与双浮窗且不重启采集后台。例如 `{"translate":{"enabled":false}}` 永久停用实时翻译。显式保存 `{"translate":{"enabled":true}}` 同时清除本次运行的全部翻译暂停状态。`mode` 可选 `local_ollama` / `custom_api`；`api_key` 与 `translate.api_key` 为写入字段，同级的 `clear_api_key: true` 显式清除。读取配置使用 `GET /api/state` 的 `config` 或 `GET /api/config`。 |
| `POST /api/daemon` | `{"action":"start"}` 或 `{"action":"stop"}`，返回 `daemon_running`、`daemon_error`。 |
| `POST /api/test-connection` | JSON 为临时模型配置覆盖，省略 `mode` 时测试 `custom_api`。返回 `ok`、`latency_ms`、`message`；连接失败也可为 HTTP 200，检查 `ok`。 |
| `POST /api/translate/resume` | 可发送空请求体或 `{}`。清除本次运行的全局暂停和所有已静音对话框，返回 `{"translate_pause":{"session_paused":false,"muted_dialog_count":0}}`。磁盘上的实时翻译开关由 `/api/config` 管理。 |
| `POST /api/translate/test` | `{"text":"示例","translate":{}}`，两项均可省略，`{}` 使用默认样句与已保存的设置。`translate` 为临时翻译配置覆盖。返回 `ok`、`translated`、`ttft_ms`、`latency_ms`、`message`。测试会将待译文本交给所选后端。 |
| `POST /api/translate/test/stream` | 同上。返回 `application/x-ndjson`。`event:"delta"` 携带累计 `translated` 预览及两个计时字段；`event:"done"` 携带最终结果。每行解析一次，用最新预览替换已有显示。 |
| `GET /api/ollama/setup` | 读取安装/拉取任务状态。 |
| `POST /api/ollama/setup` | `{}` 使用已保存设置，或传 `model`、`base_url`。启动本机准备任务，返回任务状态；轮询同一路径的 GET 查看进度。 |

`POST /api/config` 接受 `translate.think_delay_ms`，默认 `600` 毫秒，范围 `200..=5000`。启用 `translate.think` 并使用本地 Ollama 时，实时翻译先给出快翻结果。精翻从最后一次编辑起计时，快翻完成且停顿达到设定时长后自动开始。精翻完成前仍可发送完整的快翻译文。

状态中的 `translate_pause.session_paused` 表示是否已暂停至下次重开，`translate_pause.muted_dialog_count` 是单独静音的对话框数。两者均只保存在内存中。翻译条的「永久停用实时翻译」会将 `config.translate.enabled` 保存为 `false`，可在 GUI 中重新勾选并保存。

## 记忆库隐私锁

隐私锁默认关闭。开启后，桌面控制台启动或隐藏到托盘都会上锁。记忆检索、复盘和隐私词表共用当前服务会话的解锁状态。锁定期间，桌面检索浮窗暂停，采集继续运行。

以下接口都要求会话令牌，成功时返回 `{"enabled":bool,"unlocked":bool,"locked":bool}`。其中 `unlocked` 表示已通过口令校验，`locked` 等于 `enabled && !unlocked`。关闭隐私锁时三个字段均为 `false`。公开配置中的 `config.privacy_lock_enabled` 仅表示开关是否开启。

| 方法和路径 | 请求与效果 |
| --- | --- |
| `GET /api/privacy-lock` | 查询当前会话状态。 |
| `POST /api/privacy-lock/enable` | 传入字符串字段 `password`，长度为 4 至 128 个 Unicode 字符，至少含一个非控制字符。保存后立即解锁，重复开启返回 400。 |
| `POST /api/privacy-lock/unlock` | 传入 `password`。校验成功后解锁并清除失败计数。隐私锁关闭时返回当前状态。 |
| `POST /api/privacy-lock/lock` | 发送空请求体或 `{}`，立即锁定已开启的隐私锁。 |
| `POST /api/privacy-lock/change` | 传入 `current_password` 和 `new_password`。验证当前密码后，用新盐保存新密码的哈希并解锁。隐私锁关闭时返回 400。 |
| `POST /api/privacy-lock/disable` | 传入 `password`。验证通过后持久化关闭，清除已保存的口令校验材料。隐私锁关闭时返回 400。 |

密码错误返回 **403**。解锁、改密和关闭共用失败计数。第 5 次连续失败后冷却 5 秒，冷却期间的校验请求返回 **429**。冷却结束后继续输错，等待时间依次为 10、20、30 秒，此后上限为 30 秒。连续失败次数与冷却截止时间（`locked_until_unix_ms`，重启加载时剩余时长上限为 30 秒）原子持久化至数据目录的 `privacy-lock-state.json`，跨重启保留冷却状态；成功校验或以关闭隐私锁启动时会清理该状态文件。

锁定期间，`GET /api/recall`、`GET /api/compilations`、`GET /api/vault`、`GET|POST /api/compile`，以及对 `/api/commits/delete`、`/api/commits/purge`、`/api/import-ndjson`、`/api/compilations/edit`、`/api/vault/register`、`/api/vault/forget`、`/api/daemon`、`/api/test-connection`、`/api/translate/test`、`/api/translate/test/stream`、`/api/translate/resume`、`/api/ollama/setup` 与全部 `/api/rime/*` 的 POST 请求，均返回 **423** 和 `{"error":"记忆库已锁定，请先输入密码解锁","locked":true}`；此外 `/api/ollama/setup` 后台完成回调写回配置前也会再次核验未处于锁定态。向 `POST /api/config` 提交更新时采用**严格白名单**：仅允许 `ui_theme`、`ui_color_mode`、`window_bounds`、`onboarding_dismissed` 四个外观/窗口字段，包含任一其他键（含值为 `null`）均整笔返回 **423**。隐私锁口令变更（enable/disable/change）落盘前会合并翻译悬浮条内存态字段，防止覆盖未刷盘的 HUD 状态。

`GET /api/state` 始终提供 `privacy_lock` 状态。锁定时，`stats` 与 `latest_compilation` 为 `null`，`compile_job` 仅保留真实的 `running` 以及对应的 `running` 或 `idle` 阶段。其 `perspective`、`error`、`report` 均为 `null`，`audit` 为空数组。公开配置同时隐藏自定义 Prompt。口令只通过专用路由的 JSON 请求体提交，校验材料保存在本机配置中。

## 输入法部署（Windows）

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/rime/setup` | 返回部署任务状态和 `rime` 检测结果（含 `grammar_installed`、`grammar_size_bytes`）。 |
| `POST /api/rime/install` | 启动 Weasel 安装流程。 |
| `POST /api/rime/install-ice` | 安装/更新雾凇拼音；支持 Git 失败回退 ZIP 与 `TYPERIARY_RIME_ICE_URL` 离线源。 |
| `POST /api/rime/install-grammar` | 下载并挂载万象中文语法模型（`wanxiang-lts-zh-hans.gram`）后重新部署；支持 `TYPERIARY_RIME_GRAMMAR_URL` 指向本地或自定义 HTTP(S) 文件。 |
| `POST /api/rime/deploy` | 部署 Typeriary 插件、横排样式、`default.custom.yaml` 切英文原码上屏补丁、`typeriary_context` 前文语境重排滤镜、粤语混输词表及条件语法补丁。允许空请求体（含 `Transfer-Encoding: chunked` 空体）、`{}` 或 `{"extra_schemas":["rime_ice"]}`。 |
| `POST /api/rime/uninstall` | 从 Rime 用户配置中移除 Typeriary 插件、`default.custom.yaml` 切英文补丁、`typeriary_context` 滤镜、托管粤语词表及其余补丁（保留用户自有词库与下载的 `.gram` 文件）。 |
| `GET /api/voice/setup` | 返回离线语音安装任务状态和 `voice` 检测结果（`ready`、`runtime_installed`、`model_installed`、`runtime_size_bytes`、`model_size_bytes`、`voice_dir`、`engine_name`）。 |
| `POST /api/voice/install` | 受隐私锁 `423` 门控。下载并校验安装 `sherpa-onnx` v2.0.4 运行时与 SenseVoiceSmall int8 模型到 `<data_dir>/voice/`；支持 `TYPERIARY_VOICE_RUNTIME_URL` 与 `TYPERIARY_VOICE_MODEL_URL` 指向本地目录、`.tar.bz2`/`.tar` 或自定义 HTTPS 源。 |

Rime 的 POST 路由均返回安装管理器的任务状态。安装、更新、卸载路由无需指定本地文件字段，轮询 `GET /api/rime/setup` 获取结果。

## 编译、检索与导入

| 方法和路径 | 请求与返回 |
| --- | --- |
| `POST /api/compile` | `{"perspective":"daily"}` 启动异步任务，亦可选 `weekly`、`handoff`；`{}` 取默认视角。返回任务快照。 |
| `GET /api/compile` | 查询 `running`、`phase`、`perspective`、`error`、`report`、`audit`。本地审计中凭据命中原文显示为 `[credential hidden]`。 |
| `POST /api/compilations/edit` | 持久化修改已保存报告的 Markdown：`{"id":1,"edited_markdown":"..."}` 保存用户修订版，`{"id":1,"edited_markdown":null}` 清除修订恢复原稿。返回更新后的 `StoredCompilation` 对象并同步刷新内存中的 `compile_job.report`；`id <= 0` 返回 400，未找到返回 404，请求体上限 512 KiB。 |
| `GET /api/recall` | 可选查询参数 `q`、`peer`、`app`、正整数 `limit`（默认 20）。未传 `paginated` 时保持向后兼容，直接返回提交对象数组；传入 `paginated=1`（或 `true`）及可选非负整数 `offset`（默认 0）时，返回 `{"items":[...],"total":usize,"offset":usize,"limit":usize}`（无筛选走 `active_commits_page`，有筛选走 `recall_page`）。缺少搜索条件时按时间倒序返回最近的有效记录。 |
| `POST /api/import-ndjson` | `{"path":"D:\\TyperiaryData\\capture.ndjson"}` 指向服务进程可读的本地文件。返回 `parsed`、`inserted`、`duplicates`、`superseded`、`active_commits`。 |

## 诊断、词表与记忆治理

下列为本机诊断、假名词表与记忆治理控制面接口，使用与其他 `/api/*` 相同的会话鉴权与锁定态 423 门控（`GET /api/doctor` 除外）。

| 接口 | 用途 |
| --- | --- |
| `GET /api/doctor` | 读取环境、后端、数据目录和密钥状态诊断。 |
| `GET /api/vault` | 读取本机假名映射列表。 |
| `POST /api/vault/register` | 登记人员或项目的规范名、别名。 |
| `POST /api/vault/forget` | 通过选择值遗忘指定实体映射。 |
| `POST /api/commits/delete` | 删除指定 ID 的提交。 |
| `POST /api/commits/purge` | 按保留时间清理过期提交。 |
| `GET /api/compilations` | 读取已保存的编译报告列表。 |

协议依据为 [请求分派与响应](../../mvp/src/gui_server.rs)、[配置类型](../../mvp/src/config.rs) 和 [存储结构](storage-schema.md)。
