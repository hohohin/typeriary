# 桌面回环 HTTP API

控制面运行期间，`tiny_http` 监听 `127.0.0.1:0`，由操作系统选择端口。桌面窗口打开 `GET /?token=<会话令牌>`；服务端校验查询参数并把本次启动随机生成的 token 注入内嵌 HTML。所有 `/api/*` 请求都必须携带 `X-Typeriary-Token` 请求头，传查询参数不能替代此头。令牌和完整入口 URL 都应按凭据处理。长期 Agent 接入可使用 stdio MCP。

页面使用 `Cache-Control: no-store`、`Referrer-Policy: no-referrer` 和 `X-Content-Type-Options: nosniff`。页面的 CSP 如下，`<nonce>` 对应当前会话值。

```text
default-src 'none'; script-src 'nonce-<nonce>'; style-src 'nonce-<nonce>'; img-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'
```

`GET /favicon.ico` 无需令牌，返回静态应用图标（`image/x-icon`），允许缓存一天（`Cache-Control: public, max-age=86400`）。

JSON/流响应使用 `no-store` 和 `nosniff`。配置返回 `PublicConfig`，仅提供分析/翻译 API Key 的存在标记和掩码提示。普通 JSON 响应过滤已保存凭据，翻译测试也过滤本次覆盖的凭据；流式预览保留可能是密钥前缀的末尾片段。检索结果、报告和本机实体数据仍可能含个人原文。解析 JSON 请求体的上限为 64 KiB。常规成功状态为 200，错误对象含 `error`；常见错误为 400 参数错误、401 令牌错误、404 未匹配方法/路径、413 请求体超限、503 并发请求已满。

## 状态与模型

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/state` | 无请求体。返回 `data_dir`、后台状态、`translate_pause`、公开 `config`、`stats`、`ollama`、`setup_job`、`compile_job`、`default_prompts` 与 `latest_compilation`；Windows 还提供 `rime`、`rime_setup_job`。C2 移除内部 `dogfood_files`。 |
| `POST /api/config` | JSON 为部分 `ConfigUpdate`，成功保存后返回当前公开配置。例如 `{"translate":{"enabled":false}}` 永久停用实时翻译。显式保存 `{"translate":{"enabled":true}}` 同时清除本次运行的全部翻译暂停状态。`mode` 可选 `local_ollama` / `custom_api`；`api_key` 与 `translate.api_key` 为写入字段，同级的 `clear_api_key: true` 显式清除。读取配置使用 `GET /api/state` 的 `config`。 |
| `POST /api/daemon` | `{"action":"start"}` 或 `{"action":"stop"}`，返回 `daemon_running`、`daemon_error`。 |
| `POST /api/wechat-hud` | `{"enabled":true}` 切换微信 OCR HUD；可选 `start_daemon_if_stopped:false` 抑制启用时自动启动后台。返回 `wechat_hud`、`daemon_running`。 |
| `POST /api/test-connection` | JSON 为临时模型配置覆盖，省略 `mode` 时测试 `custom_api`。返回 `ok`、`latency_ms`、`message`；连接失败也可为 HTTP 200，检查 `ok`。 |
| `POST /api/translate/resume` | 可发送空请求体或 `{}`。清除本次运行的全局暂停和所有已静音对话框，返回 `{"translate_pause":{"session_paused":false,"muted_dialog_count":0}}`。磁盘上的实时翻译开关由 `/api/config` 管理。 |
| `POST /api/translate/test` | `{"text":"示例","translate":{}}`，两项均可省略，`{}` 使用默认样句与已保存的设置。`translate` 为临时翻译配置覆盖。返回 `ok`、`translated`、`ttft_ms`、`latency_ms`、`message`。测试会将待译文本交给所选后端。 |
| `POST /api/translate/test/stream` | 同上。返回 `application/x-ndjson`。`event:"delta"` 携带累计 `translated` 预览及两个计时字段；`event:"done"` 携带最终结果。每行解析一次，用最新预览替换已有显示。 |
| `GET /api/ollama/setup` | 读取安装/拉取任务状态。 |
| `POST /api/ollama/setup` | `{}` 使用已保存设置，或传 `model`、`base_url`。启动本机准备任务，返回任务状态；轮询同一路径的 GET 查看进度。 |

`POST /api/config` 接受 `translate.think_delay_ms`，默认 `600` 毫秒，范围 `200..=5000`。启用 `translate.think` 并使用本地 Ollama 时，实时翻译先给出快翻结果。精翻从最后一次编辑起计时，快翻完成且停顿达到设定时长后自动开始。精翻完成前仍可发送完整的快翻译文。

状态中的 `translate_pause.session_paused` 表示是否已暂停至下次重开，`translate_pause.muted_dialog_count` 是单独静音的对话框数。两者均只保存在内存中。翻译条的「永久停用实时翻译」会将 `config.translate.enabled` 保存为 `false`，可在 GUI 中重新勾选并保存。

## 输入法部署（Windows）

| 方法和路径 | 请求与返回 |
| --- | --- |
| `GET /api/rime/setup` | 返回部署任务状态和 `rime` 检测结果。 |
| `POST /api/rime/install` | 启动 Weasel 安装流程。 |
| `POST /api/rime/install-ice` | 安装/更新雾凇拼音；B 集成版支持 ZIP 与离线源。 |
| `POST /api/rime/deploy` | 部署 Typeriary 插件。允许空请求体、`{}` 或 `{"extra_schemas":["rime_ice"]}`。 |
| `POST /api/rime/uninstall` | 从 Rime 用户配置中移除 Typeriary 插件及其补丁。 |

Rime 的四个 POST 均返回安装管理器的任务状态。安装、更新、卸载路由无需指定本地文件字段，轮询 `GET /api/rime/setup` 获取结果。

## 编译、检索与导入

| 方法和路径 | 请求与返回 |
| --- | --- |
| `POST /api/compile` | `{"perspective":"daily"}` 启动异步任务，亦可选 `weekly`、`handoff`；`{}` 取默认视角。返回任务快照。 |
| `GET /api/compile` | 查询 `running`、`phase`、`perspective`、`error`、`report`、`audit`。本地审计中凭据命中原文显示为 `[credential hidden]`。 |
| `GET /api/recall` | 可选查询参数 `q`、`peer`、`app`、正整数 `limit`（默认 20）。缺少搜索条件时返回最近的有效记录。返回提交对象数组，含 `id`、`timestamp_ms`、`app`、`window_title`、`peer_name`、`text` 等。 |
| `POST /api/import-ndjson` | `{"path":"D:\\TyperiaryData\\capture.ndjson"}` 指向服务进程可读的本地文件。返回 `parsed`、`inserted`、`duplicates`、`superseded`、`active_commits`。 |

## v0.9 C2 治理扩展

下列为集成版控制面接口。在仅含 Track A 的构建上，请求尚未实现的路径会得到 404。治理操作使用与其他 `/api/*` 相同的会话鉴权。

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
