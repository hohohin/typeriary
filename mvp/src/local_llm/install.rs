//! Managed local LLM storage layout, disk-space checks, SHA-256 verified
//! downloads, safe archive extraction, offline import, and guarded removal
//! (RFC-001 §3.3).

use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use typeriary_poc_privacy_gateway::vault::Vault;

use crate::{
    keystore::atomic_write,
    local_llm::{
        gguf::validate_qwen35_text_gguf,
        manifests::{
            BackendKind, LLAMA_CPP_BUILD_TAG, ModelManifest, RuntimeArchive, RuntimeManifest,
            find_preset_by_sha256, model_manifest, runtime_manifest,
        },
    },
    net_util::{is_loopback, parse_windows_proxy_server, windows_proxy_server},
};

pub const ENV_RUNTIME_URL: &str = "TYPERIARY_LLM_RUNTIME_URL";
pub const ENV_MODEL_URL: &str = "TYPERIARY_LLM_MODEL_URL";
pub const RUNTIME_STATE_FILE: &str = "runtime-state.json";

/// Canonical directory layout under `<llm_root>` and `<data_dir>/llm/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmPaths {
    pub data_dir: PathBuf,
    pub llm_root: PathBuf,
    pub runtime_root: PathBuf,
    pub models_dir: PathBuf,
    pub manifests_dir: PathBuf,
    pub staging_dir: PathBuf,
    pub runtime_state_file: PathBuf,
}

impl LlmPaths {
    pub fn new(data_dir: &Path, llm_root: Option<&Path>) -> Self {
        let data_llm = data_dir.join("llm");
        let root = llm_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_llm.clone());
        Self {
            data_dir: data_dir.to_path_buf(),
            runtime_root: root.join("runtime"),
            models_dir: root.join("models"),
            manifests_dir: root.join("manifests"),
            staging_dir: root.join("staging"),
            runtime_state_file: data_llm.join(RUNTIME_STATE_FILE),
            llm_root: root,
        }
    }

    pub fn runtime_dir(&self, build_tag: &str, backend: BackendKind) -> PathBuf {
        self.runtime_root.join(build_tag).join(backend.as_str())
    }

    pub fn runtime_exe(&self, build_tag: &str, backend: BackendKind) -> PathBuf {
        self.runtime_dir(build_tag, backend)
            .join("llama-server.exe")
    }

    pub fn runtime_manifest_path(&self, build_tag: &str, backend: BackendKind) -> PathBuf {
        self.manifests_dir
            .join(format!("runtime-{build_tag}-{}.json", backend.as_str()))
    }

    pub fn model_path(&self, filename: &str) -> PathBuf {
        self.models_dir.join(filename)
    }

    pub fn model_manifest_path(&self, filename: &str) -> PathBuf {
        self.manifests_dir.join(format!("model-{filename}.json"))
    }

    pub fn ensure_layout(&self) -> Result<()> {
        for dir in [
            &self.llm_root,
            &self.runtime_root,
            &self.models_dir,
            &self.manifests_dir,
            &self.staging_dir,
        ] {
            check_not_reparse(dir)?;
            fs::create_dir_all(dir).with_context(|| format!("创建目录失败：{}", dir.display()))?;
        }
        if let Some(parent) = self.runtime_state_file.parent() {
            check_not_reparse(parent)?;
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstalledAssetManifest {
    pub kind: String,
    pub id: String,
    pub version: String,
    pub backend: Option<String>,
    pub source: String,
    pub filename: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub license: Option<String>,
    pub custom_source: bool,
    pub installed_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiskSpaceInfo {
    pub target_path: PathBuf,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub required_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallPhase {
    Detecting,
    Downloading,
    Verifying,
    Extracting,
    Placing,
    Ready,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstallProgress {
    pub phase: InstallPhase,
    pub message: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub fn ensure_not_cancelled(&self) -> Result<()> {
        ensure!(!self.is_cancelled(), "操作已取消");
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct InstallOptions {
    pub mirror_url: Option<String>,
    pub runtime_override: Option<String>,
    pub model_override: Option<String>,
    #[serde(skip)]
    pub cancel: CancelToken,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            mirror_url: None,
            runtime_override: None,
            model_override: None,
            cancel: CancelToken::new(),
        }
    }
}

pub(crate) fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
            != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub(crate) fn check_not_reparse(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                !is_reparse_or_symlink(&meta),
                "拒绝操作符号链接或重解析点：{}",
                path.display()
            );
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("检查路径属性失败：{}", path.display())),
    }
}

pub(crate) fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Checks available free space on the volume hosting `target_dir` using
/// `GetDiskFreeSpaceExW` on Windows.
pub fn check_disk_space(target_dir: &Path, required_bytes: u64) -> Result<DiskSpaceInfo> {
    let probe = nearest_existing_dir(target_dir)?;
    let (free_bytes, total_bytes) = query_volume_space(&probe)?;
    ensure!(
        free_bytes >= required_bytes,
        "目标卷可用空间不足（{}）：可用 {:.2} GiB，峰值需要 {:.2} GiB",
        probe.display(),
        free_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        required_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    );
    Ok(DiskSpaceInfo {
        target_path: probe,
        free_bytes,
        total_bytes,
        required_bytes,
    })
}

fn nearest_existing_dir(path: &Path) -> Result<PathBuf> {
    let mut cur = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    while !cur.exists() {
        if !cur.pop() {
            bail!("无法定位可用磁盘卷：{}", path.display());
        }
    }
    if cur.is_file() {
        cur.pop();
    }
    Ok(cur)
}

#[cfg(windows)]
fn query_volume_space(dir: &Path) -> Result<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{Win32::Storage::FileSystem::GetDiskFreeSpaceExW, core::PCWSTR};

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free_avail = 0u64;
    let mut total_bytes = 0u64;
    let mut total_free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
    }
    .with_context(|| format!("GetDiskFreeSpaceExW 失败：{}", dir.display()))?;
    Ok((free_avail, total_bytes))
}

#[cfg(not(windows))]
fn query_volume_space(_dir: &Path) -> Result<(u64, u64)> {
    Ok((u64::MAX, u64::MAX))
}

/// Validates a download/mirror URL: must be HTTPS for non-loopback hosts,
/// HTTP allowed only on loopback (for local tests), and no embedded credentials.
pub fn validate_download_url(raw: &str, label: &str) -> Result<ureq::http::Uri> {
    let uri: ureq::http::Uri = raw
        .trim()
        .parse()
        .with_context(|| format!("{label}下载地址无效"))?;
    let scheme = uri.scheme_str().unwrap_or_default();
    ensure!(
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"),
        "{label}下载地址必须使用 HTTPS（或本机回环 HTTP）"
    );
    let host = uri
        .host()
        .with_context(|| format!("{label}下载地址缺少主机名"))?;
    ensure!(
        !uri.authority().is_some_and(|a| a.as_str().contains('@')),
        "{label}下载地址不得包含内嵌凭据"
    );
    ensure!(
        scheme.eq_ignore_ascii_case("https") || is_loopback(host),
        "非本机{label}下载地址必须使用 HTTPS"
    );
    Ok(uri)
}

/// Resolves download proxy from `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, or
/// Windows system proxy settings, honoring `NO_PROXY` and bypassing loopback.
pub(crate) fn resolve_download_proxy(uri: &ureq::http::Uri) -> Result<Option<ureq::Proxy>> {
    if uri.host().is_some_and(is_loopback)
        || ureq::Proxy::try_from_env().is_some_and(|p| p.is_no_proxy(uri))
    {
        return Ok(None);
    }
    let https = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"));
    let primary_key = if https { "HTTPS_PROXY" } else { "HTTP_PROXY" };
    let candidate = [primary_key, "ALL_PROXY"]
        .into_iter()
        .find_map(|k| env::var(k).ok().filter(|v| !v.trim().is_empty()));
    #[cfg(windows)]
    let candidate = candidate.or_else(|| {
        let (http_p, https_p) = parse_windows_proxy_server(&windows_proxy_server()?);
        if https { https_p } else { http_p }
    });
    let proxy = candidate
        .map(|val| ureq::Proxy::new(val.trim()))
        .transpose()
        .context("下载代理配置无效")?;
    if let Some(p) = &proxy {
        ensure!(
            matches!(
                p.protocol(),
                ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https
            ),
            "下载资产仅支持 HTTP(S) 代理（请检查 {primary_key} 或系统代理设置）"
        );
    }
    Ok(proxy)
}

/// Validates every entry line from `tar.exe -tf` and `tar.exe -tvf`.
/// Rejects absolute paths, drive letters, `..`, ADS (`:`), control chars,
/// symlinks (`l`), hardlinks (`h`), and special device entries (`c`/`b`/`p`).
pub fn validate_zip_entries(plain_listing: &str, verbose_listing: Option<&str>) -> Result<()> {
    for line in plain_listing.lines() {
        let entry = line.trim_end_matches(['\r', '\n']);
        if entry.is_empty() {
            continue;
        }
        validate_archive_entry_path(entry)?;
    }
    if let Some(verbose) = verbose_listing {
        for line in verbose.lines() {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                continue;
            }
            if let Some(first) = trimmed.chars().next() {
                ensure!(
                    matches!(first, '-' | 'd'),
                    "归档包含禁止的链接或特殊文件条目：{trimmed}"
                );
            }
            if trimmed.contains(" -> ") || trimmed.contains(" link to ") {
                bail!("归档包含符号链接或硬链接条目：{trimmed}");
            }
        }
    }
    Ok(())
}

fn validate_archive_entry_path(entry: &str) -> Result<()> {
    ensure!(
        !entry.chars().any(|c| c.is_control()),
        "归档条目包含非法控制字符"
    );
    ensure!(
        !entry.starts_with('/') && !entry.starts_with('\\'),
        "归档包含非法绝对路径：{entry}"
    );
    let bytes = entry.as_bytes();
    ensure!(
        !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'),
        "归档包含非法盘符路径：{entry}"
    );
    ensure!(
        !entry.contains(':'),
        "归档包含非法冒号/备用数据流路径：{entry}"
    );
    for part in entry.split(['/', '\\']) {
        ensure!(part != "..", "归档包含非法上级目录穿越路径：{entry}");
    }
    Ok(())
}

pub fn compute_file_sha256(path: &Path, cancel: Option<&CancelToken>) -> Result<(u64, String)> {
    check_not_reparse(path)?;
    let mut file =
        fs::File::open(path).with_context(|| format!("无法打开待校验文件：{}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        if let Some(c) = cancel {
            c.ensure_not_cancelled()?;
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

/// Downloads a URL to `dest` on the staging volume while computing SHA-256
/// incrementally and enforcing exact size ceiling + cancellation.
pub fn download_and_hash(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    label: &str,
    cancel: &CancelToken,
    on_progress: &impl Fn(InstallProgress),
) -> Result<(u64, String)> {
    let uri = validate_download_url(url, label)?;
    let proxy = resolve_download_proxy(&uri)?;
    let config = ureq::Agent::config_builder()
        .https_only(
            uri.scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https")),
        )
        .max_redirects(3)
        .proxy(proxy)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build();

    let mut resp = ureq::Agent::new_with_config(config)
        .get(uri)
        .call()
        .with_context(|| format!("下载{label}失败"))?;

    let content_len = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(expected) = content_len {
        ensure!(
            expected <= max_bytes,
            "{label}响应大小超出上限（{expected} > {max_bytes} 字节）"
        );
    }

    if let Some(parent) = dest.parent() {
        check_not_reparse(parent)?;
        fs::create_dir_all(parent)?;
    }
    check_not_reparse(dest)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("无法创建暂存文件：{}", dest.display()))?;

    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    let mut last_emit = Instant::now();

    loop {
        cancel.ensure_not_cancelled()?;
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("读取{label}下载流失败"))?;
        if n == 0 {
            break;
        }
        written = written
            .checked_add(n as u64)
            .filter(|&t| t <= max_bytes)
            .with_context(|| format!("{label}下载超出上限（{max_bytes} 字节）"))?;
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        if last_emit.elapsed() >= Duration::from_millis(250) {
            on_progress(InstallProgress {
                phase: InstallPhase::Downloading,
                message: format!("正在下载{label}…"),
                bytes_done: written,
                bytes_total: content_len,
            });
            last_emit = Instant::now();
        }
    }

    ensure!(written > 0, "{label}下载内容为空");
    if let Some(expected) = content_len {
        ensure!(
            written == expected,
            "{label}下载不完整（{written} / {expected} 字节）"
        );
    }
    out.sync_all()?;
    Ok((written, hex::encode(hasher.finalize())))
}

/// Copies a local file to `dest` on the staging volume while computing SHA-256.
pub fn copy_and_hash(
    src: &Path,
    dest: &Path,
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<(u64, String)> {
    check_not_reparse(src)?;
    let meta = fs::symlink_metadata(src)?;
    ensure!(meta.is_file(), "源路径不是常规文件：{}", src.display());
    ensure!(
        meta.len() > 0 && meta.len() <= max_bytes,
        "源文件大小无效（{} 字节）",
        meta.len()
    );
    if let Some(parent) = dest.parent() {
        check_not_reparse(parent)?;
        fs::create_dir_all(parent)?;
    }
    check_not_reparse(dest)?;
    let mut input = fs::File::open(src)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        cancel.ensure_not_cancelled()?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .filter(|&t| t <= max_bytes)
            .context("复制过程中超出允许的大小上限")?;
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    out.sync_all()?;
    Ok((total, hex::encode(hasher.finalize())))
}

/// RAII staging subdirectory strictly inside `<llm_root>/staging/`.
/// Automatically cleaned up on failure or drop (only removes files created for
/// this operation).
pub struct StagingDir(PathBuf);

impl StagingDir {
    pub fn create(paths: &LlmPaths, prefix: &str) -> Result<Self> {
        check_not_reparse(&paths.staging_dir)?;
        fs::create_dir_all(&paths.staging_dir)?;
        let id = hex::encode(&Vault::generate_key()[..8]);
        let dir = paths.staging_dir.join(format!("{prefix}-{id}"));
        fs::create_dir(&dir).with_context(|| format!("创建暂存目录失败：{}", dir.display()))?;
        Ok(Self(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn system_tar_exe() -> PathBuf {
    let root = env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let candidate = PathBuf::from(root).join("System32").join("tar.exe");
    if candidate.is_file() {
        candidate
    } else {
        PathBuf::from("tar.exe")
    }
}

/// Safely extracts a `.zip` archive using Windows `System32\tar.exe` after
/// verifying every archive entry via `-tf` and `-tvf`. Rejects symlinks and
/// reparse points both before and after extraction.
pub fn extract_zip_safe(archive: &Path, dest: &Path, label: &str) -> Result<()> {
    check_not_reparse(archive)?;
    check_not_reparse(dest)?;
    fs::create_dir_all(dest)?;

    let tar = system_tar_exe();
    let mut list_cmd = Command::new(&tar);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        list_cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    let list_out = list_cmd
        .stdin(Stdio::null())
        .arg("-tf")
        .arg(archive)
        .output()
        .with_context(|| format!("无法启动 tar.exe 列出{label}"))?;
    ensure!(
        list_out.status.success(),
        "tar.exe 列出{label}失败（{}）：{}",
        list_out.status,
        String::from_utf8_lossy(&list_out.stderr).trim()
    );

    let mut verbose_cmd = Command::new(&tar);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        verbose_cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    let verbose_out = verbose_cmd
        .stdin(Stdio::null())
        .arg("-tvf")
        .arg(archive)
        .output()
        .with_context(|| format!("无法启动 tar.exe 检查{label}属性"))?;
    ensure!(
        verbose_out.status.success(),
        "tar.exe 检查{label}属性失败（{}）：{}",
        verbose_out.status,
        String::from_utf8_lossy(&verbose_out.stderr).trim()
    );

    validate_zip_entries(
        &String::from_utf8_lossy(&list_out.stdout),
        Some(&String::from_utf8_lossy(&verbose_out.stdout)),
    )?;

    let mut extract_cmd = Command::new(&tar);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        extract_cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    let ext_out = extract_cmd
        .stdin(Stdio::null())
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .output()
        .with_context(|| format!("无法启动 tar.exe 解压{label}"))?;
    ensure!(
        ext_out.status.success(),
        "tar.exe 解压{label}失败（{}）：{}",
        ext_out.status,
        String::from_utf8_lossy(&ext_out.stderr).trim()
    );

    // Post-extraction check: confirm zero reparse points or symlinks exist.
    verify_no_reparse_recursive(dest)?;
    Ok(())
}

fn verify_no_reparse_recursive(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        !is_reparse_or_symlink(&meta),
        "解压目录包含重解析点：{}",
        dir.display()
    );
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let em = fs::symlink_metadata(&p)?;
        ensure!(
            !is_reparse_or_symlink(&em),
            "解压产物包含链接或重解析点：{}",
            p.display()
        );
        if em.is_dir() {
            verify_no_reparse_recursive(&p)?;
        }
    }
    Ok(())
}

fn collect_regular_files_flat(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        !is_reparse_or_symlink(&meta) && meta.is_dir(),
        "目录异常：{}",
        dir.display()
    );
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let em = fs::symlink_metadata(&p)?;
        ensure!(!is_reparse_or_symlink(&em), "拒绝链接文件：{}", p.display());
        if em.is_dir() {
            collect_regular_files_flat(&p, out)?;
        } else if em.is_file() {
            out.push(p);
        }
    }
    Ok(())
}

fn resolve_runtime_archive_url(
    archive: &RuntimeArchive,
    override_url: Option<&str>,
    mirror_url: Option<&str>,
) -> String {
    if let Some(ov) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return ov.to_owned();
    }
    if let Some(mirror) = mirror_url.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("{}/{}", mirror.trim_end_matches('/'), archive.filename);
    }
    archive.url.to_owned()
}

/// Downloads/stages, SHA-256 verifies, safely extracts, and atomically places
/// the requested `llama.cpp` runtime backend on the target volume.
pub fn install_runtime(
    paths: &LlmPaths,
    backend: BackendKind,
    opts: &InstallOptions,
    on_progress: &impl Fn(InstallProgress),
) -> Result<PathBuf> {
    paths.ensure_layout()?;
    let manifest: &RuntimeManifest = runtime_manifest(backend);
    let target_dir = paths.runtime_dir(manifest.build_tag, backend);
    let target_exe = target_dir.join(manifest.required_exe);

    if is_runtime_installed(paths, manifest.build_tag, backend) {
        return Ok(target_exe);
    }

    on_progress(InstallProgress {
        phase: InstallPhase::Detecting,
        message: format!("检查 {} 磁盘空间…", backend.display_name()),
        bytes_done: 0,
        bytes_total: None,
    });
    check_disk_space(&paths.llm_root, manifest.estimated_peak_bytes())?;

    let staging = StagingDir::create(paths, "runtime")?;
    let merged_dir = staging.path().join("merged");
    fs::create_dir_all(&merged_dir)?;

    let env_override = env::var(ENV_RUNTIME_URL)
        .ok()
        .filter(|v| !v.trim().is_empty());
    let main_override = opts.runtime_override.as_deref().or(env_override.as_deref());

    // Stage and verify main archive (and companion CUDA RT archive if required).
    stage_and_extract_archive(
        &manifest.main_archive,
        main_override,
        opts.mirror_url.as_deref(),
        staging.path(),
        &merged_dir,
        "llama.cpp 运行时",
        &opts.cancel,
        on_progress,
    )?;

    if let Some(companion) = &manifest.companion_archive {
        // When a local override directory isn't used, download/verify the companion CUDA RT zip.
        let companion_override = main_override.and_then(|ov| {
            let p = Path::new(ov);
            if p.is_dir() {
                let candidate = p.join(companion.filename);
                candidate.is_file().then(|| candidate.display().to_string())
            } else {
                None
            }
        });
        stage_and_extract_archive(
            companion,
            companion_override.as_deref(),
            opts.mirror_url.as_deref(),
            staging.path(),
            &merged_dir,
            "CUDA 运行时依赖库",
            &opts.cancel,
            on_progress,
        )?;
    }

    // Flatten executable & DLLs into final staged runtime dir on the same volume.
    let mut extracted_files = Vec::new();
    collect_regular_files_flat(&merged_dir, &mut extracted_files)?;
    let has_exe = extracted_files.iter().any(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(manifest.required_exe))
    });
    ensure!(
        has_exe,
        "运行时归档缺少必要可执行文件：{}",
        manifest.required_exe
    );

    let place_stage = staging.path().join("place");
    fs::create_dir_all(&place_stage)?;
    for file in extracted_files {
        let name = file.file_name().context("文件名无效")?;
        let keep = file.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("exe")
                || ext.eq_ignore_ascii_case("dll")
                || ext.eq_ignore_ascii_case("txt")
        });
        if keep {
            fs::rename(&file, place_stage.join(name))?;
        }
    }

    on_progress(InstallProgress {
        phase: InstallPhase::Placing,
        message: "正在就位运行时文件…".into(),
        bytes_done: manifest.total_download_bytes(),
        bytes_total: Some(manifest.total_download_bytes()),
    });

    if let Some(parent) = target_dir.parent() {
        check_not_reparse(parent)?;
        fs::create_dir_all(parent)?;
    }
    atomic_replace_dir(&place_stage, &target_dir)?;

    let installed_manifest = InstalledAssetManifest {
        kind: "runtime".into(),
        id: format!("llama.cpp-{}-{}", manifest.build_tag, backend.as_str()),
        version: manifest.version.into(),
        backend: Some(backend.as_str().into()),
        source: manifest.main_archive.url.into(),
        filename: manifest.required_exe.into(),
        size_bytes: manifest.total_download_bytes(),
        sha256: manifest.main_archive.sha256.into(),
        license: Some(manifest.license.into()),
        custom_source: main_override.is_some(),
        installed_at_ms: unix_time_ms(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&installed_manifest)?;
    atomic_write(
        &paths.runtime_manifest_path(manifest.build_tag, backend),
        &manifest_bytes,
        true,
    )?;

    on_progress(InstallProgress {
        phase: InstallPhase::Ready,
        message: format!("{} 运行时已就绪", backend.display_name()),
        bytes_done: manifest.total_download_bytes(),
        bytes_total: Some(manifest.total_download_bytes()),
    });
    Ok(target_dir.join(manifest.required_exe))
}

#[allow(clippy::too_many_arguments)]
fn stage_and_extract_archive(
    archive: &RuntimeArchive,
    override_src: Option<&str>,
    mirror_url: Option<&str>,
    staging_root: &Path,
    extract_dest: &Path,
    label: &str,
    cancel: &CancelToken,
    on_progress: &impl Fn(InstallProgress),
) -> Result<()> {
    cancel.ensure_not_cancelled()?;
    let staged_zip = staging_root.join(archive.filename);

    let (size, sha256) = if let Some(ov) = override_src.map(str::trim).filter(|s| !s.is_empty()) {
        if ov.starts_with("http://") || ov.starts_with("https://") {
            download_and_hash(
                ov,
                &staged_zip,
                archive.size_bytes + 16 * 1024 * 1024,
                label,
                cancel,
                on_progress,
            )?
        } else {
            let p = Path::new(ov);
            let src_file = if p.is_dir() {
                p.join(archive.filename)
            } else {
                p.to_path_buf()
            };
            copy_and_hash(
                &src_file,
                &staged_zip,
                archive.size_bytes + 16 * 1024 * 1024,
                cancel,
            )?
        }
    } else {
        let url = resolve_runtime_archive_url(archive, None, mirror_url);
        download_and_hash(
            &url,
            &staged_zip,
            archive.size_bytes,
            label,
            cancel,
            on_progress,
        )?
    };

    on_progress(InstallProgress {
        phase: InstallPhase::Verifying,
        message: format!("校验 {label} SHA-256…"),
        bytes_done: size,
        bytes_total: Some(archive.size_bytes),
    });

    ensure!(
        size == archive.size_bytes,
        "{label}字节数不匹配：期望 {}，实际 {size}",
        archive.size_bytes
    );
    ensure!(
        sha256.eq_ignore_ascii_case(archive.sha256),
        "{label} SHA-256 校验失败：期望 {}，实际 {sha256}",
        archive.sha256
    );

    on_progress(InstallProgress {
        phase: InstallPhase::Extracting,
        message: format!("正在安全解压{label}…"),
        bytes_done: size,
        bytes_total: Some(size),
    });

    extract_zip_safe(&staged_zip, extract_dest, label)?;
    let _ = fs::remove_file(&staged_zip);
    Ok(())
}

/// Replaces `dest_dir` with `staged_dir` on the same volume atomically (moving
/// any old directory aside until the rename succeeds).
fn atomic_replace_dir(staged_dir: &Path, dest_dir: &Path) -> Result<()> {
    check_not_reparse(dest_dir)?;
    let backup = if dest_dir.exists() {
        let parent = dest_dir.parent().context("目标目录缺少父目录")?;
        let bak = parent.join(format!(".bak-{}", hex::encode(&Vault::generate_key()[..6])));
        fs::rename(dest_dir, &bak)
            .with_context(|| format!("备份旧运行时目录失败：{}", dest_dir.display()))?;
        Some(bak)
    } else {
        None
    };

    match fs::rename(staged_dir, dest_dir) {
        Ok(()) => {
            if let Some(bak) = backup {
                let _ = fs::remove_dir_all(bak);
            }
            Ok(())
        }
        Err(err) => {
            if let Some(bak) = backup {
                let _ = fs::rename(bak, dest_dir);
            }
            Err(err).with_context(|| format!("原子就位目录失败：{}", dest_dir.display()))
        }
    }
}

pub fn is_runtime_installed(paths: &LlmPaths, build_tag: &str, backend: BackendKind) -> bool {
    let exe = paths.runtime_exe(build_tag, backend);
    match fs::symlink_metadata(&exe) {
        Ok(m) => !is_reparse_or_symlink(&m) && m.is_file() && m.len() > 0,
        Err(_) => false,
    }
}

pub fn installed_runtime_exe(paths: &LlmPaths, backend: BackendKind) -> Option<PathBuf> {
    if is_runtime_installed(paths, LLAMA_CPP_BUILD_TAG, backend) {
        Some(paths.runtime_exe(LLAMA_CPP_BUILD_TAG, backend))
    } else {
        None
    }
}

/// Downloads/stages, verifies SHA-256 + GGUF binary metadata, and atomically
/// places a preset text-only GGUF model into `<llm_root>/models/`.
pub fn install_preset_model(
    paths: &LlmPaths,
    preset_id: &str,
    opts: &InstallOptions,
    on_progress: &impl Fn(InstallProgress),
) -> Result<PathBuf> {
    paths.ensure_layout()?;
    let manifest: &ModelManifest =
        model_manifest(preset_id).with_context(|| format!("未知的模型预设：{preset_id}"))?;
    let dest = paths.model_path(manifest.local_filename);
    if is_model_file_valid(&dest, manifest.quantization) {
        return Ok(dest);
    }

    on_progress(InstallProgress {
        phase: InstallPhase::Detecting,
        message: format!("检查模型 {} 所需磁盘空间…", manifest.display_name),
        bytes_done: 0,
        bytes_total: None,
    });
    check_disk_space(&paths.llm_root, manifest.estimated_peak_bytes())?;

    let staging = StagingDir::create(paths, "model")?;
    let staged_file = staging.path().join(manifest.local_filename);
    let env_override = env::var(ENV_MODEL_URL)
        .ok()
        .filter(|v| !v.trim().is_empty());
    let override_src = opts.model_override.as_deref().or(env_override.as_deref());

    let (size, sha256, source_str, is_custom) =
        if let Some(ov) = override_src.map(str::trim).filter(|s| !s.is_empty()) {
            if ov.starts_with("http://") || ov.starts_with("https://") {
                let (sz, hash) = download_and_hash(
                    ov,
                    &staged_file,
                    manifest.max_known_size_bytes() + 64 * 1024 * 1024,
                    manifest.display_name,
                    &opts.cancel,
                    on_progress,
                )?;
                (sz, hash, ov.to_owned(), true)
            } else {
                let src = Path::new(ov);
                let (sz, hash) = copy_and_hash(
                    src,
                    &staged_file,
                    manifest.max_known_size_bytes() + 64 * 1024 * 1024,
                    &opts.cancel,
                )?;
                (sz, hash, src.display().to_string(), true)
            }
        } else {
            let url = if let Some(mirror) = opts
                .mirror_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                format!(
                    "{}/{}",
                    mirror.trim_end_matches('/'),
                    manifest.local_filename
                )
            } else {
                manifest.primary_url.to_owned()
            };
            let (sz, hash) = download_and_hash(
                &url,
                &staged_file,
                manifest.primary_size_bytes,
                manifest.display_name,
                &opts.cancel,
                on_progress,
            )?;
            (sz, hash, url, false)
        };

    on_progress(InstallProgress {
        phase: InstallPhase::Verifying,
        message: "校验模型 SHA-256 与 GGUF 元数据…".into(),
        bytes_done: size,
        bytes_total: Some(size),
    });

    ensure!(
        manifest.matches_sha256(&sha256),
        "模型 SHA-256 与预设 {} 不匹配：实际 {sha256}",
        manifest.id
    );
    if let Some(expected_sz) = manifest.expected_size_for_sha256(&sha256) {
        ensure!(
            size == expected_sz,
            "模型字节数不匹配：期望 {expected_sz}，实际 {size}"
        );
    }

    validate_qwen35_text_gguf(&staged_file, manifest.quantization)?;

    on_progress(InstallProgress {
        phase: InstallPhase::Placing,
        message: "原子就位模型文件…".into(),
        bytes_done: size,
        bytes_total: Some(size),
    });
    check_not_reparse(&dest)?;
    fs::rename(&staged_file, &dest)
        .with_context(|| format!("移动模型至目标目录失败：{}", dest.display()))?;

    let installed_manifest = InstalledAssetManifest {
        kind: "model".into(),
        id: manifest.id.into(),
        version: manifest.quantization.into(),
        backend: None,
        source: source_str,
        filename: manifest.local_filename.into(),
        size_bytes: size,
        sha256,
        license: Some(manifest.license.into()),
        custom_source: is_custom,
        installed_at_ms: unix_time_ms(),
    };
    atomic_write(
        &paths.model_manifest_path(manifest.local_filename),
        &serde_json::to_vec_pretty(&installed_manifest)?,
        true,
    )?;

    on_progress(InstallProgress {
        phase: InstallPhase::Ready,
        message: format!("模型 {} 已就绪", manifest.display_name),
        bytes_done: size,
        bytes_total: Some(size),
    });
    Ok(dest)
}

/// Imports a local GGUF file offline into `<llm_root>/models/`, refusing
/// symlinks/reparse points and `mmproj`/`clip` files, verifying GGUF metadata,
/// and recording whether the digest matches a pinned preset or is custom.
pub fn import_local_model(
    paths: &LlmPaths,
    source_file: &Path,
    expected_quant: &str,
    cancel: &CancelToken,
) -> Result<(PathBuf, InstalledAssetManifest)> {
    paths.ensure_layout()?;
    check_not_reparse(source_file)?;
    let src_meta = fs::symlink_metadata(source_file)?;
    ensure!(
        src_meta.is_file(),
        "本地模型源必须是常规文件：{}",
        source_file.display()
    );
    check_disk_space(
        &paths.llm_root,
        src_meta.len().saturating_add(128 * 1024 * 1024),
    )?;

    // Quick pre-validation before copying gigabytes of data.
    validate_qwen35_text_gguf(source_file, expected_quant)?;

    let staging = StagingDir::create(paths, "import")?;
    let temp_name = source_file
        .file_name()
        .and_then(|n| n.to_str())
        .context("模型文件名无效")?;
    let staged_file = staging.path().join(temp_name);
    let (size, sha256) = copy_and_hash(source_file, &staged_file, 64 * 1024 * 1024 * 1024, cancel)?;
    validate_qwen35_text_gguf(&staged_file, expected_quant)?;

    let matched = find_preset_by_sha256(&sha256);
    let final_filename = matched
        .map(|m| m.local_filename.to_owned())
        .unwrap_or_else(|| sanitize_model_filename(temp_name));
    let dest = paths.model_path(&final_filename);
    check_not_reparse(&dest)?;
    fs::rename(&staged_file, &dest)?;

    let manifest = InstalledAssetManifest {
        kind: "model".into(),
        id: matched.map_or("custom-qwen35".into(), |m| m.id.into()),
        version: expected_quant.into(),
        backend: None,
        source: source_file.display().to_string(),
        filename: final_filename.clone(),
        size_bytes: size,
        sha256,
        license: matched.map(|m| m.license.into()),
        custom_source: matched.is_none(),
        installed_at_ms: unix_time_ms(),
    };
    atomic_write(
        &paths.model_manifest_path(&final_filename),
        &serde_json::to_vec_pretty(&manifest)?,
        true,
    )?;
    Ok((dest, manifest))
}

fn sanitize_model_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.to_ascii_lowercase().ends_with(".gguf") {
        cleaned
    } else {
        format!("{cleaned}.gguf")
    }
}

pub fn is_model_file_valid(path: &Path, expected_quant: &str) -> bool {
    match fs::symlink_metadata(path) {
        Ok(m) if !is_reparse_or_symlink(&m) && m.is_file() && m.len() > 0 => {
            validate_qwen35_text_gguf(path, expected_quant).is_ok()
        }
        _ => false,
    }
}

/// Guarded removal of a managed model file strictly inside `<llm_root>/models/`.
/// Refuses traversal, symlinks/reparse points, arbitrary external paths, and
/// blocks removal while `active_model_filename` reports the model is in use.
pub fn remove_model(
    paths: &LlmPaths,
    model_filename: &str,
    active_model_filename: Option<&str>,
) -> Result<()> {
    ensure!(!model_filename.trim().is_empty(), "模型文件名不能为空");
    let mut comps = Path::new(model_filename).components();
    ensure!(
        matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none(),
        "拒绝删除非受管模型路径：{model_filename}"
    );
    ensure!(
        !model_filename.contains(['/', '\\', ':']),
        "模型文件名包含非法路径字符：{model_filename}"
    );

    if let Some(active) = active_model_filename {
        ensure!(
            !active.eq_ignore_ascii_case(model_filename),
            "模型 {model_filename} 正在使用中，请先释放内存或切换引擎后再删除"
        );
    }

    check_not_reparse(&paths.models_dir)?;
    let target = paths.models_dir.join(model_filename);
    check_not_reparse(&target)?;
    let meta = fs::symlink_metadata(&target)
        .with_context(|| format!("受管模型文件不存在：{model_filename}"))?;
    ensure!(meta.is_file(), "目标不是常规模型文件：{model_filename}");

    let canon_dir = fs::canonicalize(&paths.models_dir)?;
    let canon_target = fs::canonicalize(&target)?;
    ensure!(
        canon_target.parent() == Some(canon_dir.as_path()),
        "拒绝删除受管模型目录之外的文件：{}",
        canon_target.display()
    );

    fs::remove_file(&canon_target)
        .with_context(|| format!("删除模型文件失败：{model_filename}"))?;

    let manifest_path = paths.model_manifest_path(model_filename);
    if fs::symlink_metadata(&manifest_path).is_ok_and(|m| !is_reparse_or_symlink(&m) && m.is_file())
    {
        let _ = fs::remove_file(manifest_path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "typeriary-{prefix}-{}",
            hex::encode(&Vault::generate_key()[..8])
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rejects_unsafe_zip_entries() {
        assert!(
            validate_zip_entries(
                "llama-server.exe\nggml.dll\n",
                Some("-rw-r--r-- 0 0 10 llama-server.exe\n")
            )
            .is_ok()
        );
        assert!(validate_zip_entries("/etc/passwd\n", None).is_err());
        assert!(validate_zip_entries("\\windows\\system32\\cmd.exe\n", None).is_err());
        assert!(validate_zip_entries("C:\\evil.dll\n", None).is_err());
        assert!(validate_zip_entries("sub/../../escape.dll\n", None).is_err());
        assert!(validate_zip_entries("file.exe:stream\n", None).is_err());
        assert!(
            validate_zip_entries("link.exe\n", Some("lrwxrwxrwx 0 0 0 link.exe -> /bin/sh\n"))
                .is_err()
        );
        assert!(
            validate_zip_entries("h.exe\n", Some("hrw-r--r-- 0 0 0 h.exe link to real.exe\n"))
                .is_err()
        );
    }

    #[test]
    fn url_validation_enforces_https_except_loopback() {
        assert!(
            validate_download_url(
                "https://github.com/ggml-org/llama.cpp/releases/download/b13368/a.zip",
                "测试"
            )
            .is_ok()
        );
        assert!(validate_download_url("http://127.0.0.1:8080/a.zip", "测试").is_ok());
        assert!(validate_download_url("http://example.com/a.zip", "测试").is_err());
        assert!(validate_download_url("https://user:pass@github.com/a.zip", "测试").is_err());
        assert!(validate_download_url("file:///c:/a.zip", "测试").is_err());
    }

    #[test]
    fn disk_space_check_succeeds_for_small_and_fails_for_absurd() {
        let dir = temp_test_dir("space");
        let info = check_disk_space(&dir, 1024).unwrap();
        assert!(info.free_bytes >= 1024);
        assert!(check_disk_space(&dir, u64::MAX).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_model_guards_traversal_and_active_model() {
        let root = temp_test_dir("rm");
        let paths = LlmPaths::new(&root, None);
        paths.ensure_layout().unwrap();
        let file = paths.model_path("qwen3.5-4b-q4_k_m.gguf");
        fs::write(&file, b"dummy").unwrap();
        fs::write(paths.model_manifest_path("qwen3.5-4b-q4_k_m.gguf"), b"{}").unwrap();

        assert!(remove_model(&paths, "../escape.gguf", None).is_err());
        assert!(remove_model(&paths, r"sub\model.gguf", None).is_err());
        assert!(
            remove_model(
                &paths,
                "qwen3.5-4b-q4_k_m.gguf",
                Some("qwen3.5-4b-q4_k_m.gguf")
            )
            .is_err()
        );
        assert!(file.exists());

        remove_model(&paths, "qwen3.5-4b-q4_k_m.gguf", None).unwrap();
        assert!(!file.exists());
        assert!(!paths.model_manifest_path("qwen3.5-4b-q4_k_m.gguf").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
