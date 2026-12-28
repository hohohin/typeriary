//! GitHub Release auto-updater with supply-chain verification.
//!
//! Checks `hohohin/typeriary` GitHub Releases (ETag `304` + `302 /releases/latest`
//! rate-limit fallback), streams `Typeriary-Setup-<version>-x64.exe` into
//! `<data_dir>/updates/`, verifies SHA-256 against `SHA256SUMS.txt` on download
//! and again right before launching the silent installer, and **never** installs
//! automatically until the user explicitly triggers installation.

use std::{
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::UpdateConfig,
    keystore::atomic_write,
    local_llm::install::{CancelToken, check_not_reparse},
    net_util::{is_loopback, parse_windows_proxy_server, windows_proxy_server},
};

pub const GITHUB_REPO: &str = "hohohin/typeriary";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const UPDATES_DIR_NAME: &str = "updates";
const STATE_FILE_NAME: &str = "state.json";
const SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
const MAX_REDIRECTS: usize = 5;
const MAX_SUMS_BYTES: usize = 64 * 1024;
const MAX_RELEASE_JSON_BYTES: usize = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 256 * 1024 * 1024;
const MAX_NOTES_BYTES: usize = 16 * 1024;
const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT_CHECK: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT_DOWNLOAD: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    /// Parses stable `vX.Y.Z` / `X.Y.Z` tags; rejects prerelease (`-`) and build (`+`) tags.
    pub fn parse_stable(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        if stripped.contains('-') || stripped.contains('+') {
            return None;
        }
        let mut parts = stripped.split('.');
        let major = parse_numeric_part(parts.next()?)?;
        let minor = parse_numeric_part(parts.next()?)?;
        let patch = parse_numeric_part(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    pub fn format_bare(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }

    pub fn format_tag(self) -> String {
        format!("v{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_numeric_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

pub fn installer_asset_name(version: &str) -> String {
    let bare = version
        .trim()
        .strip_prefix('v')
        .or_else(|| version.trim().strip_prefix('V'))
        .unwrap_or(version.trim());
    format!("Typeriary-Setup-{bare}-x64.exe")
}

#[derive(Clone, Debug)]
pub struct UpdateSourceConfig {
    pub repo: String,
    pub api_latest_url: String,
    pub web_latest_url: String,
    pub download_prefix: String,
    pub release_page_prefix: String,
    pub allowed_hosts: Vec<String>,
    pub require_https: bool,
}

impl UpdateSourceConfig {
    pub fn github_official() -> Self {
        Self {
            repo: GITHUB_REPO.to_owned(),
            api_latest_url: format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest"),
            web_latest_url: format!("https://github.com/{GITHUB_REPO}/releases/latest"),
            download_prefix: format!("https://github.com/{GITHUB_REPO}/releases/download/"),
            release_page_prefix: format!("https://github.com/{GITHUB_REPO}/releases/tag/"),
            allowed_hosts: vec![
                "api.github.com".to_owned(),
                "github.com".to_owned(),
                "objects.githubusercontent.com".to_owned(),
                "release-assets.githubusercontent.com".to_owned(),
            ],
            require_https: true,
        }
    }

    #[cfg(test)]
    pub fn for_test(base_url: &str) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            repo: GITHUB_REPO.to_owned(),
            api_latest_url: format!("{base}/api/releases/latest"),
            web_latest_url: format!("{base}/releases/latest"),
            download_prefix: format!("{base}/releases/download/"),
            release_page_prefix: format!("{base}/releases/tag/"),
            allowed_hosts: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
            require_https: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Verifying,
    ReadyToInstall,
    Installing,
    Failed,
}

impl UpdatePhase {
    fn is_busy(self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading | Self::Verifying | Self::Installing
        )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub source: &'static str,
    pub repo: String,
    pub release_page_url: String,
    pub phase: UpdatePhase,
    pub has_update: bool,
    pub ready_to_install: bool,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub published_at: Option<String>,
    pub release_notes: Option<String>,
    pub latest_url: Option<String>,
    pub installer_name: Option<String>,
    pub installer_size_bytes: Option<u64>,
    pub expected_sha256: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub last_checked_at_ms: Option<u64>,
    pub error: Option<String>,
    pub auto_check: bool,
    pub auto_download: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedReleaseInfo {
    version: String,
    tag: String,
    published_at: Option<String>,
    release_notes: Option<String>,
    html_url: String,
    installer_name: String,
    installer_url: String,
    installer_size_bytes: Option<u64>,
    sums_url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedUpdateState {
    etag: Option<String>,
    last_checked_at_ms: Option<u64>,
    latest: Option<CachedReleaseInfo>,
    staged_version: Option<String>,
    staged_filename: Option<String>,
    staged_sha256: Option<String>,
}

#[derive(Clone, Debug)]
struct UpdateRuntimeState {
    phase: UpdatePhase,
    persisted: PersistedUpdateState,
    bytes_done: u64,
    bytes_total: Option<u64>,
    error: Option<String>,
    active_cancel: Option<CancelToken>,
}

impl UpdateRuntimeState {
    fn is_newer_than_current(&self, version: &str) -> bool {
        let Some(current) = SemVer::parse_stable(CURRENT_VERSION) else {
            return false;
        };
        SemVer::parse_stable(version).is_some_and(|v| v > current)
    }

    fn snapshot(&self, repo: &str, cfg: &UpdateConfig) -> UpdateStatus {
        let latest = self.persisted.latest.as_ref();
        let has_update = latest.is_some_and(|r| self.is_newer_than_current(&r.version));
        let ready_to_install = self.phase == UpdatePhase::ReadyToInstall && has_update;
        let expected_sha256 = if has_update
            && latest.is_some_and(|r| self.persisted.staged_version.as_deref() == Some(&r.version))
        {
            self.persisted.staged_sha256.clone()
        } else {
            None
        };
        UpdateStatus {
            current_version: CURRENT_VERSION.to_owned(),
            source: "github_release",
            repo: repo.to_owned(),
            release_page_url: format!("https://github.com/{repo}/releases"),
            phase: self.phase,
            has_update,
            ready_to_install,
            latest_version: latest.map(|r| r.version.clone()),
            latest_tag: latest.map(|r| r.tag.clone()),
            published_at: latest.and_then(|r| r.published_at.clone()),
            release_notes: latest.and_then(|r| r.release_notes.clone()),
            latest_url: latest.map(|r| r.html_url.clone()),
            installer_name: latest.map(|r| r.installer_name.clone()),
            installer_size_bytes: latest.and_then(|r| r.installer_size_bytes),
            expected_sha256,
            bytes_done: self.bytes_done,
            bytes_total: self.bytes_total,
            last_checked_at_ms: self.persisted.last_checked_at_ms,
            error: self.error.clone(),
            auto_check: cfg.auto_check,
            auto_download: cfg.auto_download,
        }
    }
}

pub struct AppUpdateManager {
    updates_dir: PathBuf,
    source: UpdateSourceConfig,
    state: Arc<Mutex<UpdateRuntimeState>>,
}

impl AppUpdateManager {
    pub fn new(data_dir: PathBuf, source: UpdateSourceConfig) -> Self {
        let updates_dir = data_dir.join(UPDATES_DIR_NAME);
        sweep_obsolete_files(&updates_dir);
        let mut persisted = load_persisted_state(&updates_dir);
        let mut phase = UpdatePhase::Idle;
        let mut bytes_done = 0u64;
        let mut bytes_total = None;

        if let Some(current) = SemVer::parse_stable(CURRENT_VERSION) {
            if let (Some(staged_ver), Some(staged_file), Some(staged_sha)) = (
                persisted.staged_version.clone(),
                persisted.staged_filename.clone(),
                persisted.staged_sha256.clone(),
            ) {
                let candidate = updates_dir.join(&staged_file);
                let is_newer = SemVer::parse_stable(&staged_ver).is_some_and(|v| v > current);
                if is_newer
                    && is_safe_filename(&staged_file)
                    && check_not_reparse(&candidate).is_ok()
                    && candidate.is_file()
                    && compute_file_sha256(&candidate)
                        .ok()
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(&staged_sha))
                {
                    phase = UpdatePhase::ReadyToInstall;
                    let size = fs::metadata(&candidate).ok().map(|m| m.len()).unwrap_or(0);
                    bytes_done = size;
                    bytes_total = Some(size);
                } else {
                    if !is_newer && is_safe_filename(&staged_file) {
                        let _ = fs::remove_file(&candidate);
                    }
                    persisted.staged_version = None;
                    persisted.staged_filename = None;
                    persisted.staged_sha256 = None;
                    let _ = save_persisted_state(&updates_dir, &persisted);
                }
            }
            if phase == UpdatePhase::Idle
                && let Some(latest) = &persisted.latest
                && let Some(latest_ver) = SemVer::parse_stable(&latest.version)
            {
                phase = if latest_ver > current {
                    UpdatePhase::Available
                } else {
                    UpdatePhase::UpToDate
                };
            }
        }

        Self {
            updates_dir,
            source,
            state: Arc::new(Mutex::new(UpdateRuntimeState {
                phase,
                persisted,
                bytes_done,
                bytes_total,
                error: None,
                active_cancel: None,
            })),
        }
    }

    pub fn updates_dir(&self) -> &Path {
        &self.updates_dir
    }

    pub fn status_snapshot(&self, cfg: &UpdateConfig) -> UpdateStatus {
        self.state.lock().unwrap().snapshot(&self.source.repo, cfg)
    }

    pub fn start_check(&self, auto_download: bool, cfg: &UpdateConfig) -> UpdateStatus {
        let etag = {
            let mut guard = self.state.lock().unwrap();
            if guard.phase.is_busy() {
                return guard.snapshot(&self.source.repo, cfg);
            }
            guard.phase = UpdatePhase::Checking;
            guard.error = None;
            guard.persisted.etag.clone()
        };

        let updates_dir = self.updates_dir.clone();
        let source = self.source.clone();
        let state = Arc::clone(&self.state);
        let snap = self.state.lock().unwrap().snapshot(&self.source.repo, cfg);

        let _ = thread::Builder::new()
            .name("AppUpdateCheck".into())
            .spawn(move || {
                run_check_worker(updates_dir, source, state, etag, auto_download);
            });

        snap
    }

    pub fn start_download(&self, cfg: &UpdateConfig) -> Result<UpdateStatus> {
        let (release, cancel) = {
            let mut guard = self.state.lock().unwrap();
            if guard.phase.is_busy() {
                return Ok(guard.snapshot(&self.source.repo, cfg));
            }
            if guard.phase == UpdatePhase::ReadyToInstall {
                return Ok(guard.snapshot(&self.source.repo, cfg));
            }
            let release = guard
                .persisted
                .latest
                .clone()
                .filter(|r| guard.is_newer_than_current(&r.version))
                .ok_or_else(|| anyhow!("当前没有可下载的新版本"))?;
            let cancel = CancelToken::new();
            guard.phase = UpdatePhase::Downloading;
            guard.bytes_done = 0;
            guard.bytes_total = release.installer_size_bytes;
            guard.error = None;
            guard.active_cancel = Some(cancel.clone());
            (release, cancel)
        };

        let updates_dir = self.updates_dir.clone();
        let source = self.source.clone();
        let state = Arc::clone(&self.state);
        let snap = self.state.lock().unwrap().snapshot(&self.source.repo, cfg);

        thread::Builder::new()
            .name("AppUpdateDownload".into())
            .spawn(move || {
                run_download_worker(updates_dir, source, state, release, cancel);
            })
            .context("无法启动更新下载线程")?;

        Ok(snap)
    }

    pub fn cancel_download(&self, cfg: &UpdateConfig) -> UpdateStatus {
        let mut guard = self.state.lock().unwrap();
        if let Some(cancel) = guard.active_cancel.take() {
            cancel.cancel();
        }
        if matches!(guard.phase, UpdatePhase::Downloading) {
            let has_newer = guard
                .persisted
                .latest
                .as_ref()
                .is_some_and(|r| guard.is_newer_than_current(&r.version));
            guard.phase = if has_newer {
                UpdatePhase::Available
            } else {
                UpdatePhase::Idle
            };
            guard.bytes_done = 0;
            guard.error = None;
        }
        guard.snapshot(&self.source.repo, cfg)
    }

    /// Re-verifies the staged installer SHA-256 on disk, marks phase as `Installing`,
    /// and spawns the Inno Setup installer detached with `/AUTORELAUNCH=1`.
    pub fn prepare_and_spawn_installer(&self) -> Result<String> {
        let (version, filename, expected_sha) = {
            let guard = self.state.lock().unwrap();
            ensure!(
                guard.phase == UpdatePhase::ReadyToInstall,
                "安装包尚未下载校验就绪"
            );
            let version = guard
                .persisted
                .staged_version
                .clone()
                .ok_or_else(|| anyhow!("缺少待安装版本号"))?;
            let filename = guard
                .persisted
                .staged_filename
                .clone()
                .ok_or_else(|| anyhow!("缺少待安装文件名"))?;
            let sha = guard
                .persisted
                .staged_sha256
                .clone()
                .ok_or_else(|| anyhow!("缺少待安装校验值"))?;
            ensure!(
                guard.is_newer_than_current(&version),
                "待安装版本不高于当前版本"
            );
            (version, filename, sha)
        };

        ensure!(is_safe_filename(&filename), "安装包文件名非法");
        check_not_reparse(&self.updates_dir)?;
        let staged_path = self.updates_dir.join(&filename);
        check_not_reparse(&staged_path)?;
        ensure!(staged_path.is_file(), "未找到已下载的安装包文件");

        let actual_sha = compute_file_sha256(&staged_path).context("重新校验安装包哈希失败")?;
        if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
            let _ = fs::remove_file(&staged_path);
            let mut guard = self.state.lock().unwrap();
            guard.persisted.staged_version = None;
            guard.persisted.staged_filename = None;
            guard.persisted.staged_sha256 = None;
            guard.phase = UpdatePhase::Failed;
            guard.error = Some("安装包校验失败，已自动移除，请重新下载".to_owned());
            let _ = save_persisted_state(&self.updates_dir, &guard.persisted);
            bail!("安装包校验失败，已自动移除，请重新下载");
        }

        {
            let mut guard = self.state.lock().unwrap();
            guard.phase = UpdatePhase::Installing;
            guard.error = None;
        }

        if let Err(err) = spawn_silent_installer(&staged_path) {
            let mut guard = self.state.lock().unwrap();
            guard.phase = UpdatePhase::ReadyToInstall;
            guard.error = Some(format!("启动安装程序失败：{err}"));
            return Err(err);
        }

        Ok(version)
    }

    /// Validates and opens the GitHub Release page in the system default browser.
    pub fn open_release_page(&self) -> Result<String> {
        let candidate = {
            let guard = self.state.lock().unwrap();
            guard
                .persisted
                .latest
                .as_ref()
                .map(|r| r.html_url.clone())
                .unwrap_or_else(|| format!("https://github.com/{}/releases", self.source.repo))
        };
        let allowed_prefix = format!("https://github.com/{}/releases", self.source.repo);
        let safe_url = if candidate.starts_with(&allowed_prefix) {
            candidate
        } else {
            allowed_prefix
        };
        open_url_in_browser(&safe_url)?;
        Ok(safe_url)
    }
}

#[cfg(windows)]
fn spawn_silent_installer(installer_path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    Command::new(installer_path)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/CLOSEAPPLICATIONS",
            "/AUTORELAUNCH=1",
        ])
        .creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
        .spawn()
        .with_context(|| format!("无法启动静默安装包：{}", installer_path.display()))?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_silent_installer(_installer_path: &Path) -> Result<()> {
    bail!("自动更新安装仅支持 Windows 平台")
}

#[cfg(windows)]
fn open_url_in_browser(url: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        core::{PCWSTR, w},
    };
    let wide: Vec<u16> = std::ffi::OsStr::new(url)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    ensure!(result.0 as isize > 32, "无法打开系统默认浏览器");
    Ok(())
}

#[cfg(not(windows))]
fn open_url_in_browser(_url: &str) -> Result<()> {
    bail!("打开浏览器仅支持 Windows 平台")
}

fn run_check_worker(
    updates_dir: PathBuf,
    source: UpdateSourceConfig,
    state: Arc<Mutex<UpdateRuntimeState>>,
    cached_etag: Option<String>,
    auto_download: bool,
) {
    let outcome = fetch_latest_release(&source, cached_etag.as_deref(), &state);
    match outcome {
        Ok(FetchOutcome::NotModified) => {
            let maybe_download = {
                let mut guard = state.lock().unwrap();
                guard.persisted.last_checked_at_ms = Some(crate::unix_time_ms());
                let _ = save_persisted_state(&updates_dir, &guard.persisted);
                let latest = guard.persisted.latest.clone();
                if let Some(rel) = latest
                    && guard.is_newer_than_current(&rel.version)
                {
                    if is_staged_valid(&updates_dir, &guard.persisted, &rel.version) {
                        guard.phase = UpdatePhase::ReadyToInstall;
                        None
                    } else if auto_download {
                        let cancel = CancelToken::new();
                        guard.phase = UpdatePhase::Downloading;
                        guard.bytes_done = 0;
                        guard.bytes_total = rel.installer_size_bytes;
                        guard.error = None;
                        guard.active_cancel = Some(cancel.clone());
                        Some((rel, cancel))
                    } else {
                        guard.phase = UpdatePhase::Available;
                        None
                    }
                } else {
                    guard.phase = UpdatePhase::UpToDate;
                    None
                }
            };
            if let Some((rel, cancel)) = maybe_download {
                run_download_worker(updates_dir, source, state, rel, cancel);
            }
        }
        Ok(FetchOutcome::Release { release, etag }) => {
            let release = *release;
            let maybe_download = {
                let mut guard = state.lock().unwrap();
                guard.persisted.last_checked_at_ms = Some(crate::unix_time_ms());
                if etag.is_some() {
                    guard.persisted.etag = etag;
                }
                guard.persisted.latest = Some(release.clone());
                guard.error = None;
                let _ = save_persisted_state(&updates_dir, &guard.persisted);
                if guard.is_newer_than_current(&release.version) {
                    if is_staged_valid(&updates_dir, &guard.persisted, &release.version) {
                        guard.phase = UpdatePhase::ReadyToInstall;
                        None
                    } else if auto_download {
                        let cancel = CancelToken::new();
                        guard.phase = UpdatePhase::Downloading;
                        guard.bytes_done = 0;
                        guard.bytes_total = release.installer_size_bytes;
                        guard.active_cancel = Some(cancel.clone());
                        Some((release, cancel))
                    } else {
                        guard.phase = UpdatePhase::Available;
                        None
                    }
                } else {
                    guard.phase = UpdatePhase::UpToDate;
                    guard.bytes_done = 0;
                    guard.bytes_total = None;
                    None
                }
            };
            if let Some((rel, cancel)) = maybe_download {
                run_download_worker(updates_dir, source, state, rel, cancel);
            }
        }
        Err(err) => {
            let mut guard = state.lock().unwrap();
            guard.phase = UpdatePhase::Failed;
            guard.error = Some(err.to_string());
        }
    }
}

fn is_staged_valid(updates_dir: &Path, persisted: &PersistedUpdateState, version: &str) -> bool {
    if persisted.staged_version.as_deref() != Some(version) {
        return false;
    }
    let (Some(filename), Some(expected)) = (
        persisted.staged_filename.as_deref(),
        persisted.staged_sha256.as_deref(),
    ) else {
        return false;
    };
    if !is_safe_filename(filename) {
        return false;
    }
    let path = updates_dir.join(filename);
    check_not_reparse(&path).is_ok()
        && path.is_file()
        && compute_file_sha256(&path)
            .ok()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
}

fn run_download_worker(
    updates_dir: PathBuf,
    source: UpdateSourceConfig,
    state: Arc<Mutex<UpdateRuntimeState>>,
    release: CachedReleaseInfo,
    cancel: CancelToken,
) {
    let result = download_and_verify_release(&updates_dir, &source, &release, &cancel, &state);
    match result {
        Ok((sha256, total_bytes)) => {
            let mut guard = state.lock().unwrap();
            guard.active_cancel = None;
            guard.persisted.staged_version = Some(release.version.clone());
            guard.persisted.staged_filename = Some(release.installer_name.clone());
            guard.persisted.staged_sha256 = Some(sha256);
            guard.bytes_done = total_bytes;
            guard.bytes_total = Some(total_bytes);
            guard.phase = UpdatePhase::ReadyToInstall;
            guard.error = None;
            let _ = save_persisted_state(&updates_dir, &guard.persisted);
        }
        Err(err) => {
            let mut guard = state.lock().unwrap();
            guard.active_cancel = None;
            if cancel.is_cancelled() {
                let has_newer = guard
                    .persisted
                    .latest
                    .as_ref()
                    .is_some_and(|r| guard.is_newer_than_current(&r.version));
                guard.phase = if has_newer {
                    UpdatePhase::Available
                } else {
                    UpdatePhase::Idle
                };
                guard.bytes_done = 0;
                guard.error = None;
            } else {
                guard.phase = UpdatePhase::Failed;
                guard.error = Some(err.to_string());
            }
        }
    }
}

fn download_and_verify_release(
    updates_dir: &Path,
    source: &UpdateSourceConfig,
    release: &CachedReleaseInfo,
    cancel: &CancelToken,
    state: &Arc<Mutex<UpdateRuntimeState>>,
) -> Result<(String, u64)> {
    ensure!(
        is_safe_filename(&release.installer_name),
        "安装包文件名非法"
    );
    check_not_reparse(updates_dir)?;
    fs::create_dir_all(updates_dir).context("创建更新缓存目录失败")?;

    // 1. Download and parse SHA256SUMS.txt first.
    cancel.ensure_not_cancelled()?;
    let sums_resp = http_get_following_allowed_redirects(
        &release.sums_url,
        source,
        &[("User-Agent", user_agent().as_str())],
        REQUEST_TIMEOUT_CHECK,
    )
    .context("无法下载 SHA256SUMS.txt 校验文件")?;
    ensure!(
        sums_resp.status().as_u16() == 200,
        "获取 SHA256SUMS.txt 失败（HTTP {}）",
        sums_resp.status().as_u16()
    );
    let sums_bytes = read_body_capped(sums_resp.into_body(), MAX_SUMS_BYTES)
        .context("读取 SHA256SUMS.txt 失败")?;
    let sums_text = String::from_utf8(sums_bytes).context("SHA256SUMS.txt 不是有效的 UTF-8")?;
    let expected_sha = parse_sha256_for_asset(&sums_text, &release.installer_name)?;

    // 2. Stream installer into .part file while computing SHA-256.
    cancel.ensure_not_cancelled()?;
    let resp = http_get_following_allowed_redirects(
        &release.installer_url,
        source,
        &[("User-Agent", user_agent().as_str())],
        REQUEST_TIMEOUT_DOWNLOAD,
    )
    .context("无法下载更新安装包")?;
    ensure!(
        resp.status().as_u16() == 200,
        "下载安装包失败（HTTP {}）",
        resp.status().as_u16()
    );
    let content_length = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if let Some(len) = content_length {
        ensure!(len <= MAX_INSTALLER_BYTES, "安装包体积超出安全上限");
        let mut guard = state.lock().unwrap();
        guard.bytes_total = Some(len);
    }

    let part_path = updates_dir.join(format!("{}.part", release.installer_name));
    let final_path = updates_dir.join(&release.installer_name);
    check_not_reparse(&part_path)?;
    check_not_reparse(&final_path)?;
    let _ = fs::remove_file(&part_path);

    let mut file = fs::File::create(&part_path).context("无法创建临时安装包文件")?;
    let mut reader = resp.into_body().into_reader();
    let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut total = 0u64;

    loop {
        if cancel.is_cancelled() {
            drop(file);
            let _ = fs::remove_file(&part_path);
            bail!("操作已取消");
        }
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) => {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err(err).context("下载安装包中断");
            }
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_INSTALLER_BYTES {
            drop(file);
            let _ = fs::remove_file(&part_path);
            bail!("安装包体积超出安全上限");
        }
        if let Err(err) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(err).context("写入临时安装包失败");
        }
        hasher.update(&buf[..n]);
        let mut guard = state.lock().unwrap();
        guard.bytes_done = total;
    }
    file.flush().context("刷新安装包文件失败")?;
    drop(file);

    // 3. Verify SHA-256 before moving into final path.
    {
        let mut guard = state.lock().unwrap();
        guard.phase = UpdatePhase::Verifying;
    }
    let actual_sha = hex::encode(hasher.finalize());
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        let _ = fs::remove_file(&part_path);
        bail!("安装包 SHA-256 校验失败，已自动删除受损文件");
    }

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).context("提交已校验安装包失败")?;

    Ok((actual_sha, total))
}

enum FetchOutcome {
    NotModified,
    Release {
        release: Box<CachedReleaseInfo>,
        etag: Option<String>,
    },
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

#[derive(Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    published_at: Option<String>,
    body: Option<String>,
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

fn fetch_latest_release(
    source: &UpdateSourceConfig,
    etag: Option<&str>,
    state: &Arc<Mutex<UpdateRuntimeState>>,
) -> Result<FetchOutcome> {
    let ua = user_agent();
    let mut headers = vec![
        ("User-Agent", ua.as_str()),
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let has_cached_latest = state.lock().unwrap().persisted.latest.is_some();
    if let Some(etag) = etag
        && has_cached_latest
    {
        headers.push(("If-None-Match", etag));
    }

    let api_result = http_get_following_allowed_redirects(
        &source.api_latest_url,
        source,
        &headers,
        REQUEST_TIMEOUT_CHECK,
    );

    if let Ok(resp) = api_result {
        let status = resp.status().as_u16();
        if status == 304 && has_cached_latest {
            return Ok(FetchOutcome::NotModified);
        }
        if status == 200 {
            let new_etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let bytes = read_body_capped(resp.into_body(), MAX_RELEASE_JSON_BYTES)
                .context("读取 GitHub Release 响应失败")?;
            let parsed: GithubReleaseResponse =
                serde_json::from_slice(&bytes).context("解析 GitHub Release JSON 失败")?;
            ensure!(
                !parsed.draft && !parsed.prerelease,
                "最新 Release 非正式版本"
            );
            let ver = SemVer::parse_stable(&parsed.tag_name)
                .ok_or_else(|| anyhow!("无效的稳定版本号标签：{}", parsed.tag_name))?;
            let bare_version = ver.format_bare();
            let installer_name = installer_asset_name(&bare_version);
            let tag = parsed.tag_name;

            let installer_asset = parsed.assets.iter().find(|a| a.name == installer_name);
            let sums_asset = parsed.assets.iter().find(|a| a.name == SUMS_ASSET_NAME);

            let installer_url = installer_asset
                .map(|a| a.browser_download_url.clone())
                .unwrap_or_else(|| format!("{}{tag}/{installer_name}", source.download_prefix));
            let sums_url = sums_asset
                .map(|a| a.browser_download_url.clone())
                .unwrap_or_else(|| format!("{}{tag}/{SUMS_ASSET_NAME}", source.download_prefix));
            let html_url = parsed
                .html_url
                .unwrap_or_else(|| format!("{}{tag}", source.release_page_prefix));
            let release_notes = parsed.body.map(|b| truncate_utf8(&b, MAX_NOTES_BYTES));

            validate_allowed_url(&installer_url, source)?;
            validate_allowed_url(&sums_url, source)?;

            return Ok(FetchOutcome::Release {
                release: Box::new(CachedReleaseInfo {
                    version: bare_version,
                    tag,
                    published_at: parsed.published_at,
                    release_notes,
                    html_url,
                    installer_name,
                    installer_url,
                    installer_size_bytes: installer_asset.and_then(|a| a.size),
                    sums_url,
                }),
                etag: new_etag,
            });
        }
        // On 403/429 (API rate limit) or other non-200 error, fall through to redirect fallback.
    }

    fetch_latest_via_redirect_fallback(source)
}

fn fetch_latest_via_redirect_fallback(source: &UpdateSourceConfig) -> Result<FetchOutcome> {
    let uri = validate_allowed_url(&source.web_latest_url, source)?;
    let config = ureq::Agent::config_builder()
        .https_only(source.require_https)
        .proxy(update_proxy(&uri)?)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(12)))
        .timeout_global(Some(REQUEST_TIMEOUT_CHECK))
        .build();
    let resp = ureq::Agent::new_with_config(config)
        .get(uri)
        .header("User-Agent", user_agent().as_str())
        .call()
        .context("无法连接 GitHub Release 页面")?;
    let status = resp.status().as_u16();
    ensure!(
        matches!(status, 301 | 302 | 303 | 307 | 308),
        "检测最新 Release 失败（HTTP {status}）"
    );
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("Release 重定向缺少 Location"))?;
    let tag =
        extract_tag_from_location(location).ok_or_else(|| anyhow!("无法从重定向地址解析版本号"))?;
    let ver = SemVer::parse_stable(tag)
        .ok_or_else(|| anyhow!("最新 Release 标签不是稳定语义版本：{tag}"))?;
    let bare_version = ver.format_bare();
    let installer_name = installer_asset_name(&bare_version);
    let installer_url = format!("{}{tag}/{installer_name}", source.download_prefix);
    let sums_url = format!("{}{tag}/{SUMS_ASSET_NAME}", source.download_prefix);
    let html_url = format!("{}{tag}", source.release_page_prefix);
    validate_allowed_url(&installer_url, source)?;
    validate_allowed_url(&sums_url, source)?;

    Ok(FetchOutcome::Release {
        release: Box::new(CachedReleaseInfo {
            version: bare_version,
            tag: tag.to_owned(),
            published_at: None,
            release_notes: None,
            html_url,
            installer_name,
            installer_url,
            installer_size_bytes: None,
            sums_url,
        }),
        etag: None,
    })
}

fn extract_tag_from_location(location: &str) -> Option<&str> {
    let after = location.split_once("/releases/tag/")?.1;
    let tag = after.split(['?', '#', '/']).next()?.trim();
    (!tag.is_empty()).then_some(tag)
}

fn http_get_following_allowed_redirects(
    url: &str,
    source: &UpdateSourceConfig,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<ureq::http::Response<ureq::Body>> {
    let mut current_url = url.to_owned();
    let initial_host = validate_allowed_url(&current_url, source)?
        .host()
        .map(str::to_ascii_lowercase);

    for hop in 0..=MAX_REDIRECTS {
        let uri = validate_allowed_url(&current_url, source)?;
        let current_host = uri.host().map(str::to_ascii_lowercase);
        let config = ureq::Agent::config_builder()
            .https_only(source.require_https)
            .proxy(update_proxy(&uri)?)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(12)))
            .timeout_global(Some(timeout))
            .build();
        let mut req = ureq::Agent::new_with_config(config).get(&uri);
        for &(name, value) in headers {
            if name.eq_ignore_ascii_case("If-None-Match") && current_host != initial_host {
                continue;
            }
            req = req.header(name, value);
        }
        let resp = req.call().with_context(|| format!("请求失败：{uri}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            ensure!(hop < MAX_REDIRECTS, "重定向次数过多");
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("重定向响应缺少 Location 头"))?;
            let next_url = resolve_redirect_url(&uri, location)?;
            validate_allowed_url(&next_url, source)?;
            current_url = next_url;
            continue;
        }
        return Ok(resp);
    }
    bail!("重定向次数过多")
}

fn resolve_redirect_url(base: &ureq::http::Uri, location: &str) -> Result<String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_owned());
    }
    if location.starts_with('/') {
        let scheme = base.scheme_str().ok_or_else(|| anyhow!("缺少协议头"))?;
        let authority = base
            .authority()
            .map(|a| a.as_str())
            .ok_or_else(|| anyhow!("缺少主机头"))?;
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    bail!("不支持的相对重定向地址")
}

fn validate_allowed_url(raw: &str, source: &UpdateSourceConfig) -> Result<ureq::http::Uri> {
    let uri: ureq::http::Uri = raw.parse().context("更新地址无效")?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| anyhow!("更新地址缺少协议"))?;
    if source.require_https {
        ensure!(
            scheme.eq_ignore_ascii_case("https"),
            "更新源必须使用 HTTPS 协议"
        );
    } else {
        ensure!(
            scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"),
            "更新地址协议无效"
        );
    }
    let host = uri.host().ok_or_else(|| anyhow!("更新地址缺少主机名"))?;
    ensure!(
        source
            .allowed_hosts
            .iter()
            .any(|allowed| host.eq_ignore_ascii_case(allowed)),
        "拒绝访问未授权的更新域名：{host}"
    );
    Ok(uri)
}

fn update_proxy(uri: &ureq::http::Uri) -> Result<Option<ureq::Proxy>> {
    if uri.host().is_some_and(is_loopback)
        || ureq::Proxy::try_from_env().is_some_and(|proxy| proxy.is_no_proxy(uri))
    {
        return Ok(None);
    }
    let https = uri.scheme_str() == Some("https");
    let key = if https { "HTTPS_PROXY" } else { "HTTP_PROXY" };
    let proxy = [key, "ALL_PROXY"]
        .into_iter()
        .find_map(|k| env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| {
            let (http_proxy, https_proxy) = parse_windows_proxy_server(&windows_proxy_server()?);
            if https { https_proxy } else { http_proxy }
        });
    let proxy = proxy
        .map(|value| ureq::Proxy::new(value.trim()))
        .transpose()
        .context("更新检测代理地址无效")?;
    if let Some(proxy) = &proxy {
        ensure!(
            matches!(
                proxy.protocol(),
                ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https
            ),
            "更新下载需要 HTTP(S) 代理"
        );
    }
    Ok(proxy)
}

pub fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Result<String> {
    let mut matches = Vec::new();
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash_part) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let file_part = rest.trim_start().strip_prefix('*').unwrap_or(rest.trim());
        if file_part == asset_name
            && hash_part.len() == 64
            && hash_part.bytes().all(|b| b.is_ascii_hexdigit())
        {
            matches.push(hash_part.to_ascii_lowercase());
        }
    }
    ensure!(
        matches.len() == 1,
        "SHA256SUMS.txt 中应恰好包含 1 条 {asset_name} 校验记录（实际 {} 条）",
        matches.len()
    );
    Ok(matches.remove(0))
}

fn read_body_capped(mut body: ureq::Body, limit: usize) -> Result<Vec<u8>> {
    let mut reader = body.as_reader();
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(out.len() + n <= limit, "响应体超过大小上限");
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.ends_with(".exe")
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_owned();
    out.push('…');
    out
}

fn user_agent() -> String {
    format!("Typeriary/{CURRENT_VERSION}")
}

fn load_persisted_state(updates_dir: &Path) -> PersistedUpdateState {
    let path = updates_dir.join(STATE_FILE_NAME);
    let Ok(raw) = fs::read(path) else {
        return PersistedUpdateState::default();
    };
    serde_json::from_slice(&raw).unwrap_or_default()
}

fn save_persisted_state(updates_dir: &Path, state: &PersistedUpdateState) -> Result<()> {
    check_not_reparse(updates_dir)?;
    fs::create_dir_all(updates_dir)?;
    let path = updates_dir.join(STATE_FILE_NAME);
    let bytes = serde_json::to_vec_pretty(state)?;
    atomic_write(&path, &bytes, true).map_err(Into::into)
}

fn sweep_obsolete_files(updates_dir: &Path) {
    let Ok(entries) = fs::read_dir(updates_dir) else {
        return;
    };
    let current = SemVer::parse_stable(CURRENT_VERSION);
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".part") {
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Some(current) = current
            && let Some(ver_str) = name
                .strip_prefix("Typeriary-Setup-")
                .and_then(|s| s.strip_suffix("-x64.exe"))
            && let Some(ver) = SemVer::parse_stable(ver_str)
            && ver <= current
        {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::test_support::ScratchDir;
    use tiny_http::{Header, Response, Server};

    fn start_mock_server(
        handler: impl Fn(&tiny_http::Request) -> Response<io::Cursor<Vec<u8>>> + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Server::from_listener(listener, None).unwrap();
        let base_url = format!("http://{addr}");
        let handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                let resp = handler(&request);
                let _ = request.respond(resp);
            }
        });
        (base_url, handle)
    }

    fn wait_until_idle(mgr: &AppUpdateManager, cfg: &UpdateConfig) -> UpdateStatus {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let snap = mgr.status_snapshot(cfg);
            if !snap.phase.is_busy() {
                return snap;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for updater phase: {:?}",
                snap.phase
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn semver_parses_stable_and_rejects_prerelease_or_malformed() {
        assert_eq!(
            SemVer::parse_stable("v1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(
            SemVer::parse_stable(" 2.0.1 "),
            Some(SemVer {
                major: 2,
                minor: 0,
                patch: 1
            })
        );
        assert!(SemVer::parse_stable("v1.2.3") > SemVer::parse_stable("v1.1.9"));
        for bad in [
            "v1.2.3-rc.1",
            "1.2.3-beta",
            "1.2.3+build.1",
            "1.2",
            "1.2.3.4",
            "v1.a.3",
            "",
        ] {
            assert_eq!(SemVer::parse_stable(bad), None, "should reject {bad}");
        }
    }

    #[test]
    fn parse_sha256_requires_unique_exact_asset_match() {
        let hash = "a".repeat(64);
        let other = "b".repeat(64);
        let text = format!("{hash}  Typeriary-Setup-9.9.9-x64.exe\n{other} *install.ps1\n");
        assert_eq!(
            parse_sha256_for_asset(&text, "Typeriary-Setup-9.9.9-x64.exe").unwrap(),
            hash
        );
        let dup = format!(
            "{hash}  Typeriary-Setup-9.9.9-x64.exe\n{other}  Typeriary-Setup-9.9.9-x64.exe\n"
        );
        assert!(parse_sha256_for_asset(&dup, "Typeriary-Setup-9.9.9-x64.exe").is_err());
        assert!(parse_sha256_for_asset(&text, "missing.exe").is_err());
    }

    #[test]
    fn url_whitelist_blocks_non_github_and_http_downgrade_redirects() {
        let official = UpdateSourceConfig::github_official();
        assert!(
            validate_allowed_url(
                "https://github.com/hohohin/typeriary/releases/latest",
                &official
            )
            .is_ok()
        );
        assert!(
            validate_allowed_url(
                "https://objects.githubusercontent.com/some/asset",
                &official
            )
            .is_ok()
        );
        assert!(
            validate_allowed_url(
                "http://github.com/hohohin/typeriary/releases/latest",
                &official
            )
            .is_err()
        );
        assert!(validate_allowed_url("https://evil.example.com/setup.exe", &official).is_err());

        let (base, _h) = start_mock_server(|req| {
            if req.url() == "/api/releases/latest" {
                Response::from_data(Vec::new())
                    .with_status_code(302)
                    .with_header(
                        Header::from_bytes("Location", "https://evil.example.com/bad.json")
                            .unwrap(),
                    )
            } else {
                Response::from_data(Vec::new()).with_status_code(404)
            }
        });
        let src = UpdateSourceConfig::for_test(&base);
        assert!(
            http_get_following_allowed_redirects(
                &src.api_latest_url,
                &src,
                &[],
                Duration::from_secs(3),
            )
            .is_err()
        );
    }

    #[test]
    fn check_and_auto_download_verifies_sha256_and_restores_staged_state_on_restart() {
        let dir = ScratchDir::new().unwrap();
        let payload = b"MZ-fake-typeriary-setup-9.9.9".to_vec();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let sums = format!("{expected_sha}  Typeriary-Setup-9.9.9-x64.exe\n");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server = Server::from_listener(listener, None).unwrap();
        let base_clone = base_url.clone();
        let _handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                match request.url() {
                    "/api/releases/latest" => {
                        let body = serde_json::json!({
                            "tag_name": "v9.9.9",
                            "draft": false,
                            "prerelease": false,
                            "published_at": "2026-12-28T02:00:00Z",
                            "body": "### What's new\n- Faster updates",
                            "html_url": format!("{base_clone}/releases/tag/v9.9.9"),
                            "assets": [
                                {
                                    "name": "Typeriary-Setup-9.9.9-x64.exe",
                                    "browser_download_url": format!("{base_clone}/releases/download/v9.9.9/Typeriary-Setup-9.9.9-x64.exe"),
                                    "size": payload.len()
                                },
                                {
                                    "name": "SHA256SUMS.txt",
                                    "browser_download_url": format!("{base_clone}/releases/download/v9.9.9/SHA256SUMS.txt"),
                                    "size": sums.len()
                                }
                            ]
                        })
                        .to_string()
                        .into_bytes();
                        let _ = request.respond(
                            Response::from_data(body)
                                .with_header(Header::from_bytes("ETag", "\"etag-999\"").unwrap()),
                        );
                    }
                    "/releases/download/v9.9.9/SHA256SUMS.txt" => {
                        let _ = request.respond(Response::from_data(sums.clone().into_bytes()));
                    }
                    "/releases/download/v9.9.9/Typeriary-Setup-9.9.9-x64.exe" => {
                        let _ = request.respond(Response::from_data(payload.clone()));
                    }
                    _ => {
                        let _ = request.respond(Response::empty(404));
                    }
                }
            }
        });

        let cfg = UpdateConfig::default();
        let mgr = AppUpdateManager::new(
            dir.path().to_path_buf(),
            UpdateSourceConfig::for_test(&base_url),
        );
        mgr.start_check(true, &cfg);
        let status = wait_until_idle(&mgr, &cfg);
        assert_eq!(status.phase, UpdatePhase::ReadyToInstall);
        assert!(status.has_update);
        assert!(status.ready_to_install);
        assert_eq!(status.latest_version.as_deref(), Some("9.9.9"));
        assert_eq!(
            status.expected_sha256.as_deref(),
            Some(expected_sha.as_str())
        );

        // Recreate manager (simulating app restart) and confirm ReadyToInstall is restored.
        let mgr2 = AppUpdateManager::new(
            dir.path().to_path_buf(),
            UpdateSourceConfig::for_test(&base_url),
        );
        let restored = mgr2.status_snapshot(&cfg);
        assert_eq!(restored.phase, UpdatePhase::ReadyToInstall);
        assert!(restored.ready_to_install);
        assert_eq!(restored.latest_version.as_deref(), Some("9.9.9"));
    }

    #[test]
    fn check_handles_etag_304_and_rate_limit_403_redirect_fallback() {
        let dir = ScratchDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server = Server::from_listener(listener, None).unwrap();
        let hits = Arc::new(Mutex::new(0u32));
        let hits_clone = Arc::clone(&hits);
        let base_clone = base_url.clone();
        let _handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                let mut count = hits_clone.lock().unwrap();
                match request.url() {
                    "/api/releases/latest" => {
                        *count += 1;
                        let n = *count;
                        drop(count);
                        if n == 1 {
                            let body = serde_json::json!({
                                "tag_name": "v9.8.0",
                                "draft": false,
                                "prerelease": false,
                                "assets": []
                            })
                            .to_string()
                            .into_bytes();
                            let _ =
                                request
                                    .respond(Response::from_data(body).with_header(
                                        Header::from_bytes("ETag", "\"e1\"").unwrap(),
                                    ));
                        } else if n == 2 {
                            let saw_etag = request.headers().iter().any(|h| {
                                h.field.equiv("If-None-Match") && h.value.as_str() == "\"e1\""
                            });
                            if saw_etag {
                                let _ = request.respond(Response::empty(304));
                            } else {
                                let _ = request.respond(Response::empty(500));
                            }
                        } else {
                            let _ = request.respond(Response::empty(403));
                        }
                    }
                    "/releases/latest" => {
                        let _ = request.respond(
                            Response::from_data(Vec::new())
                                .with_status_code(302)
                                .with_header(
                                    Header::from_bytes(
                                        "Location",
                                        format!("{base_clone}/releases/tag/v9.9.1"),
                                    )
                                    .unwrap(),
                                ),
                        );
                    }
                    _ => {
                        let _ = request.respond(Response::empty(404));
                    }
                }
            }
        });

        let cfg = UpdateConfig {
            auto_check: true,
            auto_download: false,
        };
        let mgr = AppUpdateManager::new(
            dir.path().to_path_buf(),
            UpdateSourceConfig::for_test(&base_url),
        );

        // 1st call: 200 OK with ETag.
        mgr.start_check(false, &cfg);
        let s1 = wait_until_idle(&mgr, &cfg);
        assert_eq!(s1.phase, UpdatePhase::Available);
        assert_eq!(s1.latest_version.as_deref(), Some("9.8.0"));

        // 2nd call: 304 Not Modified keeps cached v9.8.0.
        mgr.start_check(false, &cfg);
        let s2 = wait_until_idle(&mgr, &cfg);
        assert_eq!(s2.phase, UpdatePhase::Available);
        assert_eq!(s2.latest_version.as_deref(), Some("9.8.0"));

        // 3rd call: 403 rate limit falls back to /releases/latest 302 -> v9.9.1.
        mgr.start_check(false, &cfg);
        let s3 = wait_until_idle(&mgr, &cfg);
        assert_eq!(s3.phase, UpdatePhase::Available);
        assert_eq!(s3.latest_version.as_deref(), Some("9.9.1"));
    }

    #[test]
    fn download_rejects_sha256_mismatch_and_deletes_part_file() {
        let dir = ScratchDir::new().unwrap();
        let bad_sums = format!("{}  Typeriary-Setup-9.9.9-x64.exe\n", "0".repeat(64));
        let (base_url, _h) = start_mock_server(move |req| match req.url() {
            "/api/releases/latest" => {
                let body = serde_json::json!({
                    "tag_name": "v9.9.9",
                    "draft": false,
                    "prerelease": false,
                    "assets": []
                })
                .to_string()
                .into_bytes();
                Response::from_data(body)
            }
            "/releases/download/v9.9.9/SHA256SUMS.txt" => {
                Response::from_data(bad_sums.clone().into_bytes())
            }
            "/releases/download/v9.9.9/Typeriary-Setup-9.9.9-x64.exe" => {
                Response::from_data(b"corrupted-bytes".to_vec())
            }
            _ => Response::from_data(Vec::new()).with_status_code(404),
        });

        let cfg = UpdateConfig::default();
        let mgr = AppUpdateManager::new(
            dir.path().to_path_buf(),
            UpdateSourceConfig::for_test(&base_url),
        );
        mgr.start_check(true, &cfg);
        let status = wait_until_idle(&mgr, &cfg);
        assert_eq!(status.phase, UpdatePhase::Failed);
        assert!(status.error.unwrap_or_default().contains("SHA-256"));
        assert!(
            !mgr.updates_dir()
                .join("Typeriary-Setup-9.9.9-x64.exe.part")
                .exists()
        );
        assert!(
            !mgr.updates_dir()
                .join("Typeriary-Setup-9.9.9-x64.exe")
                .exists()
        );
    }

    #[test]
    fn startup_sweeps_obsolete_staged_installers() {
        let dir = ScratchDir::new().unwrap();
        let updates = dir.path().join(UPDATES_DIR_NAME);
        fs::create_dir_all(&updates).unwrap();
        let old_exe = updates.join("Typeriary-Setup-0.9.0-x64.exe");
        let cur_exe = updates.join(installer_asset_name(CURRENT_VERSION));
        let part = updates.join("Typeriary-Setup-9.9.9-x64.exe.part");
        let new_exe = updates.join("Typeriary-Setup-9.9.9-x64.exe");
        for f in [&old_exe, &cur_exe, &part, &new_exe] {
            let mut fh = fs::File::create(f).unwrap();
            fh.write_all(b"x").unwrap();
        }
        let _mgr = AppUpdateManager::new(
            dir.path().to_path_buf(),
            UpdateSourceConfig::github_official(),
        );
        assert!(!old_exe.exists());
        assert!(!cur_exe.exists());
        assert!(!part.exists());
        assert!(new_exe.exists());
    }
}
