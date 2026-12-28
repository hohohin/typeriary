# 公共复用入口速查

> 新增跨模块公共能力或 UI 前先查本表，再核对目标源码、导出与调用方。
> **依赖边界**：`mvp` 可复用各 `poc/*` crate 的公开 API；各 `poc/*` crate 之间及对 `mvp` 不应形成反向或横向内部耦合，严禁直接引用内部私有实现。

## poc/capture-win（Windows UIA 采集、适配器与隐私门控）

| 模块 | 公开复用入口 | 用途 |
| --- | --- | --- |
| [adapter.rs](../poc/capture-win/src/adapter.rs) | `Adapters::built_in`, `Adapters::from_json`, `CONTEXT_QUERY_BUDGET` | 加载内置或自定义应用语境适配规则，约束 50 ms UIA 查询预算 |
| [privacy.rs](../poc/capture-win/src/privacy.rs) | `LocalPrivacyGuard::new`, `window_access` | 检查敏感进程、`blocked_processes` 与窗口完整性隔离等级 |
| [core.rs](../poc/capture-win/src/core.rs) | `InputSensor`, `PrivacyGuard`, `Access`, `ContextSnapshot`, `CapturedCommit`, `Sessionizer` | 采集核心抽象、受限上下文占位与会话边界切分 |
| [diff.rs](../poc/capture-win/src/diff.rs) | `CommitEngine` | 基于输入差分与超时生成已提交文本 |
| [win_sensor.rs](../poc/capture-win/src/win_sensor.rs) | `SensorMode`, `WindowsSensor::start`, `Apartment`, `UiaInitError`, `create_automation`, `is_retryable_uia_init_error`, `integrity_level`, `process_identity` | 启动 Windows UIA 前台焦点与输入采样器（含钉钉隔离 UIA 标题查询），以及串行重试的 UIA 初始化、错误分类、COM 公寓与进程完整性/身份查询 |

## poc/privacy-gateway（脱敏、假名库、口令校验、队列与推理后端）

| 模块 | 公开复用入口 | 用途 |
| --- | --- | --- |
| [scrubber.rs](../poc/privacy-gateway/src/scrubber.rs) | `SECRET`, `RuleSource`, `PrivacyDiff`, `Scrubbed`, `scrub` | 正则与高熵凭据扫描，生成 `[SECRET]` 掩码与审计 Diff |
| [vault.rs](../poc/privacy-gateway/src/vault.rs) | `EntityKind`, `VaultEntity`, `Vault`（`generate_key` / `open` / `in_memory` / `verify_key` / `register` / `privacy_revision` / `list_entities` / `forget` / `protect` / `rehydrate`） | AES-256-GCM 实体假名库管理、单调 `privacy_revision` 修订号、编译前脱敏与本机还原 |
| [password.rs](../poc/privacy-gateway/src/password.rs) | `DEFAULT_PBKDF2_ITERATIONS`, `hash_password`, `verify_password` | PBKDF2-SHA256 口令哈希生成与恒定时间校验 |
| [queue.rs](../poc/privacy-gateway/src/queue.rs) | `JobStateV2`, `JobTarget`, `NewJobV2`, `JobV2`, `ClaimedJobV2`, `TargetHealth`, `ScheduledRun`, `LegacyQuarantineReport`, `quarantine_legacy_queue`, `QueueV2`（`open` / `in_memory` / `enqueue` / `get` / `claim` / `renew_lease` / `save_intermediate` / `complete` / `mark_retry_wait` / `mark_failed` / `request_cancel` / `mark_cancelled` / `invalidate_by_revision` / `purge_older_than`）；兼容旧 `Queue` | 目标隔离任务队列 `queue-v2.sqlite3`、取消围栏、修订号失效传播、每日计划去重表 `scheduled_runs` 与旧队列隔离清空 |
| [compiler.rs](../poc/privacy-gateway/src/compiler.rs) | `Perspective`, `PreparedCompilation`, `SessionDiff`, `Compilation` | 按视角准备脱敏编译载荷并封装结构化报告 |
| [gateway.rs](../poc/privacy-gateway/src/gateway.rs) | `InferenceBackend`, `PromptOverrides`, `StructuredOutputMode`, `ApiParamMode`, `BackendCapabilities`, `TokenBudget`, `PinnedIpResolver`, `AgentTraceEvent`, `TraceObserver`, `OpenAiCompatBackend`（`new` / `new_with_resolver` / `with_param_mode` / `with_enable_thinking` / `with_token_budget` / `with_capabilities_handle` / `with_cancel_flag` / `with_deadline` / `with_stream` / `with_trace_observer`）, `MockBackend`（含 `with_trace_observer`）, `parse_http_url`, `scrub_error_message`, `default_prompt_instructions`, `BackendError` | 统一 `/v1` 推理客户端、SSE 流式推理与智能体轨迹观测、DNS IP 固定解析、能力协商降级、取消/截止时间、错误分类与凭据脱敏 |
| [ingest.rs](../poc/privacy-gateway/src/ingest.rs) | `CapturedCommit`, `read_ndjson_file`, `read_ndjson`, `should_coalesce_draft`, `is_noise_commit`, `format_dwell_duration`, `mask_unregistered_peers`, `format_sessions`, `render_compilation_markdown` | NDJSON 读取、草稿归并与噪声过滤、停留时长格式化、未登记联系人掩码与 Markdown 渲染 |

## poc/hud-win（Win32 检索浮窗、锚点定位与剪贴板回填）

| 模块 | 公开复用入口 | 用途 |
| --- | --- | --- |
| [win_hud.rs](../poc/hud-win/src/win_hud.rs) | `HudTheme`, `HudWakeHandle`, `run_daemon_with_store`, `run_daemon_with_provider`, `run_daemon_with_provider_and_theme` | 全局热键监听、SQLite FTS5 实时检索、锁定态横幅、主题热切换与 Recall HUD 循环 |
| [win_clipboard.rs](../poc/hud-win/src/win_clipboard.rs) | `ClipboardSwap`, `OpenClipboardGuard`, `copy_unicode_text`, `flush_pending_restore`, `DEFAULT_RESTORE_DELAY` | 跨浮窗共享的剪贴板快照/3 项隐私标记暂存与 500 ms 所有者校验异步还原 |
| [recall_store.rs](../poc/hud-win/src/recall_store.rs) | `Memory`, `Status`, `RecallStore`（`from_memories` / `search` / `for_peer`） | 浮窗侧轻量记忆检索与联系人过滤 |
| [inject.rs](../poc/hud-win/src/inject.rs) | `TextInjector`, `ClipboardBackend`, `ClipboardInjector` | 暂存剪贴板、恢复原焦点粘贴并还原剪贴板 |
| [layout.rs](../poc/hud-win/src/layout.rs) | `Rect`, `AnchorSource`, `Anchors`, `WorkArea`, `RECALL_SIZE_DIP`, `Placement`, `scale`, `place_recall` | Per-Monitor DPI 缩放与工作区边界避让定位 |

## poc/wechat-header-ocr（微信窗口、区域裁剪与 Windows OCR）

| 模块 | 公开复用入口 | 用途 |
| --- | --- | --- |
| [lib.rs](../poc/wechat-header-ocr/src/lib.rs) | `WeChatWatchConfig`, `WeChatContext`, `WeChatWatchEvent`, `WeChatWatchRecord`, `run_watch_loop` | 微信窗口会话标题监听循环 |
| [window.rs](../poc/wechat-header-ocr/src/window.rs) | `DEFAULT_PROCESS`, `PerMonitorDpi`, `Window`, `foreground_wechat`, `eligible`, `is_main_wechat_title` | 微信主窗口探测、完整性检查与 Per-Monitor DPI 上下文管理 |
| [crop.rs](../poc/wechat-header-ocr/src/crop.rs) | `MAX_HEADER_DIP`, `Rect`, `WindowRect`, `HeaderCropConfig`, `LeftAnchor`, `dip_to_px_i32`, `px_to_dip_rounded`, `compute_header_rect`, `crop_bgra_rect`, `hash_bgra` | 标题栏矩形计算、分割线定位与 BGRA 图像裁剪 |
| [ocr.rs](../poc/wechat-header-ocr/src/ocr.rs) | `Ocr`, `Band`, `normalize_peer_name` | 调用 Windows OCR 识别会话联系人并规范化名称 |

## mvp（集成应用层可复用模块）

> 注：原 `mvp/src/compile.rs` 已拆分为模块化 `compile/`，统一 `/v1` 与本机模型能力见 `net_util.rs`、`local_llm/` 与 `inference/`。

| 模块 | 公开复用入口 | 用途 |
| --- | --- | --- |
| [net_util.rs](../mvp/src/net_util.rs) | `is_loopback_host`, `parse_base_url`, `normalize_origin`, `canonical_base_url`, `PinnedSocketResolver`, `VerifiedLocalSocket`, `VerifiedPublicEndpoint`, `verify_local_service_endpoint`, `verify_public_https_endpoint`, `classify_endpoint_offline`, `local_nic_ips`, `parse_windows_proxy_server`, `apply_windows_proxy`, `windows_proxy_server`, `quiet_command` | 本机网卡/监听 PID/代理进程核验、公网 HTTPS IP 固定解析、Windows 代理与无窗命令工具（兼顾语音/Rime 安装复用） |
| [config.rs](../mvp/src/config.rs) | `CONFIG_SCHEMA_VERSION`, `LOCKED_MEMORY_CONFIG_DENYLIST`, `REMOVED_TRANSLATE_API_FIELDS`, `is_locked_config_key_allowed`, `check_locked_update_allowed`, `reject_legacy_translate_api_fields`, `BackendMode`, `BuiltinPreset`, `BuiltinLlmConfig`, `ExternalLocalConfig`, `RemoteApiConfig`, `TranslateBackendMode`, `TranslateCloudProvider`, `TranslateCloudConfig`, `LastLocalTarget`, `DailyReviewTarget`, `DailyReviewConfig`, `ConfigSaveOutcome`, `GuiConfig`（`load` / `load_and_migrate` / `update_serialized`）, `PublicConfig`, `ConfigUpdate`, `WindowBounds`, `PrivacyLockConfig` | `config.json` v2 规范化加载、v1→v2 启动静默安全迁移、来源绑定 DPAPI 凭据、内置云端翻译分槽位配置、锁定态记忆域限制、串行合并/`409` 冲突检测与 `routing_revision` |
| [inference/](../mvp/src/inference/mod.rs) | `ExecutionSource`, `LogRetentionPolicy`, `VerifiedLocalTarget`（`from_builtin_lease` / `from_verified_external`）, `VerifiedCloudTranslateTarget`, `VerifiedTranslationTarget`, `LocalTargetSelection`, `CompilationTarget`, `resolve_active_local_selection`, `resolve_compilation_target`（[routing.rs](../mvp/src/inference/routing.rs)）；`CapabilityKey`, `StructuredOutputSupport`, `ModelCapabilities`, `CapabilityCache`（[capabilities.rs](../mvp/src/inference/capabilities.rs)）；`CompilePhase`, `TranslatePauseReason`, `CancelOutcome`, `CompileLease`, `CompileCoordinator`, `CompileLeaseGuard`（[coordination.rs](../mvp/src/inference/coordination.rs)） | 类型级本机与内置云端翻译目标封装、服务能力缓存、跨进程 `compile-lease.json` 互斥与取消围栏 |
| [local_llm/](../mvp/src/local_llm/mod.rs) | `LLAMA_CPP_BUILD_TAG`（`b13368`）, `BackendKind`, `RUNTIME_MANIFESTS`, `MODEL_MANIFESTS`（[manifests.rs](../mvp/src/local_llm/manifests.rs)）；`inspect_gguf_file`, `validate_qwen35_text_gguf`（[gguf.rs](../mvp/src/local_llm/gguf.rs)）；`HardwareReport`, `HardwareRecommendation`, `format_nvidia_gpu_label`, `recommend_for_hardware`（[hardware.rs](../mvp/src/local_llm/hardware.rs)）；`LlmPaths`, `CancelToken`, `check_disk_space`, `extract_zip_safe`, `install_runtime`, `install_preset_model`, `import_local_model`（[install.rs](../mvp/src/local_llm/install.rs)）；`RuntimeState`, `RuntimeLease`, `LaunchSpec`, `FallbackNotice`, `FallbackDownloadRequired`, `FallbackLaunchRequest`, `acquire_or_start`, `acquire_or_start_with_fallback`, `stop_verified_managed_instance`, `probe_health_no_wake`（[runtime.rs](../mvp/src/local_llm/runtime.rs)）；`RequestLogPolicy`, `LiveCapacity`, `DisplayStatusCache`, `discover_candidates`, `fetch_live_strata_status`, `unload_strata_model`（[external.rs](../mvp/src/local_llm/external.rs)） | 内置 `llama-server` 硬件检测/清单/校验安装/本地 GGUF 离线导入/Named Job Object 生命周期与有界兼容回退、外部本机服务发现与 Strata 监控/卸载控制 |
| [keystore.rs](../mvp/src/keystore.rs) | `load_or_create_vault_key`, `vault_key_storage_status`, `open_vault`, `atomic_write`（crate 内） | 主密钥环境/DPAPI 文件加载、原子写入与本地假名库开启 |
| [theme.rs](../mvp/src/theme.rs) | `DEFAULT_UI_THEME`, `UiColorMode`, `ThemeVisualSnapshot`, `ThemeRegistry` | 控制台、DWM 标题栏、品牌图标与双浮窗单一事实来源主题注册表与全量 CSS 生成 |
| [store.rs](../mvp/src/store.rs) | `MemoryStore`（`open` / `insert_commit` / `import_ndjson` / `active_commits_in_range` / `active_commits_page` / `insert_focus_dwell` / `focus_dwells_in_range` / `delete_commit` / `purge_older_than` / `purge_older_than_days` / `stats` / `recall` / `recall_page` / `search_hud_memories` / `to_hud_recall_store` / `save_compilation` / `update_compilation_edited_markdown` / `latest_compilation` / `list_compilations`）, `StoreRevisions`, `StaleDestructiveRevision`, `CompilationProvenance`, `StoredCompilation`, `MIN_FOCUS_DWELL_MS` | 记忆与停留 SQLite 存储、FTS5 trigram 检索分页、§8.4 溯源/覆盖列、`store_revisions` 与 `queue-v2.sqlite3` 联动清理 |
| [compile/](../mvp/src/compile/mod.rs) | `DAY_MS`, `CompileWindow`, `CompileRange`, `CompileSettings`, `CompileExecutionContext`, `custom_api_backend`, `compile_memories_in_range`, `compile_memories_in_range_with_budget`, `compile_memories_in_range_with_v2_budget`（[mod.rs](../mvp/src/compile/mod.rs)）；`TokenBudget`, `CompileBudgetExceeded`, `estimate_prepared_input_tokens`, `suggest_fitting_range`, `check_phase1_budget`, `PROMPT_VERSION_PHASE1`, `PROMPT_VERSION_PHASE2`（[budget.rs](../mvp/src/compile/budget.rs)）；`compile_layered_in_range`, `compile_layered_with_slices`, `can_reuse_summary`, `compute_uncovered_intervals`, `partition_commits_chronologically`, `LayeredSummaryOptions`, `SummaryProgress`, `CoverageReport`（[summary.rs](../mvp/src/compile/summary.rs)）；`DailyReviewScheduler`, `ScheduleTickOutcome`, `SkipReason`, `validate_target_policy`, `parse_local_time_hhmm`（[schedule.rs](../mvp/src/compile/schedule.rs)） | 按时间区间与预算聚合记忆与停留数据，驱动脱敏分层摘要、缺口补齐、证据回查与每日自动复盘 |
| [daemon.rs](../mvp/src/daemon.rs) | `DaemonOptions`（含 `on_open_console`）, `DaemonController`, `TranslatePauseSnapshot`, `run` | 采集后台启停控制、实时配置/主题热更新与停留/双浮窗协调 |
| [rime.rs](../mvp/src/rime.rs) · [rime_pipe.rs](../mvp/src/rime_pipe.rs) · [rime_setup.rs](../mvp/src/rime_setup.rs) | `RIME_PIPE_NAME`, `WANXIANG_GRAMMAR_FILE`, `RimeComposerEngine`, `RecentRimeDeduper`, `RimeTelemetry`, `RimeContextSources`, `patch_weasel_custom_yaml`, `patch_schema_grammar_yaml`, `detect_rime_status`, `deploy_plugin_with_fuzzy_to`, `uninstall_plugin_from`, `RimeInstallManager` | Rime 管道通信、草稿状态机与去重、Lua/横排/语法补丁部署与安装管理 |
| [translate.rs](../mvp/src/translate.rs) · [translate_hud/](../mvp/src/translate_hud/mod.rs) | `should_translate_draft`, `resolve_target_language`, `has_local_translation_target`, `translation_supports_think`, `resolve_local_target`, `resolve_translation_target`, `ensure_translation_target`, `ensure_verified_local_target_for_translation`, `clear_cached_builtin_lease`, `resolve_verified_local_target`, `warmup_translation_target`, `translate_text_stream_for_translation_target`, `translate_text_stream_with_target`, `translate_text_with_target`, `TranslationTargetResolution`, `CLOUD_SECRET_BLOCKED_MSG`, `contains_outbound_secret`, `global_capability_cache`, `credential_matches`, `without_key_prefix`, `TranslationCache`, `TranslatePauseScope`, `TranslatePauseState`, `TranslateCoordinator`, `OpenClipboardGuard`, `FadeAnim`, `DibSurface::commit_layered_alpha`, `SurfaceCache::current` | 本机/内置官方云端双通道流式翻译、云端出站秘密拦截、按需唤醒与内置租约缓存清理、能力降级缓存、凭据掩码过滤、共享 `UpdateLayeredWindow` 淡入淡出动画与 Win32 翻译悬浮条协调 |
| [voice_asr.rs](../mvp/src/voice_asr.rs) | `detect_voice_status`, `clean_sense_voice_text`, `audio_has_speech`, `validate_tar_entries`, `VoiceSetupManager`, `install_voice_assets`, `MicRecorder`, `LocalAsrEngine` | 离线 `sherpa-onnx` SenseVoiceSmall 运行时与模型检测/安装、去直流/RMS/调制抗底噪语音门控、WinMM 内存录音与常驻动态 FFI 解码 |
| [voice_input/](../mvp/src/voice_input/mod.rs) | `AltHoldMachine`, `WaveformHistory`, `VoiceHudPhase`, `VoiceWidthAnim`, `VoiceCoordinator`, `ASR_IDLE_UNLOAD`, `COUNTDOWN_WARNING_SECS` | 模块化（`state`/`hook`/`hud`/`worker`）小狼毫激活时长按右 Alt 触发纯本地离线语音输入、并发预热与空闲卸载、`KEYEVENTF_UNICODE` 上屏及 Firefly 真胶囊 Voice HUD |
| [doctor.rs](../mvp/src/doctor.rs) · [mcp.rs](../mvp/src/mcp.rs) | `CheckStatus`, `DoctorCheck`, `DoctorReport`, `run_doctor`, `run_stdio`, `handle_json_line` | 环境/硬件/模型/密钥状态诊断与 stdio MCP JSON-RPC 工具分发 |
| [gui_server.rs](../mvp/src/gui_server.rs) · [gui_window.rs](../mvp/src/gui_window.rs) | `GuiServer`, `TrayMenuState`, `gui_window::run`, `sync_autostart` | 回环 HTTP 服务、隐私锁 423 门控与白名单、SSR 首屏、WebView2 窗口几何持久化、深色托盘与自启同步 |
| [updater.rs](../mvp/src/updater.rs) | `CURRENT_VERSION`, `SemVer`, `UpdateSourceConfig`, `UpdatePhase`, `UpdateStatus`, `AppUpdateManager`, `parse_sha256_for_asset` | GitHub Release 自动更新检测（`ETag` `304` + `302` 回退）、HTTPS/域名白名单与重定向校验、流式下载双重 `SHA256SUMS.txt` 核验与静默重启安装 |
| [app_icon.rs](../mvp/src/app_icon.rs) · [app_icon_render.rs](../mvp/src/app_icon_render.rs) | `favicon_ico_bytes`, `favicon_ico_bytes_for`, `tao_icon`, `tao_icon_for`, `create_tray_icon`, `create_tray_icon_for`, `APP_ICON_SIZES`, `IconPalette`, `render_rgba`, `encode_ico` | 窗口、按任务栏实时 DPI 缩放的托盘图标、PE 资源与 `/favicon.ico` 共享的品牌图标渲染 |

## WebView2 控制台共享样式与交互基元（[gui.html](../mvp/src/gui.html)）

- **深浅色与动效 Token（由 `ThemeRegistry::render_all_themes_css()` 服务端统一注入）**：`--bg-app`、`--bg-sidebar`、`--bg-surface`、`--bg-elevated`、`--bg-field`、`--border-subtle`、`--border-strong`、`--text-primary`、`--text-secondary`、`--text-muted`、`--accent`、`--accent-soft`、`--accent-text`、`--mark-fg`、`--mark-bg`、`--mark-border`、`--success*`、`--warning*`、`--danger*`、`--shadow`、`--ease-out`、`--ease-spring`、`--dur-fast`、`--dur-mid`。
- **布局与容器原语**：`.panel`（圆角卡片面板）、`.stack`（纵向 14px 间距网格）、`.row` / `.spread`（自适应工具条）、`.controls` / `.filters`（表单行与双列筛选）、`.status-strip`（状态摘要条）、`.onboarding-banner` / `.step-chip`（开箱 3 步引导条）、`.nav-divider`（导航分组分隔线）、`.unsaved-banner`（显式表单未保存提示条）、`.local-target-card`（本机翻译目标卡）、`.job-meta-bar`（复盘任务状态栏）、`.budget-notice`（上下文预算超限提示卡）。
- **表单与状态控件**：`.segmented` / `.segmented.sliding`（带 `.seg-thumb` 滑块与方向感知面板切换的分段切换器）、`.toggle-switch`（`--dur-fast --ease-spring` 与高对比 `forced-colors` 适配开关）、`.lock-status` / `.entity-token` / `.check-status`（胶囊徽章）、`.message[.error]`（反馈文本）、`data-password-for`（密码显隐联动按钮）、`#privacy-lock-dialog`（隐私锁弹窗）、`#confirm-dialog`（统一主题化确认弹窗，替代 `window.confirm`）。
