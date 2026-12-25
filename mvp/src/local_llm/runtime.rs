//! On-demand builtin `llama-server` lifecycle manager (RFC-001 §4.1).
//!
//! - SID + normalized-dir named mutex arbitrates concurrent GUI/CLI/MCP startups.
//! - Cross-process Named Windows Job Object (`Local\TyperiaryLlmJob_<sid>_<hash>`,
//!   user-only DACL, `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) lets every active
//!   borrower hold a handle alongside its lease: GUI exit never kills an active
//!   CLI compilation, while total exit/crash lets the kernel reap `llama-server`
//!   immediately.
//! - CSPRNG 32-byte `LLAMA_API_KEY` passed only via child env, DPAPI-protected
//!   in `<data_dir>/llm/runtime-state.json`.
//! - Reuse verifies PID + creation time + exe path + TCP listener owner +
//!   authenticated `/v1/models` identity (never kills by PID alone).

use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use typeriary_poc_privacy_gateway::vault::Vault;
use ureq::Agent;
use zeroize::Zeroizing;

use crate::{
    keystore::atomic_write,
    local_llm::{
        external::find_listener_pid_for_port,
        install::{LlmPaths, check_not_reparse, unix_time_ms},
        manifests::{BackendKind, LLAMA_CPP_BUILD_TAG, fallback_chain_after, runtime_manifest},
    },
};

pub const VALID_IDLE_MINUTES: &[u32] = &[5, 10, 30, 60];
pub const DEFAULT_IDLE_MINUTES: Option<u32> = Some(10);
pub const DEFAULT_CTX_SIZE: u32 = 16_384;
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Converts `idle_minutes` (`None` = never sleep, `Some(5|10|30|60)`) into
/// `--sleep-idle-seconds` seconds.
pub fn validate_idle_minutes(idle_minutes: Option<u32>) -> Result<Option<u32>> {
    match idle_minutes {
        None => Ok(None),
        Some(m) if VALID_IDLE_MINUTES.contains(&m) => Ok(Some(m * 60)),
        Some(other) => bail!("无效的空闲释放时间：{other} 分钟（仅允许 5、10、30、60 或永不释放）"),
    }
}

/// Builds the exact command-line argument list for `llama-server` (RFC-001 §4.1).
/// Never includes `LLAMA_API_KEY` on the command line; pass it via child env!
pub fn build_llama_server_args(
    port: u16,
    model_path: &Path,
    model_alias: &str,
    ctx_size: u32,
    idle_minutes: Option<u32>,
) -> Result<Vec<String>> {
    ensure!(port > 0, "监听端口必须大于 0");
    ensure!(!model_alias.trim().is_empty(), "模型 alias 不能为空");
    ensure!(ctx_size >= 512, "上下文长度过小：{ctx_size}");
    let idle_seconds = validate_idle_minutes(idle_minutes)?;

    let mut args = vec![
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "-m".into(),
        model_path.display().to_string(),
        "--alias".into(),
        model_alias.trim().to_owned(),
        "--jinja".into(),
        "--no-webui".into(),
        "--parallel".into(),
        "1".into(),
        "--ctx-size".into(),
        ctx_size.to_string(),
    ];
    if let Some(secs) = idle_seconds {
        args.push("--sleep-idle-seconds".into());
        args.push(secs.to_string());
    }
    Ok(args)
}

/// Generates a CSPRNG 32-byte API key encoded as 64 lowercase hex characters.
pub fn generate_session_api_key() -> Zeroizing<String> {
    let raw = Vault::generate_key();
    Zeroizing::new(hex::encode(raw.as_ref()))
}

#[cfg(windows)]
pub fn protect_token_for_state(plain: &str) -> Result<String> {
    let encrypted = crate::keystore::protected_api_key::transform(plain.as_bytes(), true)
        .context("DPAPI 加密运行时令牌失败")?;
    Ok(format!("dpapi:{}", hex::encode(encrypted)))
}

#[cfg(not(windows))]
pub fn protect_token_for_state(plain: &str) -> Result<String> {
    Ok(plain.to_owned())
}

#[cfg(windows)]
pub fn unprotect_token_from_state(stored: &str) -> Result<Zeroizing<String>> {
    if let Some(hex_blob) = stored.strip_prefix("dpapi:") {
        let encrypted = hex::decode(hex_blob).context("运行时令牌密文格式无效")?;
        let plain = Zeroizing::new(
            crate::keystore::protected_api_key::transform(&encrypted, false)
                .context("DPAPI 解密运行时令牌失败")?,
        );
        let text = String::from_utf8(plain.to_vec()).context("运行时令牌不是有效 UTF-8")?;
        return Ok(Zeroizing::new(text));
    }
    bail!("拒绝加载未受 DPAPI 保护的运行时令牌")
}

#[cfg(not(windows))]
pub fn unprotect_token_from_state(stored: &str) -> Result<Zeroizing<String>> {
    Ok(Zeroizing::new(stored.to_owned()))
}

/// Notice persisted when the runtime runs on a fallback backend instead of
/// the preferred backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackNotice {
    pub from_backend: BackendKind,
    pub active_backend: BackendKind,
    pub reason: String,
}

/// Structured error returned when a backend fails due to driver/op
/// incompatibility and the next fallback backend is not yet installed.
/// Never silently downloads runtime archives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FallbackDownloadRequired {
    pub failed_backend: BackendKind,
    pub next_backend: BackendKind,
    pub download_bytes: u64,
    pub reason: String,
}

impl std::fmt::Display for FallbackDownloadRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "后端 {} 启动失败（{}），回退后端 {} 尚未安装（需下载 {:.1} MiB），请确认后安装",
            self.failed_backend.display_name(),
            self.reason,
            self.next_backend.display_name(),
            self.download_bytes as f64 / (1024.0 * 1024.0),
        )
    }
}

impl std::error::Error for FallbackDownloadRequired {}

/// Request for launching or reusing a builtin `llama-server` with bounded
/// compatibility fallback across candidate backends.
pub struct FallbackLaunchRequest {
    pub model_path: PathBuf,
    pub model_id: String,
    pub ctx_size: u32,
    pub idle_minutes: Option<u32>,
    pub startup_timeout: Duration,
    pub preferred_backend: BackendKind,
    pub fallback_backends: Vec<BackendKind>,
}

/// Persistent state stored in `<data_dir>/llm/runtime-state.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeState {
    pub generation: u64,
    pub instance_id: String,
    pub pid: u32,
    pub process_creation_time: u64,
    pub exe_path: String,
    pub host: String,
    pub port: u16,
    pub model_id: String,
    pub model_path: String,
    pub backend: BackendKind,
    pub runtime_build: String,
    pub ctx_size: u32,
    pub idle_seconds: Option<u32>,
    /// DPAPI-encrypted ephemeral bearer token. Never expose in public status APIs or logs.
    pub protected_api_key: String,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<FallbackNotice>,
}

impl RuntimeState {
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    pub fn public_status(&self, health: HealthStatus) -> PublicRuntimeStatus {
        PublicRuntimeStatus {
            running: !matches!(health, HealthStatus::Offline),
            health,
            generation: self.generation,
            instance_id: self.instance_id.clone(),
            pid: self.pid,
            base_url: self.base_url(),
            model_id: self.model_id.clone(),
            backend: self.backend,
            runtime_build: self.runtime_build.clone(),
            ctx_size: self.ctx_size,
            idle_seconds: self.idle_seconds,
            started_at_ms: self.started_at_ms,
            fallback: self.fallback.clone(),
        }
    }
}

/// Public runtime status safe to return from HTTP/CLI/doctor (never contains tokens).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicRuntimeStatus {
    pub running: bool,
    pub health: HealthStatus,
    pub generation: u64,
    pub instance_id: String,
    pub pid: u32,
    pub base_url: String,
    pub model_id: String,
    pub backend: BackendKind,
    pub runtime_build: String,
    pub ctx_size: u32,
    pub idle_seconds: Option<u32>,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<FallbackNotice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ready,
    Loading,
    Sleeping,
    Offline,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupFailureKind {
    DriverOrOpIncompatible,
    OutOfMemoryOrVramBusy,
    ModelCorruptOrInvalid,
    PermissionDenied,
    Timeout,
    Unknown,
}

/// Classifies `llama-server` startup failure output so fallback is restricted
/// strictly to driver/op incompatibilities (RFC-001 §3.2).
pub fn classify_startup_failure(stderr: &str, exit_code: Option<i32>) -> StartupFailureKind {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("out of memory")
        || lower.contains("cuda error: out of memory")
        || lower.contains("vk_error_out_of_device_memory")
        || lower.contains("failed to allocate")
        || lower.contains("insufficient vram")
        || lower.contains("not enough memory")
    {
        return StartupFailureKind::OutOfMemoryOrVramBusy;
    }
    if lower.contains("cuda driver version is insufficient")
        || lower.contains("call requires newer driver")
        || lower.contains("cudaerrorcallrequiresnewerdriver")
        || lower.contains("system has unsupported display driver")
        || lower.contains("cudaerrorsystemdriver")
        || lower.contains("forward compatibility")
        || lower.contains("compatnotsupported")
        || lower.contains("no kernel image is available")
        || lower.contains("unsupported compute capability")
        || lower.contains("cudaerrornosupported")
        || lower.contains("cudaerrorinsufficientdriver")
        || lower.contains("vk_error_incompatible_driver")
        || lower.contains("vk_error_initialization_failed")
        || lower.contains("unsupported gpu")
        || lower.contains("illegal instruction")
        || lower.contains("cublas64")
        || lower.contains("cudart64")
        || lower.contains("vulkan-1.dll")
        || lower.contains("ggml-cuda.dll")
        || lower.contains("ggml-vulkan.dll")
        || lower.contains("operator not supported")
        || lower.contains("kernel not found")
        || matches!(exit_code, Some(-1073741515))
    // STATUS_DLL_NOT_FOUND
    {
        return StartupFailureKind::DriverOrOpIncompatible;
    }
    if lower.contains("invalid gguf")
        || lower.contains("failed to load model")
        || lower.contains("unknown model architecture")
        || lower.contains("tensor") && lower.contains("corrupt")
    {
        return StartupFailureKind::ModelCorruptOrInvalid;
    }
    if lower.contains("access is denied") || lower.contains("permission denied") {
        return StartupFailureKind::PermissionDenied;
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return StartupFailureKind::Timeout;
    }
    StartupFailureKind::Unknown
}

/// Returns the next backend to try for bounded fallback (only on
/// `DriverOrOpIncompatible`), or `None` if fallback is disallowed or exhausted.
pub fn plan_backend_fallback(
    current: BackendKind,
    failure: StartupFailureKind,
    tried: &[BackendKind],
) -> Option<BackendKind> {
    if failure != StartupFailureKind::DriverOrOpIncompatible {
        return None;
    }
    fallback_chain_after(current)
        .iter()
        .copied()
        .find(|cand| !tried.contains(cand))
}

/// Active borrower lease holding the shared cross-process Windows Job Object handle.
/// Dropping the lease releases this process's reference; `llama-server` stays alive
/// as long as at least one borrower holds a handle, and is reaped immediately by
/// the Windows kernel when the last handle closes.
pub struct RuntimeLease {
    pub state: RuntimeState,
    api_key: Zeroizing<String>,
    #[cfg(windows)]
    _job_handle: std::os::windows::io::OwnedHandle,
    #[cfg(not(windows))]
    _child: Option<Arc<Mutex<Option<Child>>>>,
}

impl RuntimeLease {
    pub fn base_url(&self) -> String {
        self.state.base_url()
    }

    pub fn api_key(&self) -> &str {
        self.api_key.as_str()
    }

    pub fn model_id(&self) -> &str {
        &self.state.model_id
    }

    pub fn public_status(&self, health: HealthStatus) -> PublicRuntimeStatus {
        self.state.public_status(health)
    }
}

pub struct LaunchSpec {
    pub runtime_exe: PathBuf,
    pub runtime_build: String,
    pub backend: BackendKind,
    pub model_path: PathBuf,
    pub model_id: String,
    pub ctx_size: u32,
    pub idle_minutes: Option<u32>,
    pub startup_timeout: Duration,
}

pub fn normalized_dir_hash(data_dir: &Path) -> String {
    let canonical = fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let mut hasher = Sha256::new();
    let norm = canonical.to_string_lossy().to_ascii_lowercase();
    hasher.update(norm.as_bytes());
    hex::encode(&hasher.finalize()[..8])
}

pub fn kernel_object_names(data_dir: &Path) -> (String, String) {
    let sid = current_user_sid().unwrap_or_else(|_| "unknown-sid".into());
    let safe_sid: String = sid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = normalized_dir_hash(data_dir);
    (
        format!(r"Local\TyperiaryLlmMutex_{safe_sid}_{hash}"),
        format!(r"Local\TyperiaryLlmJob_{safe_sid}_{hash}"),
    )
}

pub fn read_runtime_state(paths: &LlmPaths) -> Result<Option<RuntimeState>> {
    match fs::read(&paths.runtime_state_file) {
        Ok(bytes) => {
            let state: RuntimeState =
                serde_json::from_slice(&bytes).context("解析 runtime-state.json 失败")?;
            Ok(Some(state))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).context("读取 runtime-state.json 失败"),
    }
}

pub fn save_runtime_state(paths: &LlmPaths, state: &RuntimeState) -> Result<()> {
    if let Some(parent) = paths.runtime_state_file.parent() {
        check_not_reparse(parent)?;
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(state)?;
    atomic_write(&paths.runtime_state_file, &json, true).context("原子写入 runtime-state.json 失败")
}

#[derive(Debug)]
struct StartupLaunchError {
    kind: StartupFailureKind,
    exit_summary: String,
    stderr: String,
}

impl std::fmt::Display for StartupLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "llama-server 启动后退出（{}, {:?}）：{}",
            self.exit_summary,
            self.kind,
            self.stderr.trim()
        )
    }
}

impl std::error::Error for StartupLaunchError {}

fn build_candidate_backends(preferred: BackendKind, fallbacks: &[BackendKind]) -> Vec<BackendKind> {
    let mut out = Vec::with_capacity(3);
    for cand in std::iter::once(preferred).chain(fallbacks.iter().copied()) {
        if !out.contains(&cand) {
            out.push(cand);
            if out.len() >= 3 {
                break;
            }
        }
    }
    out
}

fn failure_reason_summary(err: &StartupLaunchError) -> String {
    let trimmed = err.stderr.trim();
    if !trimmed.is_empty() {
        const MAX_CHARS: usize = 512;
        if trimmed.chars().count() > MAX_CHARS {
            let truncated: String = trimmed.chars().take(MAX_CHARS).collect();
            return format!("{truncated}…");
        }
        return trimmed.to_owned();
    }
    err.exit_summary.clone()
}

fn try_reuse_existing(
    paths: &LlmPaths,
    model_id: &str,
    allowed_backends: &[BackendKind],
    ctx_size: u32,
) -> Option<RuntimeLease> {
    let (mutex_name, job_name) = kernel_object_names(&paths.data_dir);

    #[cfg(windows)]
    let _mutex_guard = win::NamedMutexGuard::acquire(&mutex_name, Duration::from_secs(30)).ok()?;

    let existing = read_runtime_state(paths).ok().flatten()?;
    if existing.model_id != model_id
        || existing.ctx_size != ctx_size
        || !allowed_backends.contains(&existing.backend)
    {
        return None;
    }
    let api_key = unprotect_token_from_state(&existing.protected_api_key).ok()?;
    if !verify_existing_instance(&existing, &api_key, Duration::from_secs(3)) {
        return None;
    }

    #[cfg(windows)]
    {
        let job = win::open_shared_job(&job_name).ok()?;
        Some(RuntimeLease {
            state: existing,
            api_key,
            _job_handle: job,
        })
    }
    #[cfg(not(windows))]
    {
        Some(RuntimeLease {
            state: existing,
            api_key,
            _child: None,
        })
    }
}

fn acquire_or_start_with_fallback_using<T, R, L>(
    paths: &LlmPaths,
    req: &FallbackLaunchRequest,
    mut try_reuse: R,
    mut launch: L,
) -> Result<T>
where
    R: FnMut(&[BackendKind]) -> Option<T>,
    L: FnMut(BackendKind, Option<FallbackNotice>) -> Result<T>,
{
    let candidates = build_candidate_backends(req.preferred_backend, &req.fallback_backends);

    // Reuse any valid existing running instance serving this model on a candidate backend.
    if let Some(reused) = try_reuse(&candidates) {
        return Ok(reused);
    }

    let is_installed = |backend: BackendKind| {
        paths
            .runtime_dir(LLAMA_CPP_BUILD_TAG, backend)
            .join("llama-server.exe")
            .exists()
    };

    let Some(mut idx) = candidates.iter().copied().position(is_installed) else {
        bail!(
            "未安装可用的内置运行时后端（首选：{}）",
            req.preferred_backend
        );
    };

    let mut pending_notice = if candidates[idx] != req.preferred_backend {
        Some(FallbackNotice {
            from_backend: req.preferred_backend,
            active_backend: candidates[idx],
            reason: "首选后端未安装，使用已安装的兼容回退后端".into(),
        })
    } else {
        None
    };

    loop {
        let current = candidates[idx];
        match launch(current, pending_notice.take()) {
            Ok(lease) => return Ok(lease),
            Err(err) => {
                let Some(launch_err) = err.downcast_ref::<StartupLaunchError>() else {
                    return Err(err);
                };
                if launch_err.kind != StartupFailureKind::DriverOrOpIncompatible {
                    return Err(err);
                }
                let reason = failure_reason_summary(launch_err);
                let Some(&next_backend) = candidates.get(idx + 1) else {
                    return Err(err);
                };
                if !is_installed(next_backend) {
                    return Err(anyhow::Error::new(FallbackDownloadRequired {
                        failed_backend: current,
                        next_backend,
                        download_bytes: runtime_manifest(next_backend).total_download_bytes(),
                        reason,
                    }));
                }
                pending_notice = Some(FallbackNotice {
                    from_backend: req.preferred_backend,
                    active_backend: next_backend,
                    reason: format!(
                        "{} 启动不兼容（{}），已自动回退到 {}",
                        current.display_name(),
                        reason,
                        next_backend.display_name()
                    ),
                });
                idx += 1;
            }
        }
    }
}

/// Acquires a running verified builtin `llama-server` matching `req` on any
/// candidate backend (`[preferred_backend] + fallback_backends`, deduplicated,
/// max 3), or launches the first installed candidate with bounded fallback on
/// `DriverOrOpIncompatible` failures. Never silently downloads missing backends.
pub fn acquire_or_start_with_fallback(
    paths: &LlmPaths,
    req: &FallbackLaunchRequest,
) -> Result<RuntimeLease> {
    paths.ensure_layout()?;
    acquire_or_start_with_fallback_using(
        paths,
        req,
        |candidates| try_reuse_existing(paths, &req.model_id, candidates, req.ctx_size),
        |backend, fallback| {
            let spec = LaunchSpec {
                runtime_exe: paths
                    .runtime_dir(LLAMA_CPP_BUILD_TAG, backend)
                    .join("llama-server.exe"),
                runtime_build: LLAMA_CPP_BUILD_TAG.to_owned(),
                backend,
                model_path: req.model_path.clone(),
                model_id: req.model_id.clone(),
                ctx_size: req.ctx_size,
                idle_minutes: req.idle_minutes,
                startup_timeout: req.startup_timeout,
            };
            acquire_or_start_inner(paths, &spec, fallback)
        },
    )
}

/// Acquires a running verified builtin `llama-server` matching `spec`, or
/// launches a new one under the SID+dir named mutex and cross-process Job Object.
pub fn acquire_or_start(paths: &LlmPaths, spec: &LaunchSpec) -> Result<RuntimeLease> {
    acquire_or_start_inner(paths, spec, None)
}

fn acquire_or_start_inner(
    paths: &LlmPaths,
    spec: &LaunchSpec,
    fallback: Option<FallbackNotice>,
) -> Result<RuntimeLease> {
    paths.ensure_layout()?;
    let (mutex_name, job_name) = kernel_object_names(&paths.data_dir);

    #[cfg(windows)]
    let _mutex_guard = win::NamedMutexGuard::acquire(&mutex_name, Duration::from_secs(30))?;

    // Re-check existing state AFTER acquiring the startup mutex.
    if let Some(existing) = read_runtime_state(paths).ok().flatten()
        && existing.model_id == spec.model_id
        && existing.backend == spec.backend
        && existing.ctx_size == spec.ctx_size
        && let Ok(api_key) = unprotect_token_from_state(&existing.protected_api_key)
        && verify_existing_instance(&existing, &api_key, Duration::from_secs(3))
    {
        #[cfg(windows)]
        {
            if let Ok(job) = win::open_shared_job(&job_name) {
                return Ok(RuntimeLease {
                    state: existing,
                    api_key,
                    _job_handle: job,
                });
            }
        }
        #[cfg(not(windows))]
        {
            return Ok(RuntimeLease {
                state: existing,
                api_key,
                _child: None,
            });
        }
    }

    // No valid reusable instance for this spec — spawn a fresh managed process.
    let next_gen = read_runtime_state(paths)
        .ok()
        .flatten()
        .map_or(1, |s| s.generation.saturating_add(1));

    let port = pick_ephemeral_loopback_port()?;
    let api_key = generate_session_api_key();
    let protected_api_key = protect_token_for_state(&api_key)?;
    let args = build_llama_server_args(
        port,
        &spec.model_path,
        &spec.model_id,
        spec.ctx_size,
        spec.idle_minutes,
    )?;
    let idle_seconds = validate_idle_minutes(spec.idle_minutes)?;

    let mut cmd = Command::new(&spec.runtime_exe);
    cmd.args(&args)
        .env("LLAMA_API_KEY", api_key.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = spec.runtime_exe.parent() {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }

    #[cfg(windows)]
    let job_handle = win::create_or_open_kill_on_close_job(&job_name)?;

    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动 llama-server 失败：{}", spec.runtime_exe.display()))?;
    let pid = child.id();

    #[cfg(windows)]
    if let Err(err) = win::assign_child_to_job(&job_handle, &child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err).context("将 llama-server 加入跨进程 Job Object 失败");
    }

    let stderr_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let buf = Arc::clone(&stderr_buf);
        let _ = std::thread::Builder::new()
            .name("llama-server-stderr".into())
            .spawn(move || {
                use std::io::Read;
                let mut tmp = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    let mut guard = buf.lock().unwrap();
                    if guard.len() < 16 * 1024 {
                        guard.push_str(&String::from_utf8_lossy(&tmp[..n]));
                    }
                }
            });
    }

    let process_creation_time = query_process_creation_time(pid).unwrap_or(0);
    let canon_exe = fs::canonicalize(&spec.runtime_exe)
        .unwrap_or_else(|_| spec.runtime_exe.clone())
        .display()
        .to_string();

    let state = RuntimeState {
        generation: next_gen,
        instance_id: hex::encode(&Vault::generate_key()[..8]),
        pid,
        process_creation_time,
        exe_path: canon_exe,
        host: "127.0.0.1".into(),
        port,
        model_id: spec.model_id.clone(),
        model_path: spec.model_path.display().to_string(),
        backend: spec.backend,
        runtime_build: spec.runtime_build.clone(),
        ctx_size: spec.ctx_size,
        idle_seconds,
        protected_api_key,
        started_at_ms: unix_time_ms(),
        fallback,
    };

    // Wait for authenticated `/health` + `/v1/models` readiness with bounded timeout.
    let deadline = Instant::now() + spec.startup_timeout;
    let base_url = state.base_url();
    loop {
        if let Ok(Some(exit)) = child.try_wait() {
            let err_text = stderr_buf.lock().unwrap().clone();
            let kind = classify_startup_failure(&err_text, exit.code());
            return Err(anyhow::Error::new(StartupLaunchError {
                kind,
                exit_summary: exit.to_string(),
                stderr: err_text,
            }));
        }
        let health = probe_health_no_wake(&base_url, Duration::from_secs(2));
        if health == HealthStatus::Ready
            && verify_authenticated_model_identity(
                &base_url,
                &api_key,
                &state.model_id,
                Duration::from_secs(2),
            )
        {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "等待 llama-server 就绪超时（{} 秒）",
                spec.startup_timeout.as_secs()
            );
        }
        std::thread::sleep(STARTUP_POLL_INTERVAL);
    }

    save_runtime_state(paths, &state)?;

    Ok(RuntimeLease {
        state,
        api_key,
        #[cfg(windows)]
        _job_handle: job_handle,
        #[cfg(not(windows))]
        _child: Some(Arc::new(Mutex::new(Some(child)))),
    })
}

/// Strictly verifies a persisted runtime state before reuse:
/// 1. PID alive and exact `process_creation_time` match.
/// 2. Running exe path matches canonicalized `state.exe_path`.
/// 3. Local TCP listener on `127.0.0.1:<port>` is owned by `state.pid`.
/// 4. Authenticated `GET /v1/models` matches `state.model_id`.
pub fn verify_existing_instance(state: &RuntimeState, api_key: &str, timeout: Duration) -> bool {
    if state.pid == 0 || state.process_creation_time == 0 {
        return false;
    }
    let Some(actual_ct) = query_process_creation_time(state.pid) else {
        return false;
    };
    if actual_ct != state.process_creation_time {
        return false;
    }
    let Some(actual_exe) = query_process_image_path(state.pid) else {
        return false;
    };
    if !paths_equal_case_insensitive(&actual_exe, &state.exe_path) {
        return false;
    }
    if find_listener_pid_for_port(state.port) != Some(state.pid) {
        return false;
    }
    verify_authenticated_model_identity(&state.base_url(), api_key, &state.model_id, timeout)
}

fn paths_equal_case_insensitive(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.trim()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

/// Stops the managed instance ONLY after proving PID + creation time + exe path
/// match the recorded `RuntimeState`. Never terminates an arbitrary PID!
pub fn stop_verified_managed_instance(paths: &LlmPaths) -> Result<bool> {
    let Some(state) = read_runtime_state(paths)? else {
        return Ok(false);
    };
    let Some(actual_ct) = query_process_creation_time(state.pid) else {
        let _ = fs::remove_file(&paths.runtime_state_file);
        return Ok(false);
    };
    if actual_ct != state.process_creation_time {
        let _ = fs::remove_file(&paths.runtime_state_file);
        return Ok(false);
    }
    let Some(actual_exe) = query_process_image_path(state.pid) else {
        return Ok(false);
    };
    if !paths_equal_case_insensitive(&actual_exe, &state.exe_path) {
        return Ok(false);
    }
    terminate_process_by_pid(state.pid)?;
    let _ = fs::remove_file(&paths.runtime_state_file);
    Ok(true)
}

fn loopback_agent(timeout: Duration) -> Agent {
    let cfg = Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build();
    Agent::new_with_config(cfg)
}

/// Non-wake `/health` probe (does NOT send placeholder inference or reset the
/// `--sleep-idle-seconds` timer).
pub fn probe_health_no_wake(base_url: &str, timeout: Duration) -> HealthStatus {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    let Ok(mut resp) = loopback_agent(timeout).get(&url).call() else {
        return HealthStatus::Offline;
    };
    let code = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    let lower = body.to_ascii_lowercase();
    match code {
        200 => {
            if lower.contains("sleep") {
                HealthStatus::Sleeping
            } else {
                HealthStatus::Ready
            }
        }
        503 => {
            if lower.contains("sleep") {
                HealthStatus::Sleeping
            } else {
                HealthStatus::Loading
            }
        }
        _ => HealthStatus::Error,
    }
}

/// Authenticated `GET /v1/models` identity check verifying the expected model alias.
pub fn verify_authenticated_model_identity(
    base_url: &str,
    api_key: &str,
    expected_model_id: &str,
    timeout: Duration,
) -> bool {
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let Ok(mut resp) = loopback_agent(timeout)
        .get(&url)
        .header("Authorization", &format!("Bearer {api_key}"))
        .call()
    else {
        return false;
    };
    if resp.status().as_u16() != 200 {
        return false;
    }
    let Ok(json): Result<serde_json::Value, _> = resp.body_mut().read_json() else {
        return false;
    };
    json.get("data")
        .and_then(|d| d.as_array())
        .is_some_and(|arr| {
            arr.iter().any(|item| {
                item.get("id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| id == expected_model_id)
            })
        })
}

/// Calls authenticated `POST /tokenize` on the builtin `llama-server` so
/// prompt budgets can use exact model tokenization when available.
pub fn tokenize(
    base_url: &str,
    api_key: &str,
    content: &str,
    timeout: Duration,
) -> Result<Vec<i64>> {
    #[derive(Serialize)]
    struct Req<'a> {
        content: &'a str,
    }
    #[derive(Deserialize)]
    struct Resp {
        tokens: Vec<i64>,
    }
    let url = format!("{}/tokenize", base_url.trim_end_matches('/'));
    let mut resp = loopback_agent(timeout)
        .post(&url)
        .header("Authorization", &format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .send_json(Req { content })
        .context("请求 /tokenize 失败")?;
    ensure!(
        resp.status().as_u16() == 200,
        "/tokenize 返回异常状态：{}",
        resp.status()
    );
    let parsed: Resp = resp
        .body_mut()
        .read_json()
        .context("解析 /tokenize 响应失败")?;
    Ok(parsed.tokens)
}

fn pick_ephemeral_loopback_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("分配本机动态端口失败")?;
    let port = listener.local_addr()?.port();
    Ok(port)
}

#[cfg(windows)]
pub fn current_user_sid() -> Result<String> {
    win::current_user_sid()
}

#[cfg(not(windows))]
pub fn current_user_sid() -> Result<String> {
    Ok("non-windows".into())
}

#[cfg(windows)]
fn query_process_creation_time(pid: u32) -> Option<u64> {
    win::query_process_creation_time(pid)
}

#[cfg(not(windows))]
fn query_process_creation_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(windows)]
fn query_process_image_path(pid: u32) -> Option<String> {
    win::query_process_image_path(pid)
}

#[cfg(not(windows))]
fn query_process_image_path(_pid: u32) -> Option<String> {
    None
}

#[cfg(windows)]
fn terminate_process_by_pid(pid: u32) -> Result<()> {
    win::terminate_process_by_pid(pid)
}

#[cfg(not(windows))]
fn terminate_process_by_pid(_pid: u32) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, FILETIME, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
            },
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1,
                },
                GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            System::{
                JobObjects::{
                    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                    OpenJobObjectW, SetInformationJobObject,
                },
                Threading::{
                    CreateMutexW, GetCurrentProcess, GetProcessTimes, OpenProcess,
                    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                    PROCESS_TERMINATE, QueryFullProcessImageNameW, ReleaseMutex, TerminateProcess,
                    WaitForSingleObject,
                },
            },
        },
        core::{HSTRING, PCWSTR, PWSTR},
    };

    struct SecurityDescriptorGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SecurityDescriptorGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.0)));
                }
            }
        }
    }

    pub(super) fn current_user_sid() -> Result<String> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .context("OpenProcessToken 失败")?;
        let _token_guard = unsafe { OwnedHandle::from_raw_handle(token.0) };

        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        ensure!(needed > 0, "GetTokenInformation 返回空长度");

        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .context("GetTokenInformation(TokenUser) 失败")?;

        let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        let mut sid_pwstr = PWSTR::null();
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_pwstr) }
            .context("ConvertSidToStringSidW 失败")?;
        let sid = unsafe { sid_pwstr.to_string() }.context("解析 SID 字符串失败");
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sid_pwstr.0.cast())));
        }
        sid
    }

    /// Builds a user-only DACL security descriptor (`D:P(A;;GA;;;<SID>)`) for
    /// named kernel mutexes and Job Objects.
    fn user_only_security_descriptor() -> Result<SecurityDescriptorGuard> {
        let sid = current_user_sid()?;
        let sddl = HSTRING::from(format!("D:P(A;;GA;;;{sid})"));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .context("创建用户专属 DACL 失败")?;
        Ok(SecurityDescriptorGuard(sd))
    }

    pub(super) struct NamedMutexGuard {
        handle: OwnedHandle,
    }

    impl NamedMutexGuard {
        pub(super) fn acquire(name: &str, timeout: Duration) -> Result<Self> {
            let sd = user_only_security_descriptor()?;
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0.0,
                bInheritHandle: false.into(),
            };
            let hname = HSTRING::from(name);
            let raw = unsafe { CreateMutexW(Some(&sa), false, PCWSTR(hname.as_ptr())) }
                .context("创建运行时启动互斥量失败")?;
            let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
            let wait_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
            let rc = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), wait_ms) };
            // WAIT_ABANDONED (0x80) also grants ownership after a crashed process.
            ensure!(
                rc == WAIT_OBJECT_0 || rc.0 == 0x80,
                if rc == WAIT_TIMEOUT {
                    "等待其他进程启动 llama-server 超时"
                } else {
                    "获取运行时启动互斥量失败"
                }
            );
            Ok(Self { handle })
        }
    }

    impl Drop for NamedMutexGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = ReleaseMutex(HANDLE(self.handle.as_raw_handle()));
            }
        }
    }

    pub(super) fn create_or_open_kill_on_close_job(name: &str) -> Result<OwnedHandle> {
        let sd = user_only_security_descriptor()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0.0,
            bInheritHandle: false.into(),
        };
        let hname = HSTRING::from(name);
        let raw = unsafe { CreateJobObjectW(Some(&sa), PCWSTR(hname.as_ptr())) }
            .context("创建命名 Job Object 失败")?;
        let job = unsafe { OwnedHandle::from_raw_handle(raw.0) };

        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                HANDLE(job.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        }
        .context("设置 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE 失败")?;
        Ok(job)
    }

    pub(super) fn open_shared_job(name: &str) -> Result<OwnedHandle> {
        const JOB_OBJECT_QUERY: u32 = 0x0004;
        let hname = HSTRING::from(name);
        let raw = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, false, PCWSTR(hname.as_ptr())) }
            .context("打开共享 Job Object 失败")?;
        Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
    }

    pub(super) fn assign_child_to_job(job: &OwnedHandle, child: &Child) -> Result<()> {
        unsafe {
            AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle()))
        }
        .context("AssignProcessToJobObject 失败")
    }

    pub(super) fn query_process_creation_time(pid: u32) -> Option<u64> {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let (mut create, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let ok =
            unsafe { GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user).is_ok() };
        unsafe {
            let _ = CloseHandle(h);
        }
        ok.then_some(((create.dwHighDateTime as u64) << 32) | create.dwLowDateTime as u64)
    }

    pub(super) fn query_process_image_path(pid: u32) -> Option<String> {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok()
        };
        unsafe {
            let _ = CloseHandle(h);
        }
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }

    pub(super) fn terminate_process_by_pid(pid: u32) -> Result<()> {
        let h = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }
            .context("打开受管进程以终止失败")?;
        let res = unsafe { TerminateProcess(h, 0) };
        unsafe {
            let _ = CloseHandle(h);
        }
        res.context("终止受管进程失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Header, Response, Server};

    #[test]
    fn builds_exact_llama_server_args_and_validates_idle_minutes() {
        let args = build_llama_server_args(
            18080,
            Path::new(r"C:\models\qwen3.5-9b-q4_k_m.gguf"),
            "qwen3.5-9b",
            16384,
            Some(10),
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--host",
                "127.0.0.1",
                "--port",
                "18080",
                "-m",
                r"C:\models\qwen3.5-9b-q4_k_m.gguf",
                "--alias",
                "qwen3.5-9b",
                "--jinja",
                "--no-webui",
                "--parallel",
                "1",
                "--ctx-size",
                "16384",
                "--sleep-idle-seconds",
                "600",
            ]
        );
        // Never sleep omits --sleep-idle-seconds
        let args_never = build_llama_server_args(
            18080,
            Path::new(r"C:\models\qwen3.5-9b-q4_k_m.gguf"),
            "qwen3.5-9b",
            8192,
            None,
        )
        .unwrap();
        assert!(!args_never.iter().any(|a| a == "--sleep-idle-seconds"));
        assert!(!args_never.iter().any(|a| a.contains("api-key")));
        assert!(validate_idle_minutes(Some(7)).is_err());
        assert_eq!(validate_idle_minutes(Some(5)).unwrap(), Some(300));
        assert_eq!(validate_idle_minutes(Some(30)).unwrap(), Some(1800));
        assert_eq!(validate_idle_minutes(Some(60)).unwrap(), Some(3600));
    }

    #[test]
    fn classifies_failures_and_bounds_fallback() {
        assert_eq!(
            classify_startup_failure(
                "CUDA driver version is insufficient for CUDA runtime",
                Some(1)
            ),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure("CUDA error: call requires newer driver", Some(1)),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure("cudaErrorCallRequiresNewerDriver", Some(1)),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure(
                "system has unsupported display driver / cuda driver version",
                Some(1)
            ),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure("cudaErrorSystemDriverMismatch", Some(1)),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure(
                "forward compatibility was attempted on non supported HW",
                Some(1)
            ),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure("cudaErrorCompatNotSupportedOnDevice", Some(1)),
            StartupFailureKind::DriverOrOpIncompatible
        );
        assert_eq!(
            classify_startup_failure("cudaMalloc failed: out of memory", Some(1)),
            StartupFailureKind::OutOfMemoryOrVramBusy
        );
        assert_eq!(
            classify_startup_failure("failed to load model: invalid gguf", Some(1)),
            StartupFailureKind::ModelCorruptOrInvalid
        );

        assert_eq!(
            plan_backend_fallback(
                BackendKind::Cuda13_5,
                StartupFailureKind::DriverOrOpIncompatible,
                &[BackendKind::Cuda13_5]
            ),
            Some(BackendKind::Cuda12_4)
        );
        assert_eq!(
            plan_backend_fallback(
                BackendKind::Cuda13_5,
                StartupFailureKind::DriverOrOpIncompatible,
                &[BackendKind::Cuda13_5, BackendKind::Cuda12_4]
            ),
            Some(BackendKind::Vulkan)
        );
        assert_eq!(
            plan_backend_fallback(
                BackendKind::Cuda13_5,
                StartupFailureKind::OutOfMemoryOrVramBusy,
                &[BackendKind::Cuda13_5]
            ),
            None
        );
    }

    #[test]
    fn dpapi_token_round_trip_and_csprng_key() {
        let key = generate_session_api_key();
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        let stored = protect_token_for_state(&key).unwrap();
        #[cfg(windows)]
        assert!(stored.starts_with("dpapi:"));
        let recovered = unprotect_token_from_state(&stored).unwrap();
        assert_eq!(recovered.as_str(), key.as_str());
    }

    #[cfg(windows)]
    #[test]
    fn named_mutex_and_shared_job_object_open_across_handles() {
        let dir = std::env::temp_dir().join(format!(
            "typeriary-job-test-{}",
            hex::encode(&Vault::generate_key()[..8])
        ));
        fs::create_dir_all(&dir).unwrap();
        let (mutex_name, job_name) = kernel_object_names(&dir);
        assert!(mutex_name.contains("TyperiaryLlmMutex_S-1-"));
        assert!(job_name.contains("TyperiaryLlmJob_S-1-"));

        let _m = win::NamedMutexGuard::acquire(&mutex_name, Duration::from_secs(2)).unwrap();
        let j1 = win::create_or_open_kill_on_close_job(&job_name).unwrap();
        let j2 = win::open_shared_job(&job_name).unwrap();
        drop(j1);
        // Job remains alive while second borrower handle j2 is open.
        let j3 = win::open_shared_job(&job_name).unwrap();
        drop(j2);
        drop(j3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mock_server_health_models_and_tokenize() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let base_url = format!("http://{addr}");
        let expected_key = "test-secret-token";

        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let mut req = server.recv().unwrap();
                match req.url() {
                    "/health" => {
                        let _ = req.respond(Response::from_string(r#"{"status":"ok"}"#));
                    }
                    "/v1/models" => {
                        let auth = req
                            .headers()
                            .iter()
                            .find(|h| h.field.equiv("Authorization"))
                            .map(|h| h.value.as_str().to_owned());
                        assert_eq!(auth.as_deref(), Some("Bearer test-secret-token"));
                        let h = Header::from_bytes("Content-Type", "application/json").unwrap();
                        let _ = req.respond(
                            Response::from_string(r#"{"data":[{"id":"qwen3.5-9b"}]}"#)
                                .with_header(h),
                        );
                    }
                    "/tokenize" => {
                        let mut body = String::new();
                        let _ = req.as_reader().read_to_string(&mut body);
                        let h = Header::from_bytes("Content-Type", "application/json").unwrap();
                        let _ = req.respond(
                            Response::from_string(r#"{"tokens":[1,2,3,4]}"#).with_header(h),
                        );
                    }
                    other => panic!("unexpected path: {other}"),
                }
            }
        });

        assert_eq!(
            probe_health_no_wake(&base_url, Duration::from_secs(2)),
            HealthStatus::Ready
        );
        assert!(verify_authenticated_model_identity(
            &base_url,
            expected_key,
            "qwen3.5-9b",
            Duration::from_secs(2)
        ));
        let tokens = tokenize(&base_url, expected_key, "hello", Duration::from_secs(2)).unwrap();
        assert_eq!(tokens, vec![1, 2, 3, 4]);
        handle.join().unwrap();
    }

    fn temp_llm_paths(tag: &str) -> (PathBuf, LlmPaths) {
        let dir = std::env::temp_dir().join(format!(
            "typeriary-fallback-test-{tag}-{}",
            hex::encode(&Vault::generate_key()[..8])
        ));
        let paths = LlmPaths::new(&dir, None);
        paths.ensure_layout().unwrap();
        (dir, paths)
    }

    fn install_dummy_runtime(paths: &LlmPaths, backend: BackendKind) {
        let dir = paths.runtime_dir(LLAMA_CPP_BUILD_TAG, backend);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("llama-server.exe"), b"dummy").unwrap();
    }

    #[test]
    fn fallback_launch_returns_download_required_with_exact_manifest_bytes() {
        let (dir, paths) = temp_llm_paths("download-req");
        install_dummy_runtime(&paths, BackendKind::Cuda13_5);

        let req = FallbackLaunchRequest {
            model_path: paths.model_path("qwen3.5-9b-q4_k_m.gguf"),
            model_id: "qwen3.5-9b".into(),
            ctx_size: DEFAULT_CTX_SIZE,
            idle_minutes: DEFAULT_IDLE_MINUTES,
            startup_timeout: Duration::from_secs(5),
            preferred_backend: BackendKind::Cuda13_5,
            fallback_backends: vec![BackendKind::Vulkan, BackendKind::Cpu, BackendKind::Cuda12_4],
        };

        let err = acquire_or_start_with_fallback_using(
            &paths,
            &req,
            |cands| {
                // Deduplicated and capped at max 3 candidates.
                assert_eq!(
                    cands,
                    &[BackendKind::Cuda13_5, BackendKind::Vulkan, BackendKind::Cpu]
                );
                None::<(BackendKind, Option<FallbackNotice>)>
            },
            |backend, notice| {
                assert_eq!(backend, BackendKind::Cuda13_5);
                assert!(notice.is_none());
                Err(anyhow::Error::new(StartupLaunchError {
                    kind: StartupFailureKind::DriverOrOpIncompatible,
                    exit_summary: "exit code: 1".into(),
                    stderr: "CUDA error: call requires newer driver".into(),
                }))
            },
        )
        .unwrap_err();

        let dl = err.downcast_ref::<FallbackDownloadRequired>().unwrap();
        assert_eq!(dl.failed_backend, BackendKind::Cuda13_5);
        assert_eq!(dl.next_backend, BackendKind::Vulkan);
        assert_eq!(
            dl.download_bytes,
            runtime_manifest(BackendKind::Vulkan).total_download_bytes()
        );
        assert!(dl.reason.contains("call requires newer driver"));
        assert!(dl.to_string().contains("vulkan") || dl.to_string().contains("Vulkan"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_launch_uses_installed_fallback_on_driver_incompatibility() {
        let (dir, paths) = temp_llm_paths("driver-fallback");
        install_dummy_runtime(&paths, BackendKind::Cuda13_5);
        install_dummy_runtime(&paths, BackendKind::Vulkan);

        let req = FallbackLaunchRequest {
            model_path: paths.model_path("qwen3.5-9b-q4_k_m.gguf"),
            model_id: "qwen3.5-9b".into(),
            ctx_size: DEFAULT_CTX_SIZE,
            idle_minutes: DEFAULT_IDLE_MINUTES,
            startup_timeout: Duration::from_secs(5),
            preferred_backend: BackendKind::Cuda13_5,
            fallback_backends: vec![BackendKind::Vulkan, BackendKind::Cpu],
        };

        let mut tried = Vec::new();
        let (active, notice) = acquire_or_start_with_fallback_using(
            &paths,
            &req,
            |_| None,
            |backend, notice| {
                tried.push(backend);
                if backend == BackendKind::Cuda13_5 {
                    Err(anyhow::Error::new(StartupLaunchError {
                        kind: StartupFailureKind::DriverOrOpIncompatible,
                        exit_summary: "exit code: 1".into(),
                        stderr: "CUDA error: call requires newer driver".into(),
                    }))
                } else {
                    Ok((backend, notice))
                }
            },
        )
        .unwrap();

        assert_eq!(tried, vec![BackendKind::Cuda13_5, BackendKind::Vulkan]);
        assert_eq!(active, BackendKind::Vulkan);
        let notice = notice.unwrap();
        assert_eq!(notice.from_backend, BackendKind::Cuda13_5);
        assert_eq!(notice.active_backend, BackendKind::Vulkan);
        assert!(notice.reason.contains("call requires newer driver"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_launch_uses_installed_fallback_when_preferred_missing_and_reuses_any_candidate() {
        let (dir, paths) = temp_llm_paths("preferred-missing");
        let req = FallbackLaunchRequest {
            model_path: paths.model_path("qwen3.5-9b-q4_k_m.gguf"),
            model_id: "qwen3.5-9b".into(),
            ctx_size: DEFAULT_CTX_SIZE,
            idle_minutes: DEFAULT_IDLE_MINUTES,
            startup_timeout: Duration::from_secs(5),
            preferred_backend: BackendKind::Cuda13_5,
            fallback_backends: vec![BackendKind::Cuda13_5, BackendKind::Vulkan, BackendKind::Cpu],
        };

        // None installed -> clear error mentioning preferred backend.
        let none_err = acquire_or_start_with_fallback_using(
            &paths,
            &req,
            |_| None::<(BackendKind, Option<FallbackNotice>)>,
            |_, _| unreachable!("should not launch when nothing installed"),
        )
        .unwrap_err();
        assert!(none_err.to_string().contains("cuda-13.5"));

        // Reuse wins even when nothing is installed locally (e.g. running candidate).
        let (reused_backend, reused_notice) = acquire_or_start_with_fallback_using(
            &paths,
            &req,
            |cands| {
                assert_eq!(
                    cands,
                    &[BackendKind::Cuda13_5, BackendKind::Vulkan, BackendKind::Cpu]
                );
                Some((BackendKind::Vulkan, None::<FallbackNotice>))
            },
            |_, _| unreachable!("should reuse without launching"),
        )
        .unwrap();
        assert_eq!(reused_backend, BackendKind::Vulkan);
        assert!(reused_notice.is_none());

        // Preferred missing, fallback installed -> launches fallback with notice.
        install_dummy_runtime(&paths, BackendKind::Vulkan);
        let (active, notice) = acquire_or_start_with_fallback_using(
            &paths,
            &req,
            |_| None,
            |backend, notice| Ok((backend, notice)),
        )
        .unwrap();
        assert_eq!(active, BackendKind::Vulkan);
        let notice = notice.unwrap();
        assert_eq!(notice.from_backend, BackendKind::Cuda13_5);
        assert_eq!(notice.active_backend, BackendKind::Vulkan);
        assert_eq!(notice.reason, "首选后端未安装，使用已安装的兼容回退后端");

        // Non-driver error (OOM) must NOT fall back.
        install_dummy_runtime(&paths, BackendKind::Cuda13_5);
        install_dummy_runtime(&paths, BackendKind::Cpu);
        let mut oom_tried = Vec::new();
        let oom_err = acquire_or_start_with_fallback_using(
            &paths,
            &req,
            |_| None::<(BackendKind, Option<FallbackNotice>)>,
            |backend, _| {
                oom_tried.push(backend);
                Err(anyhow::Error::new(StartupLaunchError {
                    kind: StartupFailureKind::OutOfMemoryOrVramBusy,
                    exit_summary: "exit code: 1".into(),
                    stderr: "cudaMalloc failed: out of memory".into(),
                }))
            },
        )
        .unwrap_err();
        assert_eq!(oom_tried, vec![BackendKind::Cuda13_5]);
        assert!(oom_err.to_string().contains("out of memory"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_state_fallback_field_is_optional_and_omitted_when_none() {
        let state = RuntimeState {
            generation: 1,
            instance_id: "inst-1".into(),
            pid: 0,
            process_creation_time: 0,
            exe_path: "llama-server.exe".into(),
            host: "127.0.0.1".into(),
            port: 12345,
            model_id: "qwen3.5-9b".into(),
            model_path: "model.gguf".into(),
            backend: BackendKind::Cuda13_5,
            runtime_build: LLAMA_CPP_BUILD_TAG.into(),
            ctx_size: DEFAULT_CTX_SIZE,
            idle_seconds: Some(600),
            protected_api_key: "dpapi:00".into(),
            started_at_ms: 1,
            fallback: None,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert!(json.get("fallback").is_none());
        let pub_json = serde_json::to_value(state.public_status(HealthStatus::Ready)).unwrap();
        assert!(pub_json.get("fallback").is_none());

        let with_fb = RuntimeState {
            fallback: Some(FallbackNotice {
                from_backend: BackendKind::Cuda13_5,
                active_backend: BackendKind::Vulkan,
                reason: "compat".into(),
            }),
            ..state
        };
        let fb_json = serde_json::to_string(&with_fb).unwrap();
        let parsed: RuntimeState = serde_json::from_str(&fb_json).unwrap();
        assert_eq!(parsed.fallback, with_fb.fallback);
    }
}
