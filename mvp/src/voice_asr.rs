use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use serde::Serialize;

pub const VOICE_SAMPLE_RATE: u32 = 16_000;
pub const MAX_AUDIO_SECONDS: usize = 60;
pub const MAX_AUDIO_SAMPLES: usize = VOICE_SAMPLE_RATE as usize * MAX_AUDIO_SECONDS;

pub const VOICE_DIR_NAME: &str = "voice";
pub const RUNTIME_DIR_NAME: &str = "runtime";
pub const MODEL_DIR_NAME: &str = "sense-voice";

pub const SHERPA_API_DLL: &str = "sherpa-onnx-c-api.dll";
pub const ONNXRUNTIME_DLL: &str = "onnxruntime.dll";
pub const MODEL_INT8_FILE: &str = "model.int8.onnx";
pub const MODEL_FP32_FILE: &str = "model.onnx";
pub const TOKENS_FILE: &str = "tokens.txt";

pub const DEFAULT_VOICE_RUNTIME_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-win-x64-shared-MT-Release-no-tts-lib.tar.bz2";
pub const DEFAULT_VOICE_MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09.tar.bz2";

pub const MAX_RUNTIME_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_MODEL_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;

pub const VOICE_ENGINE_NAME: &str = "SenseVoiceSmall (int8 · 离线)";

#[derive(Clone, Debug)]
pub struct VoiceAssetPaths {
    pub root: PathBuf,
    pub runtime_dir: PathBuf,
    pub model_dir: PathBuf,
    pub api_dll: PathBuf,
    pub onnxruntime_dll: PathBuf,
    pub model_file: PathBuf,
    pub tokens_file: PathBuf,
}

impl VoiceAssetPaths {
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let root = data_dir.join(VOICE_DIR_NAME);
        let runtime_dir = root.join(RUNTIME_DIR_NAME);
        let model_dir = root.join(MODEL_DIR_NAME);
        let int8 = model_dir.join(MODEL_INT8_FILE);
        let fp32 = model_dir.join(MODEL_FP32_FILE);
        let model_file = if regular_file_size(&int8) > 0 || regular_file_size(&fp32) == 0 {
            int8
        } else {
            fp32
        };
        Self {
            api_dll: runtime_dir.join(SHERPA_API_DLL),
            onnxruntime_dll: runtime_dir.join(ONNXRUNTIME_DLL),
            tokens_file: model_dir.join(TOKENS_FILE),
            root,
            runtime_dir,
            model_dir,
            model_file,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct VoiceAssetStatus {
    pub ready: bool,
    pub runtime_installed: bool,
    pub model_installed: bool,
    pub runtime_size_bytes: u64,
    pub model_size_bytes: u64,
    pub voice_dir: String,
    pub engine_name: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct VoiceCheckResult {
    pub ok: bool,
    pub version: String,
    pub load_ms: u64,
    pub decode_ms: u64,
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes()
            & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
            != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

fn regular_file_size(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(meta) if !is_link(&meta) && meta.is_file() => meta.len(),
        _ => 0,
    }
}

fn dir_regular_files_size(dir: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return 0;
    };
    if is_link(&meta) || !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if let Ok(em) = fs::symlink_metadata(entry.path())
            && !is_link(&em)
            && em.is_file()
        {
            total = total.saturating_add(em.len());
        }
    }
    total
}

pub fn detect_voice_status(data_dir: &Path) -> VoiceAssetStatus {
    let paths = VoiceAssetPaths::for_data_dir(data_dir);
    let runtime_installed =
        regular_file_size(&paths.api_dll) > 0 && regular_file_size(&paths.onnxruntime_dll) > 0;
    let model_installed =
        regular_file_size(&paths.model_file) > 0 && regular_file_size(&paths.tokens_file) > 0;
    let runtime_size_bytes = dir_regular_files_size(&paths.runtime_dir);
    let model_size_bytes = dir_regular_files_size(&paths.model_dir);
    VoiceAssetStatus {
        ready: runtime_installed && model_installed,
        runtime_installed,
        model_installed,
        runtime_size_bytes,
        model_size_bytes,
        voice_dir: paths.root.display().to_string(),
        engine_name: VOICE_ENGINE_NAME,
    }
}

/// Strips SenseVoice `<|...|>` metadata tags, flattens whitespace breaks into
/// single ASCII spaces so chat apps never submit prematurely, and removes controls.
pub fn clean_sense_voice_text(raw: &str) -> String {
    let mut without_tags = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<|") {
        without_tags.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(close) = after_open.find("|>") {
            rest = &after_open[close + 2..];
        } else {
            without_tags.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    without_tags.push_str(rest);

    let mut out = String::with_capacity(without_tags.len());
    let mut last_was_space = false;
    let mut chars = without_tags.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            if !out.is_empty() && !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else if ch == '\n' || ch == '\t' {
            if !out.is_empty() && !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else {
            out.push(ch);
            last_was_space = ch == ' ';
        }
    }
    out.trim().to_owned()
}

pub fn audio_has_speech(samples: &[f32]) -> bool {
    const MIN_SPEECH_SAMPLES: usize = 2400; // 150 ms at 16 kHz
    const FRAME_SAMPLES: usize = 320; // 20 ms at 16 kHz
    const MIN_ACTIVE_FRAMES: usize = 3; // 60 ms total voiced activity
    const MIN_FRAME_RMS: f32 = 0.008;
    const MIN_FRAME_PEAK: f32 = 0.015;
    const LOUD_SPEECH_RMS: f32 = 0.025;
    const MIN_MODULATION_RATIO: f32 = 1.45;
    const MODULATION_PEAK_BYPASS: f32 = 0.035;

    if samples.len() < MIN_SPEECH_SAMPLES {
        return false;
    }

    let dc = (samples.iter().copied().map(f64::from).sum::<f64>() / samples.len() as f64) as f32;
    let mut active_frames = 0usize;
    let mut min_frame_rms = f32::INFINITY;
    let mut max_frame_rms = 0.0f32;
    let mut overall_peak = 0.0f32;

    for frame in samples.chunks_exact(FRAME_SAMPLES) {
        let mut sum_sq = 0.0f64;
        let mut frame_peak = 0.0f32;
        for &raw in frame {
            let centered = raw - dc;
            let abs = centered.abs();
            if abs > frame_peak {
                frame_peak = abs;
            }
            let v = f64::from(centered);
            sum_sq += v * v;
        }
        let rms = (sum_sq / FRAME_SAMPLES as f64).sqrt() as f32;
        if rms < min_frame_rms {
            min_frame_rms = rms;
        }
        if rms > max_frame_rms {
            max_frame_rms = rms;
        }
        if frame_peak > overall_peak {
            overall_peak = frame_peak;
        }
        if rms >= MIN_FRAME_RMS && frame_peak >= MIN_FRAME_PEAK {
            active_frames += 1;
        }
    }

    if active_frames < MIN_ACTIVE_FRAMES {
        return false;
    }
    if max_frame_rms >= LOUD_SPEECH_RMS || overall_peak >= MODULATION_PEAK_BYPASS {
        return true;
    }
    min_frame_rms == 0.0 || max_frame_rms >= min_frame_rms * MIN_MODULATION_RATIO
}

pub fn validate_tar_entries(listing: &str) -> Result<()> {
    for line in listing.lines() {
        let entry = line.trim_end_matches(['\r', '\n']);
        if entry.is_empty() {
            continue;
        }
        ensure!(
            !entry.starts_with('/') && !entry.starts_with('\\'),
            "归档包含非法绝对路径：{entry}"
        );
        let bytes = entry.as_bytes();
        ensure!(
            !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'),
            "归档包含非法盘符路径：{entry}"
        );
        for part in entry.split(['/', '\\']) {
            ensure!(part != "..", "归档包含非法上级目录路径：{entry}");
        }
    }
    Ok(())
}

#[cfg(windows)]
pub use win::{LocalAsrEngine, MicRecorder, VoiceSetupJob, VoiceSetupManager, install_voice_assets};

#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        env,
        ffi::{CStr, CString},
        io::{self, Read, Write},
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        process::{Command, Stdio},
        ptr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
            mpsc,
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant, SystemTime},
    };

    use anyhow::{Context, anyhow};
    use typeriary_poc_privacy_gateway::vault::Vault;
    use windows::{
        Win32::{
            Foundation::{FreeLibrary, HMODULE, WAIT_OBJECT_0},
            Media::{
                Audio::{
                    CALLBACK_EVENT, HWAVEIN, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR,
                    WHDR_DONE, waveInAddBuffer, waveInClose, waveInOpen, waveInPrepareHeader,
                    waveInReset, waveInStart, waveInStop, waveInUnprepareHeader,
                },
                MMSYSERR_NOERROR,
            },
            System::{
                LibraryLoader::{
                    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_WITH_ALTERED_SEARCH_PATH,
                    LoadLibraryExW,
                },
                Threading::{CREATE_NO_WINDOW, CreateEventW, SetEvent, WaitForSingleObject},
            },
        },
        core::{PCSTR, PCWSTR},
    };
    use zeroize::Zeroizing;

    use crate::ollama::{is_loopback, parse_windows_proxy_server, windows_proxy_server};

    // ---------------------------------------------------------------------
    // VoiceSetupManager & installer
    // ---------------------------------------------------------------------

    #[derive(Clone, Default, Serialize)]
    pub struct VoiceSetupJob {
        pub running: bool,
        pub logs: Vec<String>,
        pub error: Option<String>,
        pub completed: bool,
    }

    #[derive(Default)]
    pub struct VoiceSetupManager {
        job: Arc<Mutex<VoiceSetupJob>>,
    }

    type HookCallback = Arc<dyn Fn() + Send + Sync>;

    impl VoiceSetupManager {
        pub fn state(&self) -> VoiceSetupJob {
            self.job.lock().unwrap().clone()
        }

        pub fn start_install(
            &self,
            data_dir: PathBuf,
            before_runtime: Option<HookCallback>,
            on_complete: Option<HookCallback>,
        ) -> Result<()> {
            let mut job = self.job.lock().unwrap();
            ensure!(!job.running, "离线语音模型正在安装中");
            *job = VoiceSetupJob {
                running: true,
                logs: vec!["开始准备本地离线语音环境…".into()],
                error: None,
                completed: false,
            };
            let shared = Arc::clone(&self.job);
            let worker = thread::Builder::new()
                .name("Voice model setup".into())
                .spawn(move || {
                    let log = |line: String| shared.lock().unwrap().logs.push(line);
                    let result =
                        install_voice_assets_inner(&data_dir, &log, before_runtime.as_deref());
                    let mut job = shared.lock().unwrap();
                    job.running = false;
                    match result {
                        Ok(status) => {
                            let rt_mb = status.runtime_size_bytes as f64 / (1024.0 * 1024.0);
                            let model_mb = status.model_size_bytes as f64 / (1024.0 * 1024.0);
                            job.logs.push(format!(
                                "安装完成：运行时 {:.1} MB，模型 {:.1} MB。",
                                rt_mb, model_mb
                            ));
                            job.completed = true;
                            drop(job);
                            if let Some(cb) = on_complete {
                                cb();
                            }
                        }
                        Err(err) => {
                            job.error = Some(format!("{err:#}"));
                        }
                    }
                });
            if let Err(err) = worker {
                job.running = false;
                job.error = Some(err.to_string());
                return Err(err).context("start voice model setup worker");
            }
            Ok(())
        }
    }

    pub fn install_voice_assets(
        data_dir: &Path,
        log: &impl Fn(String),
    ) -> Result<VoiceAssetStatus> {
        install_voice_assets_inner(data_dir, log, None)
    }

    struct VoiceAssetSpec {
        label: &'static str,
        env_var: &'static str,
        default_url: &'static str,
        max_bytes: u64,
        archive_name: &'static str,
    }

    const RUNTIME_SPEC: VoiceAssetSpec = VoiceAssetSpec {
        label: "sherpa-onnx 离线语音运行时",
        env_var: "TYPERIARY_VOICE_RUNTIME_URL",
        default_url: DEFAULT_VOICE_RUNTIME_URL,
        max_bytes: MAX_RUNTIME_DOWNLOAD_BYTES,
        archive_name: "runtime.tar.bz2",
    };

    const MODEL_SPEC: VoiceAssetSpec = VoiceAssetSpec {
        label: "SenseVoiceSmall int8 语音模型",
        env_var: "TYPERIARY_VOICE_MODEL_URL",
        default_url: DEFAULT_VOICE_MODEL_URL,
        max_bytes: MAX_MODEL_DOWNLOAD_BYTES,
        archive_name: "sense-voice.tar.bz2",
    };

    #[derive(Debug)]
    enum AssetSource {
        LocalDir(PathBuf),
        LocalArchive(PathBuf),
        HttpUrl(String),
    }

    fn resolve_source(spec: &VoiceAssetSpec, override_url: Option<&str>) -> Result<AssetSource> {
        let raw = override_url.unwrap_or_default().trim();
        let label = spec.label;
        if raw.is_empty() {
            return Ok(AssetSource::HttpUrl(spec.default_url.into()));
        }
        if let Some((scheme, _)) = raw.split_once("://")
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        {
            let uri: ureq::http::Uri = raw
                .parse()
                .with_context(|| format!("{label}下载地址无效"))?;
            let host = uri.host().with_context(|| format!("{label}缺少主机名"))?;
            ensure!(
                !uri.authority().is_some_and(|a| a.as_str().contains('@')),
                "{label}地址不能包含内嵌凭据"
            );
            ensure!(
                uri.scheme_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("https"))
                    || is_loopback(host),
                "非本机{label}地址必须使用 HTTPS"
            );
            return Ok(AssetSource::HttpUrl(raw.into()));
        }
        let path = Path::new(raw).components().as_path();
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("无法访问{label}本地源 {}", path.display()))?;
        ensure!(!is_link(&meta), "{label}本地源不能是符号链接：{}", path.display());
        if meta.is_dir() {
            return Ok(AssetSource::LocalDir(path.into()));
        }
        let lower = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        ensure!(
            meta.is_file() && meta.len() > 0 && (lower.ends_with(".tar.bz2") || lower.ends_with(".tar")),
            "{label}本地源必须是目录或非空 .tar.bz2/.tar 文件：{}",
            path.display()
        );
        Ok(AssetSource::LocalArchive(path.into()))
    }

    fn archive_proxy(uri: &ureq::http::Uri) -> Result<Option<ureq::Proxy>> {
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
                let (http_proxy, https_proxy) =
                    parse_windows_proxy_server(&windows_proxy_server()?);
                if https { https_proxy } else { http_proxy }
            });
        let proxy = proxy
            .map(|value| ureq::Proxy::new(value.trim()))
            .transpose()
            .context("语音模型下载代理地址无效")?;
        if let Some(proxy) = &proxy {
            ensure!(
                matches!(
                    proxy.protocol(),
                    ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https
                ),
                "下载离线语音资产需要 HTTP(S) 代理（请检查 {key} 或系统代理设置）"
            );
        }
        Ok(proxy)
    }

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self> {
            let dir = env::temp_dir().join(format!(
                "{prefix}-{}",
                hex::encode(Vault::generate_key().as_ref())
            ));
            fs::create_dir(&dir).with_context(|| format!("创建临时目录失败 {}", dir.display()))?;
            Ok(Self(dir))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn check_dest(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(meta) => ensure!(
                !is_link(&meta),
                "目标路径不能是链接：{}",
                path.display()
            ),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    fn atomic_copy_file(src: &Path, dest: &Path) -> Result<()> {
        let parent = dest.parent().context("目标文件缺少父目录")?;
        check_dest(parent)?;
        fs::create_dir_all(parent)?;
        check_dest(dest)?;
        let temp = parent.join(format!(
            ".{}.{}.tmp",
            dest.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("asset"),
            hex::encode(Vault::generate_key().as_ref())
        ));
        let copy_res = (|| -> Result<()> {
            let mut input = fs::File::open(src)
                .with_context(|| format!("无法读取源文件 {}", src.display()))?;
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .with_context(|| format!("无法创建临时文件 {}", temp.display()))?;
            io::copy(&mut input, &mut out)
                .with_context(|| format!("复制文件失败 {}", dest.display()))?;
            out.sync_all()?;
            drop(out);
            fs::rename(&temp, dest)
                .with_context(|| format!("写入目标文件失败 {}", dest.display()))?;
            Ok(())
        })();
        if copy_res.is_err() {
            let _ = fs::remove_file(&temp);
        }
        copy_res
    }

    fn download_to_file(
        url: &str,
        dest: &Path,
        spec: &VoiceAssetSpec,
        log: &impl Fn(String),
    ) -> Result<()> {
        let label = spec.label;
        let uri: ureq::http::Uri = url
            .parse()
            .with_context(|| format!("{label}下载地址无效"))?;
        ensure!(
            matches!(uri.scheme_str(), Some("http" | "https")) && uri.host().is_some(),
            "{label}下载地址必须使用 HTTP 或 HTTPS"
        );
        let config = ureq::Agent::config_builder()
            .https_only(uri.scheme_str() == Some("https"))
            .proxy(archive_proxy(&uri)?)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .build();
        log(format!("正在下载{label}…"));
        let mut response = ureq::Agent::new_with_config(config)
            .get(uri)
            .call()
            .with_context(|| format!("无法下载{label}"))?;
        let expected_len = response
            .headers()
            .get("Content-Length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        if let Some(expected) = expected_len {
            ensure!(
                expected <= spec.max_bytes,
                "{label}大小超过上限（{expected} > {} 字节）",
                spec.max_bytes
            );
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
            .with_context(|| format!("无法创建下载临时文件 {}", dest.display()))?;
        let mut reader = response.body_mut().as_reader();
        let mut buf = vec![0u8; 64 * 1024];
        let mut written = 0u64;
        let mut last_log = Instant::now();
        let mut last_pct = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .with_context(|| format!("读取{label}下载流失败"))?;
            if n == 0 {
                break;
            }
            written = written
                .checked_add(n as u64)
                .filter(|&total| total <= spec.max_bytes)
                .with_context(|| format!("{label}大小超过上限（{} 字节）", spec.max_bytes))?;
            file.write_all(&buf[..n])
                .with_context(|| format!("写入{label}临时文件失败"))?;
            let elapsed = last_log.elapsed() >= Duration::from_secs(2);
            if let Some(total) = expected_len.filter(|&t| t > 0) {
                let pct = (written.saturating_mul(100) / total).min(100);
                if (pct >= last_pct + 5 && elapsed) || (written == total && pct > last_pct) {
                    log(format!(
                        "正在下载{label}… {:.1} MB / {:.1} MB ({pct}%)",
                        written as f64 / (1024.0 * 1024.0),
                        total as f64 / (1024.0 * 1024.0)
                    ));
                    last_pct = pct;
                    last_log = Instant::now();
                }
            } else if elapsed {
                log(format!(
                    "正在下载{label}… {:.1} MB",
                    written as f64 / (1024.0 * 1024.0)
                ));
                last_log = Instant::now();
            }
        }
        ensure!(written > 0, "下载的{label}文件为空");
        if let Some(expected) = expected_len {
            ensure!(
                written == expected,
                "{label}下载不完整（收到 {written} / {expected} 字节）"
            );
        }
        file.sync_all()?;
        Ok(())
    }

    fn system_tar_exe() -> PathBuf {
        let sys_root = env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let candidate = PathBuf::from(sys_root).join("System32").join("tar.exe");
        if candidate.is_file() {
            candidate
        } else {
            PathBuf::from("tar.exe")
        }
    }

    fn extract_tar_safe(archive: &Path, dest: &Path, label: &str) -> Result<()> {
        fs::create_dir_all(dest)?;
        let tar = system_tar_exe();
        let is_plain_tar = archive
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tar"));
        let list_flag = if is_plain_tar { "-tf" } else { "-tjf" };
        let extract_flag = if is_plain_tar { "-xf" } else { "-xjf" };

        let list_out = Command::new(&tar)
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .arg(list_flag)
            .arg(archive)
            .output()
            .with_context(|| format!("无法启动 tar.exe 校验{label}"))?;
        ensure!(
            list_out.status.success(),
            "tar.exe 读取{label}目录失败（{}）：{}",
            list_out.status,
            String::from_utf8_lossy(&list_out.stderr).trim()
        );
        let listing = String::from_utf8_lossy(&list_out.stdout);
        validate_tar_entries(&listing)?;

        let ext_out = Command::new(&tar)
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .arg(extract_flag)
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
        Ok(())
    }

    fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        let meta = fs::symlink_metadata(dir)?;
        ensure!(!is_link(&meta) && meta.is_dir(), "目录异常：{}", dir.display());
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let em = fs::symlink_metadata(&path)?;
            if is_link(&em) {
                continue;
            }
            if em.is_dir() {
                collect_regular_files(&path, out)?;
            } else if em.is_file() {
                out.push(path);
            }
        }
        Ok(())
    }

    fn prepare_asset_dir(
        spec: &VoiceAssetSpec,
        temp: &TempDirGuard,
        sub: &str,
        log: &impl Fn(String),
    ) -> Result<PathBuf> {
        let override_url = match env::var(spec.env_var) {
            Ok(v) => Some(v),
            Err(env::VarError::NotPresent) => None,
            Err(err) => return Err(err).with_context(|| format!("无法读取 {}", spec.env_var)),
        };
        let source = resolve_source(spec, override_url.as_deref())?;
        match source {
            AssetSource::LocalDir(dir) => {
                log(format!("使用本地{}目录：{}", spec.label, dir.display()));
                Ok(dir)
            }
            AssetSource::LocalArchive(archive) => {
                let extract_dir = temp.path().join(sub);
                log(format!("正在解压本地{}…", spec.label));
                extract_tar_safe(&archive, &extract_dir, spec.label)?;
                Ok(extract_dir)
            }
            AssetSource::HttpUrl(url) => {
                let archive = temp.path().join(spec.archive_name);
                download_to_file(&url, &archive, spec, log)?;
                let extract_dir = temp.path().join(sub);
                log(format!("正在解压{}…", spec.label));
                extract_tar_safe(&archive, &extract_dir, spec.label)?;
                Ok(extract_dir)
            }
        }
    }

    fn install_voice_assets_inner(
        data_dir: &Path,
        log: &impl Fn(String),
        before_runtime: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<VoiceAssetStatus> {
        let paths = VoiceAssetPaths::for_data_dir(data_dir);
        check_dest(&paths.root)?;
        fs::create_dir_all(&paths.root)?;

        let current = detect_voice_status(data_dir);
        let force_runtime = env::var_os(RUNTIME_SPEC.env_var).is_some_and(|v| !v.is_empty());
        let force_model = env::var_os(MODEL_SPEC.env_var).is_some_and(|v| !v.is_empty());

        let temp = TempDirGuard::new("typeriary-voice")?;

        if !current.runtime_installed || force_runtime {
            let extracted = prepare_asset_dir(&RUNTIME_SPEC, &temp, "runtime_ext", log)?;
            let mut files = Vec::new();
            collect_regular_files(&extracted, &mut files)?;
            let dlls: Vec<PathBuf> = files
                .into_iter()
                .filter(|p| {
                    p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
                })
                .collect();
            let has_api = dlls.iter().any(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(SHERPA_API_DLL))
            });
            let has_ort = dlls.iter().any(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(ONNXRUNTIME_DLL))
            });
            ensure!(
                has_api && has_ort,
                "运行时归档缺少 {SHERPA_API_DLL} 或 {ONNXRUNTIME_DLL}"
            );
            if let Some(cb) = before_runtime {
                cb();
            }
            check_dest(&paths.runtime_dir)?;
            fs::create_dir_all(&paths.runtime_dir)?;
            for dll in dlls {
                let name = dll.file_name().context("DLL 文件名无效")?;
                let dest = paths.runtime_dir.join(name);
                atomic_copy_file(&dll, &dest)?;
            }
            log("sherpa-onnx 运行时已就绪。".into());
        } else {
            log("sherpa-onnx 运行时已安装，跳过下载。".into());
        }

        if !current.model_installed || force_model {
            let extracted = prepare_asset_dir(&MODEL_SPEC, &temp, "model_ext", log)?;
            let mut files = Vec::new();
            collect_regular_files(&extracted, &mut files)?;
            let model_src = files
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(MODEL_INT8_FILE))
                })
                .or_else(|| {
                    files.iter().find(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case(MODEL_FP32_FILE))
                    })
                })
                .cloned()
                .context("语音模型归档缺少 model.int8.onnx / model.onnx")?;
            let tokens_src = files
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(TOKENS_FILE))
                })
                .cloned()
                .context("语音模型归档缺少 tokens.txt")?;

            check_dest(&paths.model_dir)?;
            fs::create_dir_all(&paths.model_dir)?;
            let model_name = model_src.file_name().context("模型文件名无效")?;
            atomic_copy_file(&model_src, &paths.model_dir.join(model_name))?;
            atomic_copy_file(&tokens_src, &paths.model_dir.join(TOKENS_FILE))?;
            log("SenseVoiceSmall int8 语音模型已就绪。".into());
        } else {
            log("SenseVoiceSmall 语音模型已安装，跳过下载。".into());
        }

        let status = detect_voice_status(data_dir);
        ensure!(status.ready, "安装完成后离线语音资产仍不完整");
        Ok(status)
    }

    // ---------------------------------------------------------------------
    // WinMM 16kHz Mono 16-bit PCM MicRecorder (RAM-only, zeroized)
    // ---------------------------------------------------------------------

    const CHUNK_SAMPLES: usize = 640; // 40ms @ 16kHz
    const NUM_BUFFERS: usize = 6; // 240ms ring

    pub struct MicRecorder {
        stop_flag: Arc<AtomicBool>,
        event: Arc<OwnedHandle>,
        worker: Option<JoinHandle<Zeroizing<Vec<f32>>>>,
        peak_bits: Arc<AtomicU64>,
    }

    impl MicRecorder {
        pub fn start(peak_bits: Arc<AtomicU64>) -> Result<Self> {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .context("无法创建录音同步事件")?;
            let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) });

            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
            let thread_event = Arc::clone(&event);
            let thread_stop = Arc::clone(&stop_flag);
            let thread_peak = Arc::clone(&peak_bits);

            let worker = thread::Builder::new()
                .name("Voice mic".into())
                .spawn(move || mic_capture_loop(thread_event, thread_stop, thread_peak, ready_tx))
                .context("无法启动麦克风采集线程")?;

            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    stop_flag,
                    event,
                    worker: Some(worker),
                    peak_bits,
                }),
                Ok(Err(err)) => {
                    let _ = worker.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = worker.join();
                    Err(anyhow!("麦克风采集线程异常退出"))
                }
            }
        }

        pub fn stop(mut self) -> Zeroizing<Vec<f32>> {
            self.finish()
        }

        fn finish(&mut self) -> Zeroizing<Vec<f32>> {
            self.stop_flag.store(true, Ordering::Release);
            let event_handle = windows::Win32::Foundation::HANDLE(
                std::os::windows::io::AsRawHandle::as_raw_handle(&*self.event),
            );
            let _ = unsafe { SetEvent(event_handle) };
            self.peak_bits
                .store(0f32.to_bits() as u64, Ordering::Relaxed);
            self.worker
                .take()
                .and_then(|h| h.join().ok())
                .unwrap_or_else(|| Zeroizing::new(Vec::new()))
        }
    }

    impl Drop for MicRecorder {
        fn drop(&mut self) {
            if self.worker.is_some() {
                let _ = self.finish();
            }
        }
    }

    struct WaveInGuard(HWAVEIN);
    impl Drop for WaveInGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = waveInClose(self.0);
            }
        }
    }

    fn drain_wave_buffer(
        buf: &mut [i16; CHUNK_SAMPLES],
        hdr: &WAVEHDR,
        samples: &mut Vec<f32>,
        peak_bits: &AtomicU64,
    ) {
        let count = (hdr.dwBytesRecorded as usize / size_of::<i16>()).min(CHUNK_SAMPLES);
        if count == 0 {
            return;
        }
        let mut sum_sq = 0.0f32;
        let mut max_abs = 0.0f32;
        for &raw in &buf[..count] {
            let s = raw as f32 / 32768.0;
            sum_sq += s * s;
            let a = s.abs();
            if a > max_abs {
                max_abs = a;
            }
            if samples.len() < MAX_AUDIO_SAMPLES {
                samples.push(s);
            }
        }
        let rms = (sum_sq / count as f32).sqrt();
        let level = (rms * 1.8).max(max_abs * 0.7).clamp(0.0, 1.0);
        peak_bits.store(level.to_bits() as u64, Ordering::Relaxed);
        buf.fill(0);
    }

    fn mic_capture_loop(
        event: Arc<OwnedHandle>,
        stop_flag: Arc<AtomicBool>,
        peak_bits: Arc<AtomicU64>,
        ready: mpsc::SyncSender<Result<()>>,
    ) -> Zeroizing<Vec<f32>> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: VOICE_SAMPLE_RATE,
            nAvgBytesPerSec: VOICE_SAMPLE_RATE * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let event_handle = windows::Win32::Foundation::HANDLE(
            std::os::windows::io::AsRawHandle::as_raw_handle(&*event),
        );
        let mut hwi = HWAVEIN::default();
        let mm = unsafe {
            waveInOpen(
                Some(&mut hwi),
                WAVE_MAPPER,
                &format,
                Some(event_handle.0 as usize),
                None,
                CALLBACK_EVENT,
            )
        };
        if mm != MMSYSERR_NOERROR {
            let _ = ready.send(Err(anyhow!("无法打开默认麦克风（错误码 {mm}）")));
            return Zeroizing::new(Vec::new());
        }
        let _close = WaveInGuard(hwi);

        let mut slots: Vec<(Box<[i16; CHUNK_SAMPLES]>, Box<WAVEHDR>)> = (0..NUM_BUFFERS)
            .map(|_| {
                let mut buf = Box::new([0i16; CHUNK_SAMPLES]);
                let hdr = Box::new(WAVEHDR {
                    lpData: windows::core::PSTR(buf.as_mut_ptr().cast::<u8>()),
                    dwBufferLength: (CHUNK_SAMPLES * size_of::<i16>()) as u32,
                    ..Default::default()
                });
                (buf, hdr)
            })
            .collect();

        for idx in 0..slots.len() {
            let res = unsafe {
                waveInPrepareHeader(hwi, &mut *slots[idx].1, size_of::<WAVEHDR>() as u32)
            };
            if res != MMSYSERR_NOERROR {
                for (_, p) in &mut slots[..idx] {
                    unsafe {
                        let _ = waveInUnprepareHeader(hwi, &mut **p, size_of::<WAVEHDR>() as u32);
                    }
                }
                let _ = ready.send(Err(anyhow!("初始化录音缓冲区失败（错误码 {res}）")));
                return Zeroizing::new(Vec::new());
            }
            let add_res = unsafe {
                waveInAddBuffer(hwi, &mut *slots[idx].1, size_of::<WAVEHDR>() as u32)
            };
            if add_res != MMSYSERR_NOERROR {
                unsafe {
                    let _ = waveInReset(hwi);
                }
                for (_, p) in &mut slots[..=idx] {
                    unsafe {
                        let _ = waveInUnprepareHeader(hwi, &mut **p, size_of::<WAVEHDR>() as u32);
                    }
                }
                let _ = ready.send(Err(anyhow!("排队录音缓冲区失败（错误码 {add_res}）")));
                return Zeroizing::new(Vec::new());
            }
        }

        let start_res = unsafe { waveInStart(hwi) };
        if start_res != MMSYSERR_NOERROR {
            unsafe {
                let _ = waveInReset(hwi);
            }
            for (_, p) in &mut slots {
                unsafe {
                    let _ = waveInUnprepareHeader(hwi, &mut **p, size_of::<WAVEHDR>() as u32);
                }
            }
            let _ = ready.send(Err(anyhow!("启动麦克风录音失败（错误码 {start_res}）")));
            return Zeroizing::new(Vec::new());
        }

        let _ = ready.send(Ok(()));
        let mut samples = Zeroizing::new(Vec::with_capacity(VOICE_SAMPLE_RATE as usize * 8));

        while !stop_flag.load(Ordering::Acquire) {
            let wait = unsafe { WaitForSingleObject(event_handle, 40) };
            if wait == WAIT_OBJECT_0 || !stop_flag.load(Ordering::Acquire) {
                for (buf, hdr) in &mut slots {
                    if (hdr.dwFlags & WHDR_DONE) != 0 {
                        drain_wave_buffer(buf, hdr, &mut samples, &peak_bits);
                        if !stop_flag.load(Ordering::Acquire) && samples.len() < MAX_AUDIO_SAMPLES {
                            hdr.dwBytesRecorded = 0;
                            hdr.dwFlags &= !WHDR_DONE;
                            unsafe {
                                let _ = waveInAddBuffer(
                                    hwi,
                                    &mut **hdr,
                                    size_of::<WAVEHDR>() as u32,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Stop cleanly so the active chunk completes without clipping the last syllable.
        unsafe {
            let _ = waveInStop(hwi);
        }
        for (buf, hdr) in &mut slots {
            if (hdr.dwFlags & WHDR_DONE) != 0 {
                drain_wave_buffer(buf, hdr, &mut samples, &peak_bits);
                hdr.dwBytesRecorded = 0;
            }
        }
        unsafe {
            let _ = waveInReset(hwi);
        }
        for (buf, hdr) in &mut slots {
            if hdr.dwBytesRecorded > 0 {
                drain_wave_buffer(buf, hdr, &mut samples, &peak_bits);
            }
            buf.fill(0);
            unsafe {
                let _ = waveInUnprepareHeader(hwi, &mut **hdr, size_of::<WAVEHDR>() as u32);
            }
        }
        peak_bits.store(0f32.to_bits() as u64, Ordering::Relaxed);
        samples
    }

    // ---------------------------------------------------------------------
    // Resident sherpa-onnx v2.0.4 C-API dynamic bindings
    // ---------------------------------------------------------------------

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxFeatureConfig {
        sample_rate: i32,
        feature_dim: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineCtcFstDecoderConfig {
        graph: *const std::ffi::c_char,
        max_active: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxHomophoneReplacerConfig {
        dict_dir: *const std::ffi::c_char,
        lexicon: *const std::ffi::c_char,
        rule_fsts: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxKaldiModelConfig {
        model_dir: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineTransducerModelConfig {
        encoder: *const std::ffi::c_char,
        decoder: *const std::ffi::c_char,
        joiner: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineParaformerModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineNemoEncDecCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineWhisperModelConfig {
        encoder: *const std::ffi::c_char,
        decoder: *const std::ffi::c_char,
        language: *const std::ffi::c_char,
        task: *const std::ffi::c_char,
        tail_paddings: i32,
        enable_token_timestamps: i32,
        enable_segment_timestamps: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineCanaryModelConfig {
        encoder: *const std::ffi::c_char,
        decoder: *const std::ffi::c_char,
        src_lang: *const std::ffi::c_char,
        tgt_lang: *const std::ffi::c_char,
        use_pnc: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineCohereTranscribeModelConfig {
        encoder: *const std::ffi::c_char,
        decoder: *const std::ffi::c_char,
        language: *const std::ffi::c_char,
        use_punct: i32,
        use_itn: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineFireRedAsrModelConfig {
        encoder: *const std::ffi::c_char,
        decoder: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineFireRedAsrCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineW2vBertCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineMoonshineModelConfig {
        preprocessor: *const std::ffi::c_char,
        encoder: *const std::ffi::c_char,
        uncached_decoder: *const std::ffi::c_char,
        cached_decoder: *const std::ffi::c_char,
        merged_decoder: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineTdnnModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineLMConfig {
        model: *const std::ffi::c_char,
        scale: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineSenseVoiceModelConfig {
        model: *const std::ffi::c_char,
        language: *const std::ffi::c_char,
        use_itn: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineDolphinModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineZipformerCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineWenetCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineOmnilingualAsrCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineFunASRNanoModelConfig {
        encoder_adaptor: *const std::ffi::c_char,
        llm: *const std::ffi::c_char,
        embedding: *const std::ffi::c_char,
        tokenizer: *const std::ffi::c_char,
        system_prompt: *const std::ffi::c_char,
        user_prompt: *const std::ffi::c_char,
        max_new_tokens: i32,
        temperature: f32,
        top_p: f32,
        seed: i32,
        language: *const std::ffi::c_char,
        itn: i32,
        hotwords: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineQwen3ASRModelConfig {
        conv_frontend: *const std::ffi::c_char,
        encoder: *const std::ffi::c_char,
        decoder: *const std::ffi::c_char,
        tokenizer: *const std::ffi::c_char,
        max_total_len: i32,
        max_new_tokens: i32,
        temperature: f32,
        top_p: f32,
        seed: i32,
        hotwords: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineMedAsrCtcModelConfig {
        model: *const std::ffi::c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineModelConfig {
        transducer: SherpaOnnxOfflineTransducerModelConfig,
        paraformer: SherpaOnnxOfflineParaformerModelConfig,
        nemo_ctc: SherpaOnnxOfflineNemoEncDecCtcModelConfig,
        whisper: SherpaOnnxOfflineWhisperModelConfig,
        tdnn: SherpaOnnxOfflineTdnnModelConfig,
        tokens: *const std::ffi::c_char,
        num_threads: i32,
        debug: i32,
        provider: *const std::ffi::c_char,
        model_type: *const std::ffi::c_char,
        modeling_unit: *const std::ffi::c_char,
        bpe_vocab: *const std::ffi::c_char,
        telespeech_ctc: *const std::ffi::c_char,
        sense_voice: SherpaOnnxOfflineSenseVoiceModelConfig,
        moonshine: SherpaOnnxOfflineMoonshineModelConfig,
        fire_red_asr: SherpaOnnxOfflineFireRedAsrModelConfig,
        dolphin: SherpaOnnxOfflineDolphinModelConfig,
        zipformer_ctc: SherpaOnnxOfflineZipformerCtcModelConfig,
        canary: SherpaOnnxOfflineCanaryModelConfig,
        wenet_ctc: SherpaOnnxOfflineWenetCtcModelConfig,
        omnilingual: SherpaOnnxOfflineOmnilingualAsrCtcModelConfig,
        medasr: SherpaOnnxOfflineMedAsrCtcModelConfig,
        funasr_nano: SherpaOnnxOfflineFunASRNanoModelConfig,
        fire_red_asr_ctc: SherpaOnnxOfflineFireRedAsrCtcModelConfig,
        qwen3_asr: SherpaOnnxOfflineQwen3ASRModelConfig,
        cohere_transcribe: SherpaOnnxOfflineCohereTranscribeModelConfig,
        w2v_bert_ctc: SherpaOnnxOfflineW2vBertCtcModelConfig,
        kaldi: SherpaOnnxKaldiModelConfig,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SherpaOnnxOfflineRecognizerConfig {
        feat_config: SherpaOnnxFeatureConfig,
        model_config: SherpaOnnxOfflineModelConfig,
        lm_config: SherpaOnnxOfflineLMConfig,
        decoding_method: *const std::ffi::c_char,
        max_active_paths: i32,
        hotwords_file: *const std::ffi::c_char,
        hotwords_score: f32,
        rule_fsts: *const std::ffi::c_char,
        rule_fars: *const std::ffi::c_char,
        blank_penalty: f32,
        hr: SherpaOnnxHomophoneReplacerConfig,
        ctc_fst_decoder_config: SherpaOnnxOfflineCtcFstDecoderConfig,
    }

    #[repr(C)]
    struct SherpaOnnxOfflineRecognizer {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct SherpaOnnxOfflineStream {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct SherpaOnnxOfflineRecognizerResult {
        text: *const std::ffi::c_char,
        timestamps: *mut f32,
        count: i32,
        tokens: *const std::ffi::c_char,
        tokens_arr: *const *const std::ffi::c_char,
        json: *const std::ffi::c_char,
        lang: *const std::ffi::c_char,
        emotion: *const std::ffi::c_char,
        event: *const std::ffi::c_char,
        durations: *mut f32,
        ys_log_probs: *mut f32,
        segment_timestamps: *const f32,
        segment_durations: *const f32,
        segment_texts: *const std::ffi::c_char,
        segment_texts_arr: *const *const std::ffi::c_char,
        segment_count: i32,
    }

    type FnCreateRecognizer = unsafe extern "C" fn(
        *const SherpaOnnxOfflineRecognizerConfig,
    ) -> *const SherpaOnnxOfflineRecognizer;
    type FnDestroyRecognizer = unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizer);
    type FnCreateStream =
        unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizer) -> *const SherpaOnnxOfflineStream;
    type FnDestroyStream = unsafe extern "C" fn(*const SherpaOnnxOfflineStream);
    type FnAcceptWaveform =
        unsafe extern "C" fn(*const SherpaOnnxOfflineStream, i32, *const f32, i32);
    type FnDecodeStream =
        unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizer, *const SherpaOnnxOfflineStream);
    type FnGetResult = unsafe extern "C" fn(
        *const SherpaOnnxOfflineStream,
    ) -> *const SherpaOnnxOfflineRecognizerResult;
    type FnDestroyResult = unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizerResult);
    type FnGetVersionStr = unsafe extern "C" fn() -> *const std::ffi::c_char;

    struct SherpaApi {
        create_recognizer: FnCreateRecognizer,
        destroy_recognizer: FnDestroyRecognizer,
        create_stream: FnCreateStream,
        destroy_stream: FnDestroyStream,
        accept_waveform: FnAcceptWaveform,
        decode_stream: FnDecodeStream,
        get_result: FnGetResult,
        destroy_result: FnDestroyResult,
        get_version_str: Option<FnGetVersionStr>,
    }

    unsafe fn load_sym<T: Copy>(module: HMODULE, name: &CStr) -> Result<T> {
        let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }
            .with_context(|| format!("sherpa-onnx 缺少符号 {}", name.to_string_lossy()))?;
        Ok(unsafe { std::mem::transmute_copy(&proc) })
    }

    unsafe fn load_optional_sym<T: Copy>(module: HMODULE, name: &CStr) -> Option<T> {
        let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }?;
        Some(unsafe { std::mem::transmute_copy(&proc) })
    }

    fn path_wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn file_stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
        let meta = fs::symlink_metadata(path).ok()?;
        if is_link(&meta) || !meta.is_file() {
            return None;
        }
        Some((meta.len(), meta.modified().ok()))
    }

    struct LoadedRecognizer {
        module: HMODULE,
        api: SherpaApi,
        recognizer: *const SherpaOnnxOfflineRecognizer,
        dll_stamp: Option<(u64, Option<SystemTime>)>,
        model_stamp: Option<(u64, Option<SystemTime>)>,
    }

    impl Drop for LoadedRecognizer {
        fn drop(&mut self) {
            if !self.recognizer.is_null() {
                unsafe { (self.api.destroy_recognizer)(self.recognizer) };
                self.recognizer = ptr::null();
            }
            if !self.module.is_invalid() {
                unsafe {
                    let _ = FreeLibrary(self.module);
                }
                self.module = HMODULE::default();
            }
        }
    }

    pub struct LocalAsrEngine {
        data_dir: PathBuf,
        loaded: Option<LoadedRecognizer>,
    }

    // All access is serialized through Mutex<LocalAsrEngine>.
    unsafe impl Send for LocalAsrEngine {}

    impl LocalAsrEngine {
        pub fn new(data_dir: PathBuf) -> Self {
            Self {
                data_dir,
                loaded: None,
            }
        }

        pub fn is_loaded(&self) -> bool {
            self.loaded.is_some()
        }

        pub fn unload(&mut self) {
            self.loaded = None;
        }

        pub fn version(&self) -> String {
            let Some(loaded) = &self.loaded else {
                return String::new();
            };
            let Some(get_ver) = loaded.api.get_version_str else {
                return String::new();
            };
            let ptr = unsafe { get_ver() };
            if ptr.is_null() {
                return String::new();
            }
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }

        pub fn ensure_loaded(&mut self) -> Result<()> {
            let paths = VoiceAssetPaths::for_data_dir(&self.data_dir);
            let dll_stamp = file_stamp(&paths.api_dll);
            let model_stamp = file_stamp(&paths.model_file);
            if let Some(loaded) = &self.loaded {
                if loaded.dll_stamp == dll_stamp && loaded.model_stamp == model_stamp {
                    return Ok(());
                }
                self.loaded = None;
            }
            let status = detect_voice_status(&self.data_dir);
            ensure!(status.ready, "尚未安装离线语音运行时或 SenseVoice 模型");

            let abs_dll = fs::canonicalize(&paths.api_dll)
                .unwrap_or_else(|_| paths.api_dll.clone());
            let wide_dll = path_wide(&abs_dll);
            let module = unsafe {
                LoadLibraryExW(
                    PCWSTR(wide_dll.as_ptr()),
                    None,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )
            }
            .or_else(|_| unsafe {
                LoadLibraryExW(
                    PCWSTR(wide_dll.as_ptr()),
                    None,
                    LOAD_WITH_ALTERED_SEARCH_PATH,
                )
            })
            .with_context(|| format!("无法加载 {}", abs_dll.display()))?;

            let api = unsafe {
                match (
                    load_sym::<FnCreateRecognizer>(module, c"SherpaOnnxCreateOfflineRecognizer"),
                    load_sym::<FnDestroyRecognizer>(module, c"SherpaOnnxDestroyOfflineRecognizer"),
                    load_sym::<FnCreateStream>(module, c"SherpaOnnxCreateOfflineStream"),
                    load_sym::<FnDestroyStream>(module, c"SherpaOnnxDestroyOfflineStream"),
                    load_sym::<FnAcceptWaveform>(module, c"SherpaOnnxAcceptWaveformOffline"),
                    load_sym::<FnDecodeStream>(module, c"SherpaOnnxDecodeOfflineStream"),
                    load_sym::<FnGetResult>(module, c"SherpaOnnxGetOfflineStreamResult"),
                    load_sym::<FnDestroyResult>(
                        module,
                        c"SherpaOnnxDestroyOfflineRecognizerResult",
                    ),
                ) {
                    (
                        Ok(create_recognizer),
                        Ok(destroy_recognizer),
                        Ok(create_stream),
                        Ok(destroy_stream),
                        Ok(accept_waveform),
                        Ok(decode_stream),
                        Ok(get_result),
                        Ok(destroy_result),
                    ) => SherpaApi {
                        create_recognizer,
                        destroy_recognizer,
                        create_stream,
                        destroy_stream,
                        accept_waveform,
                        decode_stream,
                        get_result,
                        destroy_result,
                        get_version_str: load_optional_sym::<FnGetVersionStr>(
                            module,
                            c"SherpaOnnxGetVersionStr",
                        ),
                    },
                    (a, b, c, d, e, f, g, h) => {
                        let _ = FreeLibrary(module);
                        return Err(a
                            .and(b)
                            .and(c)
                            .and(d)
                            .and(e)
                            .and(f)
                            .and(g)
                            .and(h)
                            .unwrap_err());
                    }
                }
            };

            let model_c = CString::new(paths.model_file.to_string_lossy().as_bytes())
                .context("模型路径包含空字节")?;
            let tokens_c = CString::new(paths.tokens_file.to_string_lossy().as_bytes())
                .context("词表路径包含空字节")?;
            let threads = thread::available_parallelism()
                .map_or(2, |n| n.get().clamp(2, 4)) as i32;

            let mut config: SherpaOnnxOfflineRecognizerConfig = unsafe { std::mem::zeroed() };
            config.feat_config = SherpaOnnxFeatureConfig {
                sample_rate: VOICE_SAMPLE_RATE as i32,
                feature_dim: 80,
            };
            config.model_config.tokens = tokens_c.as_ptr();
            config.model_config.num_threads = threads;
            config.model_config.debug = 0;
            config.model_config.provider = c"cpu".as_ptr();
            config.model_config.sense_voice = SherpaOnnxOfflineSenseVoiceModelConfig {
                model: model_c.as_ptr(),
                language: c"auto".as_ptr(),
                use_itn: 1,
            };
            config.decoding_method = c"greedy_search".as_ptr();

            let recognizer = unsafe { (api.create_recognizer)(&config) };
            if recognizer.is_null() {
                unsafe {
                    let _ = FreeLibrary(module);
                }
                return Err(anyhow!("创建 SenseVoice 离线识别器失败，请检查模型文件是否完整"));
            }

            self.loaded = Some(LoadedRecognizer {
                module,
                api,
                recognizer,
                dll_stamp,
                model_stamp,
            });
            Ok(())
        }

        pub fn transcribe(&mut self, samples: &[f32]) -> Result<String> {
            self.ensure_loaded()?;
            let loaded = self.loaded.as_ref().unwrap();
            let stream = unsafe { (loaded.api.create_stream)(loaded.recognizer) };
            ensure!(!stream.is_null(), "无法创建离线语音解码流");
            struct StreamGuard<'a>(&'a SherpaApi, *const SherpaOnnxOfflineStream);
            impl Drop for StreamGuard<'_> {
                fn drop(&mut self) {
                    unsafe { (self.0.destroy_stream)(self.1) };
                }
            }
            let _stream_guard = StreamGuard(&loaded.api, stream);

            let n = i32::try_from(samples.len()).context("音频长度超出限制")?;
            unsafe {
                (loaded.api.accept_waveform)(
                    stream,
                    VOICE_SAMPLE_RATE as i32,
                    samples.as_ptr(),
                    n,
                );
                (loaded.api.decode_stream)(loaded.recognizer, stream);
            }
            let result = unsafe { (loaded.api.get_result)(stream) };
            if result.is_null() {
                return Ok(String::new());
            }
            struct ResultGuard<'a>(&'a SherpaApi, *const SherpaOnnxOfflineRecognizerResult);
            impl Drop for ResultGuard<'_> {
                fn drop(&mut self) {
                    unsafe { (self.0.destroy_result)(self.1) };
                }
            }
            let _result_guard = ResultGuard(&loaded.api, result);
            let text_ptr = unsafe { (*result).text };
            if text_ptr.is_null() {
                return Ok(String::new());
            }
            let raw = unsafe { CStr::from_ptr(text_ptr) }.to_string_lossy();
            Ok(clean_sense_voice_text(&raw))
        }

        pub fn self_check(data_dir: &Path) -> Result<VoiceCheckResult> {
            let mut engine = Self::new(data_dir.to_owned());
            let load_start = Instant::now();
            engine.ensure_loaded()?;
            let load_ms = load_start.elapsed().as_millis() as u64;
            let version = engine.version();
            let decode_start = Instant::now();
            let _ = engine.transcribe(&vec![0.0f32; 8000])?;
            let decode_ms = decode_start.elapsed().as_millis() as u64;
            Ok(VoiceCheckResult {
                ok: true,
                version,
                load_ms,
                decode_ms,
            })
        }
    }

    impl Drop for LocalAsrEngine {
        fn drop(&mut self) {
            self.unload();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Cursor;

        #[test]
        fn sherpa_config_structs_are_nonzero_and_pointer_aligned() {
            assert!(size_of::<SherpaOnnxOfflineModelConfig>() > 0);
            assert!(size_of::<SherpaOnnxOfflineRecognizerConfig>() > 0);
            assert_eq!(std::mem::offset_of!(SherpaOnnxOfflineRecognizerResult, text), 0);
            assert_eq!(
                std::mem::align_of::<SherpaOnnxOfflineRecognizerConfig>(),
                std::mem::align_of::<*const u8>()
            );
        }

        #[test]
        fn voice_setup_installs_from_local_dirs_without_network() {
            let temp = TempDirGuard::new("typeriary-voice-test").unwrap();
            let data_dir = temp.path().join("data");
            let rt_src = temp.path().join("rt");
            let model_src = temp.path().join("model");
            fs::create_dir_all(&rt_src).unwrap();
            fs::create_dir_all(&model_src).unwrap();
            fs::write(rt_src.join(SHERPA_API_DLL), b"dll1").unwrap();
            fs::write(rt_src.join(ONNXRUNTIME_DLL), b"dll2").unwrap();
            fs::write(model_src.join(MODEL_INT8_FILE), b"model").unwrap();
            fs::write(model_src.join(TOKENS_FILE), b"tokens").unwrap();

            let extracted = temp.path().join("ext_rt");
            let mut files = Vec::new();
            fs::create_dir_all(&extracted).unwrap();
            fs::copy(rt_src.join(SHERPA_API_DLL), extracted.join(SHERPA_API_DLL)).unwrap();
            fs::copy(rt_src.join(ONNXRUNTIME_DLL), extracted.join(ONNXRUNTIME_DLL)).unwrap();
            collect_regular_files(&extracted, &mut files).unwrap();
            assert_eq!(files.len(), 2);

            let paths = VoiceAssetPaths::for_data_dir(&data_dir);
            atomic_copy_file(&rt_src.join(SHERPA_API_DLL), &paths.api_dll).unwrap();
            atomic_copy_file(&rt_src.join(ONNXRUNTIME_DLL), &paths.onnxruntime_dll).unwrap();
            atomic_copy_file(&model_src.join(MODEL_INT8_FILE), &paths.model_file).unwrap();
            atomic_copy_file(&model_src.join(TOKENS_FILE), &paths.tokens_file).unwrap();
            let status = detect_voice_status(&data_dir);
            assert!(status.ready);
            assert!(status.runtime_installed);
            assert!(status.model_installed);
            assert_eq!(status.runtime_size_bytes, 8);
            assert_eq!(status.model_size_bytes, 11);
        }

        #[test]
        fn download_to_file_succeeds_against_loopback_server() {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let addr = server.server_addr().to_ip().unwrap();
            let handle = thread::spawn(move || {
                if let Ok(req) = server.recv() {
                    let body = b"loopback-voice-payload";
                    let resp = tiny_http::Response::new(
                        tiny_http::StatusCode(200),
                        vec![],
                        Cursor::new(body),
                        Some(body.len()),
                        None,
                    );
                    let _ = req.respond(resp);
                }
            });
            let temp = TempDirGuard::new("typeriary-voice-dl").unwrap();
            let dest = temp.path().join("payload.bin");
            let spec = VoiceAssetSpec {
                label: "测试资产",
                env_var: "TYPERIARY_TEST_UNUSED",
                default_url: "",
                max_bytes: 1024,
                archive_name: "payload.bin",
            };
            let url = format!("http://{addr}/payload.bin");
            let logs = Mutex::new(Vec::new());
            download_to_file(&url, &dest, &spec, &|line| logs.lock().unwrap().push(line)).unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"loopback-voice-payload");
            handle.join().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_sense_voice_text_strips_tags_and_flattens_newlines() {
        assert_eq!(
            clean_sense_voice_text("<|zh|><|NEUTRAL|><|Speech|><|withitn|>你好，\r\n世界\t!"),
            "你好， 世界 !"
        );
        assert_eq!(clean_sense_voice_text("<|en|>Hello\0\u{07} world\n"), "Hello world");
        assert_eq!(clean_sense_voice_text("<|nospeech|>   "), "");
        assert_eq!(clean_sense_voice_text("  直接保留文本  "), "直接保留文本");
    }

    #[test]
    fn audio_has_speech_rejects_noise_dc_and_clicks_and_accepts_speech() {
        // Too short even if loud.
        assert!(!audio_has_speech(&vec![0.5; 1000]));
        // Pure silence / very low background noise.
        assert!(!audio_has_speech(&vec![0.001; 4800]));
        // Constant DC offset from cheap microphones.
        assert!(!audio_has_speech(&vec![0.05; 4800]));
        // Single-sample click / keyboard thump inside silence.
        let mut click = vec![0.0; 4800];
        click[1200] = 0.2;
        assert!(!audio_has_speech(&click));
        // Steady flat low-amplitude fan hum (±0.009, no modulation).
        let hum: Vec<f32> = (0..4800)
            .map(|i| 0.009 * (i as f32 * 0.15).sin())
            .collect();
        // Wait: verify amplitude/RMS of steady sine: peak 0.009 < MIN_FRAME_PEAK (0.015),
        // also test a steady square/hum right above RMS/peak gate with flat envelope.
        assert!(!audio_has_speech(&hum));
        let flat_hum: Vec<f32> = (0..4800)
            .map(|i| if (i / 10) % 2 == 0 { 0.016 } else { -0.016 })
            .collect();
        assert!(!audio_has_speech(&flat_hum));

        // Short soft speech burst (120 ms modulated burst inside silence).
        let mut soft_burst = vec![0.0; 4800];
        for (i, sample) in soft_burst[1200..3120].iter_mut().enumerate() {
            *sample = 0.025 * (i as f32 * 0.22).sin();
        }
        assert!(audio_has_speech(&soft_burst));

        // Continuous loud speech-level sine.
        let loud: Vec<f32> = (0..4800)
            .map(|i| 0.08 * (i as f32 * 0.18).sin())
            .collect();
        assert!(audio_has_speech(&loud));
    }

    #[test]
    fn validate_tar_entries_blocks_traversal_and_absolute_paths() {
        assert!(validate_tar_entries("./sherpa-onnx/lib/sherpa-onnx-c-api.dll\nfoo/bar.txt\n").is_ok());
        assert!(validate_tar_entries("../evil.dll\n").is_err());
        assert!(validate_tar_entries("dir/../../evil.dll\n").is_err());
        assert!(validate_tar_entries("/etc/passwd\n").is_err());
        assert!(validate_tar_entries("\\Windows\\System32\\x.dll\n").is_err());
        assert!(validate_tar_entries("C:\\temp\\x.dll\n").is_err());
    }

    #[test]
    fn detect_voice_status_distinguishes_missing_partial_and_ready() {
        let dir = std::env::temp_dir().join(format!(
            "typeriary-voice-status-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let s0 = detect_voice_status(&dir);
        assert!(!s0.ready && !s0.runtime_installed && !s0.model_installed);

        let rt = dir.join(VOICE_DIR_NAME).join(RUNTIME_DIR_NAME);
        fs::create_dir_all(&rt).unwrap();
        fs::write(rt.join(SHERPA_API_DLL), b"x").unwrap();
        fs::write(rt.join(ONNXRUNTIME_DLL), b"y").unwrap();
        let s1 = detect_voice_status(&dir);
        assert!(!s1.ready && s1.runtime_installed && !s1.model_installed);

        let md = dir.join(VOICE_DIR_NAME).join(MODEL_DIR_NAME);
        fs::create_dir_all(&md).unwrap();
        fs::write(md.join(MODEL_INT8_FILE), b"m").unwrap();
        fs::write(md.join(TOKENS_FILE), b"t").unwrap();
        let s2 = detect_voice_status(&dir);
        assert!(s2.ready && s2.runtime_installed && s2.model_installed);
        let _ = fs::remove_dir_all(&dir);
    }
}
