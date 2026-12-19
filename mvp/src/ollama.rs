use std::{
    env,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use ureq::{Agent, http::Uri};

#[derive(Clone, Copy, Serialize)]
pub struct ModelPreset {
    pub tag: &'static str,
    pub label: &'static str,
    pub size: &'static str,
    pub description: &'static str,
}

pub const QWEN_PRESETS: &[ModelPreset] = &[
    ModelPreset {
        tag: "qwen3.5:9b",
        label: "Qwen3.5 9B（推荐默认）",
        size: "~6.6 GB",
        description: "千问最新多模态开源模型，12-16GB 显存满速全载，中文复盘与结构化输出均衡",
    },
    ModelPreset {
        tag: "qwen4:35b-a3b",
        label: "Qwen4 35B-A3B（旗舰 MoE）",
        size: "~20 GB",
        description: "最新千问 4 开源 MoE 架构，仅 3B 激活参数，24GB 显存或 32GB 内存深度分析首选",
    },
    ModelPreset {
        tag: "qwen3.5:4b",
        label: "Qwen3.5 4B（轻量极速）",
        size: "~3.4 GB",
        description: "低显存/轻薄本秒级响应",
    },
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SystemMemoryHint {
    pub total_ram_mb: Option<u64>,
    pub recommended_preset: &'static str,
    pub advice: String,
}

fn recommend_preset_for_ram_mb(total_ram_mb: Option<u64>) -> &'static str {
    match total_ram_mb {
        Some(mb) if mb < 16 * 1024 => "qwen3.5:4b",
        Some(mb) if mb >= 32 * 1024 => "qwen4:35b-a3b",
        _ => "qwen3.5:9b",
    }
}

#[cfg(windows)]
fn total_physical_ram_mb() -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        dw_length: size_of::<MemoryStatusEx>() as u32,
        ..Default::default()
    };
    // The buffer has the layout and length required by GlobalMemoryStatusEx.
    let success = unsafe { GlobalMemoryStatusEx(&mut status) };
    (success != 0).then_some(status.ull_total_phys / (1024 * 1024))
}

pub fn detect_system_memory_hint() -> SystemMemoryHint {
    #[cfg(windows)]
    let total_ram_mb = total_physical_ram_mb();
    #[cfg(not(windows))]
    let total_ram_mb = None;
    let recommended_preset = recommend_preset_for_ram_mb(total_ram_mb);
    let memory = total_ram_mb.map_or_else(
        || "未能检测到本机物理内存".into(),
        |mb| format!("检测到本机物理内存为 {mb} MB"),
    );
    SystemMemoryHint {
        total_ram_mb,
        recommended_preset,
        advice: format!(
            "{memory}，如需在本机运行模型，建议选择 {recommended_preset}。无需下载本地模型权重，也可直接使用远程 OpenAI 兼容 API 或离线 Mock 模式。"
        ),
    }
}

#[derive(Serialize)]
pub struct OllamaStatus {
    pub installed: bool,
    pub exe_path: Option<PathBuf>,
    pub running: bool,
    pub installed_models: Vec<String>,
    pub presets: &'static [ModelPreset],
    pub hardware_hint: SystemMemoryHint,
}

pub fn find_ollama_exe() -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| [dir.join("ollama.exe"), dir.join("ollama")])
        .chain(
            env::var_os("LOCALAPPDATA")
                .map(|dir| PathBuf::from(dir).join("Programs/Ollama/ollama.exe")),
        )
        .chain(
            env::var_os("USERPROFILE")
                .map(|dir| PathBuf::from(dir).join("AppData/Local/Programs/Ollama/ollama.exe")),
        )
        .chain(env::var_os("ProgramFiles").map(|dir| PathBuf::from(dir).join("Ollama/ollama.exe")))
        .find(|file| file.is_file())
}

pub fn detect_ollama_status(base_url: &str) -> OllamaStatus {
    let exe_path = find_ollama_exe();
    let models = fetch_tags(base_url, Duration::from_secs(2)).ok();
    OllamaStatus {
        installed: exe_path.is_some(),
        exe_path,
        running: models.is_some(),
        installed_models: models.unwrap_or_default(),
        presets: QWEN_PRESETS,
        hardware_hint: detect_system_memory_hint(),
    }
}

pub(crate) fn parse_base_url(value: &str) -> Result<Uri> {
    let base = typeriary_poc_privacy_gateway::gateway::parse_http_url(value)
        .map_err(|_| anyhow::anyhow!("Ollama URL must be an HTTP(S) base URL without credentials, a query or a fragment"))?;
    ensure!(
        base.query().is_none() && !value.contains('#'),
        "Ollama URL must be an HTTP(S) base URL without credentials, a query or a fragment"
    );
    Ok(base)
}

fn fetch_tags(base_url: &str, timeout: Duration) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Tags {
        models: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        name: String,
    }

    let config = ollama_http_config(&parse_base_url(base_url)?)
        .timeout_global(Some(timeout))
        .build();
    let tags: Tags = Agent::new_with_config(config)
        .get(format!("{}/api/tags", base_url.trim_end_matches('/')))
        .call()?
        .body_mut()
        .read_json()?;
    Ok(tags.models.into_iter().map(|model| model.name).collect())
}

pub(crate) fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn ollama_http_config(base: &Uri) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    let config = Agent::config_builder().max_redirects(0);
    if base.host().is_some_and(is_loopback) {
        config.proxy(None)
    } else {
        config
    }
}

#[derive(Clone, Serialize)]
pub struct SetupJobState {
    pub running: bool,
    pub phase: &'static str,
    pub model: Option<String>,
    pub progress_pct: Option<u8>,
    pub status_message: String,
    pub error: Option<String>,
    pub logs: std::collections::VecDeque<String>,
}

impl Default for SetupJobState {
    fn default() -> Self {
        Self {
            running: false,
            phase: "idle",
            model: None,
            progress_pct: None,
            status_message: String::new(),
            error: None,
            logs: Default::default(),
        }
    }
}

#[derive(Default)]
pub struct SetupManager {
    job: Arc<SetupJob>,
}

#[derive(Default)]
struct SetupJob {
    state: Mutex<SetupJobState>,
    processes: Mutex<Processes>,
    stopped: AtomicBool,
}

#[derive(Default)]
struct Processes {
    serve: Option<ManagedChild>,
    #[cfg(windows)]
    installer: Option<Child>,
    #[cfg(windows)]
    installer_files: Option<InstallerFiles>,
}

#[cfg(windows)]
struct InstallerFiles(PathBuf);

#[cfg(windows)]
impl Drop for InstallerFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("OllamaSetup.exe"));
        let _ = std::fs::remove_dir(&self.0);
    }
}

impl SetupManager {
    pub fn state(&self) -> SetupJobState {
        self.job.state.lock().unwrap().clone()
    }

    pub fn start_one_click_setup(
        &self,
        model: String,
        base_url: String,
        on_complete: impl FnOnce() -> Result<()> + Send + 'static,
    ) -> Result<()> {
        ensure!(!model.trim().is_empty(), "model tag is required");
        parse_base_url(&base_url)?;
        self.job.check_open()?;
        let mut state = self.job.state.lock().unwrap();
        ensure!(!state.running, "Ollama setup is already running");
        *state = SetupJobState {
            running: true,
            phase: "installing_ollama",
            model: Some(model.clone()),
            status_message: "检查 Ollama 安装状态".into(),
            ..Default::default()
        };
        let job = Arc::clone(&self.job);
        if let Err(error) = thread::Builder::new()
            .name("Ollama setup".into())
            .spawn(move || {
                let result = job.run(&model, &base_url).and_then(|()| {
                    job.check_open()?;
                    on_complete().context("save selected Ollama model")
                });
                let mut state = job.state.lock().unwrap();
                state.running = false;
                match result {
                    Ok(()) => {
                        state.phase = "ready";
                        state.progress_pct = Some(100);
                        state.status_message = "模型已就绪".into();
                    }
                    Err(error) => {
                        state.phase = "error";
                        state.status_message = "模型配置失败".into();
                        state.error = Some(redact_url_credentials(&format!("{error:#}")));
                    }
                }
            })
        {
            state.running = false;
            state.phase = "error";
            state.error = Some(error.to_string());
            return Err(error).context("start Ollama setup worker");
        }
        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        self.job.stopped.store(true, Ordering::Relaxed);
        // Only processes started by this GUI are owned here.
        let mut processes = self.job.processes.lock().unwrap();
        #[cfg(windows)]
        if let Some(mut installer) = processes.installer.take() {
            let _ = installer.kill();
            let _ = installer.wait();
        }
        *processes = Processes::default();
    }
}

impl Drop for SetupManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl SetupJob {
    fn check_open(&self) -> Result<()> {
        ensure!(
            !self.stopped.load(Ordering::Relaxed),
            "Ollama setup was stopped"
        );
        Ok(())
    }

    fn log(&self, line: &str) {
        const MAX_LINES: usize = 200;
        let line = redact_url_credentials(line);
        let mut state = self.state.lock().unwrap();
        if state.logs.len() == MAX_LINES {
            state.logs.pop_front();
        }
        state.logs.push_back(
            line.chars()
                .filter(|c| !c.is_control() || *c == '\t')
                .take(2048)
                .collect(),
        );
    }

    fn phase(&self, phase: &'static str, message: &str) {
        let mut state = self.state.lock().unwrap();
        state.phase = phase;
        state.status_message = message.into();
    }

    fn run(self: &Arc<Self>, model: &str, base_url: &str) -> Result<()> {
        let base = parse_base_url(base_url)?;
        if fetch_tags(base_url, Duration::from_secs(2)).is_ok() {
            self.log("Ollama 服务已运行");
        } else {
            // Automatic spawning is limited to a local root URL. Existing services can use a proxy prefix.
            let host = base.host().unwrap_or_default();
            ensure!(
                is_loopback(host)
                    && base.scheme_str() == Some("http")
                    && base.path().trim_matches('/').is_empty(),
                "Ollama automatic startup requires a local HTTP URL; start the configured service first"
            );
            self.check_open()?;
            let installed_now = find_ollama_exe().is_none();
            if installed_now {
                self.install()?;
            }
            self.phase("starting_service", "等待 Ollama 服务");
            let running = if installed_now {
                self.wait_for_service(base_url, Duration::from_secs(4))?
            } else {
                fetch_tags(base_url, Duration::from_secs(2)).is_ok()
            };
            if running {
                self.log("Ollama 服务已运行");
            } else {
                let exe =
                    find_ollama_exe().context("Ollama executable not found after installation")?;
                self.start_serve(&exe, host, base.port_u16().unwrap_or(80))?;
                ensure!(
                    self.wait_for_service(base_url, Duration::from_secs(25))?,
                    "Ollama did not respond within 25 seconds"
                );
            }
        }
        self.check_open()?;
        self.phase("pulling_model", "等待模型下载进度");
        let error = match self.pull(model, base_url) {
            Err(error) if is_transient_pull_error(&error) => error,
            result => return result,
        };
        self.log(&format!("模型下载连接中断，2 秒后检查服务：{error:#}"));
        self.phase("pulling_model", "连接中断，正在检查 Ollama 服务");
        thread::sleep(Duration::from_secs(2));
        self.check_open()?;
        fetch_tags(base_url, Duration::from_secs(2)).with_context(|| {
            format!("Ollama service did not respond after the pull failed: {error:#}")
        })?;
        self.log("Ollama 服务仍在运行，重试模型下载（1/1）");
        self.phase("pulling_model", "正在重试模型下载");
        self.pull(model, base_url)
    }

    fn wait_for_service(&self, base_url: &str, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            self.check_open()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            if fetch_tags(base_url, remaining.min(Duration::from_secs(2))).is_ok() {
                return Ok(true);
            }
            thread::sleep(
                Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    fn start_serve(self: &Arc<Self>, exe: &Path, host: &str, port: u16) -> Result<()> {
        let mut command = quiet_command(exe);
        command
            .arg("serve")
            .env("OLLAMA_HOST", format!("{host}:{port}"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(dir) = exe.parent() {
            let path = env::var_os("PATH").unwrap_or_default();
            let path =
                env::join_paths(std::iter::once(dir.to_owned()).chain(env::split_paths(&path)))
                    .context("build the ollama serve PATH")?;
            command.env("PATH", path);
        }
        #[cfg(windows)]
        apply_windows_proxy(&mut command);

        let mut processes = self.processes.lock().unwrap();
        self.check_open()?;
        let mut serve = ManagedChild::spawn(&mut command).context("start ollama serve")?;
        let stderr = serve.child.stderr.take().unwrap();
        processes.serve = Some(serve);
        drop(processes);
        self.log_process_output(stderr, "ollama serve");
        Ok(())
    }

    fn pull(&self, model: &str, base_url: &str) -> Result<()> {
        self.check_open()?;
        let config = ollama_http_config(&parse_base_url(base_url)?)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .timeout_per_read(Some(Duration::from_secs(120)))
            .build();
        let response = Agent::new_with_config(config)
            .post(format!("{}/api/pull", base_url.trim_end_matches('/')))
            .send_json(serde_json::json!({"model": model, "stream": true}))
            .context("request Ollama model pull")?;
        let status_code = response.status();
        let mut reader = BufReader::new(response.into_body().into_reader());
        if !status_code.is_success() {
            let mut line = String::new();
            reader.take(64 * 1024).read_line(&mut line)?;
            if !line.trim().is_empty() {
                parse_pull_line(&line).with_context(|| format!("Ollama returned {status_code}"))?;
            }
            bail!("Ollama returned {status_code}");
        }
        let mut line = String::new();
        let mut last_status = String::new();
        loop {
            self.check_open()?;
            line.clear();
            let bytes = reader
                .by_ref()
                .take(64 * 1024)
                .read_line(&mut line)
                .context("read Ollama pull progress")?;
            if bytes == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Ollama ended the download stream before reporting success",
                )
                .into());
            }
            ensure!(bytes < 64 * 1024, "Ollama progress line exceeds 64 KiB");
            if line.trim().is_empty() {
                continue;
            }
            let (status, percent) = parse_pull_line(&line).map_err(|error| {
                if !line.ends_with('\n')
                    && error
                        .downcast_ref::<serde_json::Error>()
                        .is_some_and(serde_json::Error::is_eof)
                {
                    io::Error::new(io::ErrorKind::UnexpectedEof, error).into()
                } else {
                    error
                }
            })?;
            if !status.is_empty() && status != last_status {
                self.log(&status);
                last_status = status;
            }
            let mut state = self.state.lock().unwrap();
            state.status_message.clone_from(&last_status);
            if percent.is_some() {
                state.progress_pct = percent;
            }
            if last_status == "success" {
                return Ok(());
            }
        }
    }

    #[cfg(not(windows))]
    fn install(self: &Arc<Self>) -> Result<()> {
        bail!("automatic Ollama installation is available only on Windows")
    }

    #[cfg(windows)]
    fn install(self: &Arc<Self>) -> Result<()> {
        use std::{fs, io::Write};
        use typeriary_poc_privacy_gateway::vault::Vault;

        self.log("尝试通过 winget 安装 Ollama");
        let winget = self.run_installer(quiet_command(Path::new("winget.exe")).args([
            "install",
            "--id",
            "Ollama.Ollama",
            "-e",
            "--accept-source-agreements",
            "--accept-package-agreements",
            "--silent",
        ]));
        if winget.is_ok() && find_ollama_exe().is_some() {
            return Ok(());
        }
        if let Err(error) = winget {
            self.log(&format!("winget: {error:#}"));
        }
        self.check_open()?;
        self.log("从 Ollama 官网下载安装程序");
        let folder = env::temp_dir().join(format!(
            "typeriary-ollama-{}",
            hex::encode(Vault::generate_key().as_ref())
        ));
        let path = folder.join("OllamaSetup.exe");
        {
            let mut processes = self.processes.lock().unwrap();
            self.check_open()?;
            fs::create_dir(&folder).context("create temporary Ollama installer directory")?;
            processes.installer_files = Some(InstallerFiles(folder));
        }
        let result = (|| {
            let mut builder = Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(10)))
                .timeout_recv_response(Some(Duration::from_secs(60)))
                .timeout_per_read(Some(Duration::from_secs(60)))
                .timeout_global(Some(Duration::from_secs(30 * 60)))
                .https_only(true);
            if env::var_os("HTTPS_PROXY").is_none()
                && env::var_os("https_proxy").is_none()
                && let Some(raw) = windows_proxy_server()
                && let (_, Some(https_proxy)) = parse_windows_proxy_server(&raw)
                && let Ok(proxy) = ureq::Proxy::new(&https_proxy)
            {
                builder = builder.proxy(Some(proxy));
            }
            let config = builder.build();
            let response = Agent::new_with_config(config)
                .get("https://ollama.com/download/OllamaSetup.exe")
                .call()
                .context("download OllamaSetup.exe")?;
            let mut source = BufReader::new(response.into_body().into_reader());
            let mut file = {
                let _processes = self.processes.lock().unwrap();
                self.check_open()?;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?
            };
            loop {
                self.check_open()?;
                let bytes = source.fill_buf()?;
                if bytes.is_empty() {
                    break;
                }
                file.write_all(bytes)?;
                let count = bytes.len();
                source.consume(count);
            }
            file.sync_all()?;
            drop(file);
            verify_authenticode_signature(&path)
                .context("OllamaSetup.exe 数字签名校验失败，已中止安装")?;
            self.log("正在静默安装 Ollama");
            self.run_installer(quiet_command(&path).args([
                "/VERYSILENT",
                "/NORESTART",
                "/SUPPRESSMSGBOXES",
            ]))
            .context("run OllamaSetup.exe")
        })();
        self.processes.lock().unwrap().installer_files.take();
        result
    }

    #[cfg(windows)]
    fn run_installer(self: &Arc<Self>, command: &mut Command) -> Result<()> {
        // The installer can pass this environment to the desktop Ollama it launches.
        apply_windows_proxy(command);
        let (stdout, stderr) = {
            let mut processes = self.processes.lock().unwrap();
            self.check_open()?;
            ensure!(
                processes.installer.is_none(),
                "previous Ollama installer is still tracked"
            );
            // A Job Object here would also own the Ollama service launched by the installer.
            let mut child = command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let pipes = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
            processes.installer = Some(child);
            pipes
        };
        // If Ollama inherits an installer pipe, its reader can outlive the installer.
        self.log_process_output(stdout, "安装器");
        self.log_process_output(stderr, "安装器");
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let mut processes = self.processes.lock().unwrap();
            self.check_open()?;
            let child = processes.installer.as_mut().expect("installer was started");
            if let Some(status) = child.try_wait()? {
                processes.installer.take();
                ensure!(status.success(), "installer exited with {status}");
                return Ok(());
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                processes.installer.take();
                bail!("安装程序执行超时（超过 5 分钟）");
            }
            drop(processes);
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn log_process_output(
        self: &Arc<Self>,
        pipe: impl Read + Send + 'static,
        source: &'static str,
    ) {
        let job = Arc::downgrade(self);
        let result = thread::Builder::new()
            .name(format!("{source} log"))
            .spawn(move || {
                let log = |line: &[u8]| {
                    if let Some(job) = job.upgrade() {
                        let line = String::from_utf8_lossy(line);
                        job.log(&format!("{source}: {line}"));
                    }
                };
                let mut reader = BufReader::new(pipe);
                let mut line = Vec::new();
                while let Ok(bytes) = reader.fill_buf() {
                    if bytes.is_empty() {
                        break;
                    }
                    for byte in bytes {
                        if matches!(byte, b'\r' | b'\n') {
                            if !line.is_empty() {
                                log(&line);
                                line.clear();
                            }
                        } else if line.len() < 4096 {
                            line.push(*byte);
                        }
                    }
                    let count = bytes.len();
                    reader.consume(count);
                }
                if !line.is_empty() {
                    log(&line);
                }
            });
        if let Err(error) = result {
            self.log(&format!("无法读取 {source} 日志：{error}"));
        }
    }
}

fn redact_url_credentials(line: &str) -> String {
    let mut output = String::new();
    let mut rest = line;
    while let Some((prefix, tail)) = rest.split_once("://") {
        output.push_str(prefix);
        output.push_str("://");
        let authority = tail
            .split(|c: char| c.is_whitespace() || "/?#\"'".contains(c))
            .next()
            .unwrap_or_default();
        rest = if let Some((credentials, _)) = authority.rsplit_once('@') {
            output.push_str("[credential hidden]@");
            &tail[credentials.len() + 1..]
        } else {
            tail
        };
    }
    output.push_str(rest);
    output
}

fn is_transient_pull_error(error: &anyhow::Error) -> bool {
    fn transient_ureq(error: &ureq::Error) -> bool {
        match error {
            ureq::Error::ConnectionFailed | ureq::Error::Timeout(_) => true,
            ureq::Error::Io(error) => transient_io(error),
            _ => false,
        }
    }

    fn transient_io(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::TimedOut
        )
    }

    let connection_error = error.chain().any(|cause| {
        cause
            .downcast_ref::<ureq::Error>()
            .is_some_and(transient_ureq)
            || cause.downcast_ref::<io::Error>().is_some_and(|error| {
                transient_io(error)
                    || error
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
                        .is_some_and(transient_ureq)
            })
    });
    if connection_error {
        return true;
    }

    let message = error.root_cause().to_string();
    let Some(detail) = message.strip_prefix("Ollama pull: ") else {
        return false;
    };
    let detail = detail.to_ascii_lowercase();
    detail == "eof"
        || detail.ends_with(": eof")
        || [
            "unexpected eof",
            "connection reset",
            "connection refused",
            "connection aborted",
            "broken pipe",
            "i/o timeout",
            "tls handshake timeout",
        ]
        .iter()
        .any(|transient| detail.contains(transient))
}

fn parse_pull_line(line: &str) -> Result<(String, Option<u8>)> {
    #[derive(Deserialize)]
    struct PullLine {
        status: Option<String>,
        completed: Option<u64>,
        total: Option<u64>,
        error: Option<String>,
    }
    let event: PullLine =
        serde_json::from_str(line).context("invalid Ollama pull progress JSON")?;
    if let Some(error) = event.error {
        bail!("Ollama pull: {error}");
    }
    let progress = event
        .completed
        .zip(event.total)
        .and_then(|(completed, total)| {
            (total > 0)
                .then(|| ((u128::from(completed.min(total)) * 100) / u128::from(total)) as u8)
        });
    Ok((event.status.unwrap_or_default(), progress))
}

#[cfg(any(windows, test))]
pub(crate) fn parse_windows_proxy_server(raw: &str) -> (Option<String>, Option<String>) {
    fn proxy_url(value: &str, default_scheme: &str) -> Option<String> {
        let value = value.trim();
        (!value.is_empty()).then(|| {
            if value.contains("://") {
                value.to_owned()
            } else {
                format!("{default_scheme}://{value}")
            }
        })
    }

    let raw = raw.trim();
    if !raw.contains(['=', ';']) {
        let proxy = proxy_url(raw, "http");
        return (proxy.clone(), proxy);
    }

    let (mut http, mut https, mut socks) = (None, None, None);
    for (protocol, value) in raw.split(';').filter_map(|entry| entry.split_once('=')) {
        let protocol = protocol.trim();
        if protocol.eq_ignore_ascii_case("http") {
            http = proxy_url(value, "http");
        } else if protocol.eq_ignore_ascii_case("https") {
            https = proxy_url(value, "http");
        } else if protocol.eq_ignore_ascii_case("socks") {
            socks = proxy_url(value, "socks5h");
        }
    }
    (http.or_else(|| socks.clone()), https.or(socks))
}

#[cfg(windows)]
pub(crate) fn apply_windows_proxy(command: &mut Command) {
    let need_http = env::var_os("HTTP_PROXY").is_none();
    let need_https = env::var_os("HTTPS_PROXY").is_none();
    if (need_http || need_https)
        && let Some(raw) = windows_proxy_server()
    {
        let (http, https) = parse_windows_proxy_server(&raw);
        if need_http && let Some(http) = http {
            command.env("HTTP_PROXY", http);
        }
        if need_https && let Some(https) = https {
            command.env("HTTPS_PROXY", https);
        }
    }

    let mut no_proxy = env::var_os("NO_PROXY").unwrap_or_default();
    if !no_proxy.is_empty() {
        no_proxy.push(",");
    }
    no_proxy.push("127.0.0.1,localhost,::1");
    command.env("NO_PROXY", no_proxy);
}

#[cfg(windows)]
pub(crate) fn windows_proxy_server() -> Option<String> {
    use windows::{
        Win32::System::Registry::{
            HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
        },
        core::w,
    };

    let read = |name, flags, data, size: &mut u32| {
        // Each caller provides either a buffer of the stated size or None to query the size.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"),
                name,
                flags,
                None,
                data,
                Some(size),
            )
        }
        .is_ok()
    };
    let mut enabled = 0_u32;
    let mut size = size_of::<u32>() as u32;
    if !read(
        w!("ProxyEnable"),
        RRF_RT_REG_DWORD,
        Some((&raw mut enabled).cast()),
        &mut size,
    ) || enabled == 0
    {
        return None;
    }

    let value = w!("ProxyServer");
    if !read(value, RRF_RT_REG_SZ, None, &mut size) || size == 0 {
        return None;
    }
    let mut text = vec![0_u16; (size as usize).div_ceil(size_of::<u16>())];
    if !read(
        value,
        RRF_RT_REG_SZ,
        Some(text.as_mut_ptr().cast()),
        &mut size,
    ) {
        return None;
    }
    let end = text
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(text.len());
    String::from_utf16(&text[..end]).ok()
}

#[cfg(windows)]
fn verify_authenticode_signature(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{
            Foundation::{HWND, INVALID_HANDLE_VALUE},
            Security::WinTrust::{
                WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
                WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
                WTD_STATEACTION_VERIFY, WTD_UI_NONE, WinVerifyTrust,
            },
        },
        core::PCWSTR,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            HWND(INVALID_HANDLE_VALUE.0),
            &mut action,
            (&raw mut data).cast(),
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    let _ = unsafe {
        WinVerifyTrust(
            HWND(INVALID_HANDLE_VALUE.0),
            &mut action,
            (&raw mut data).cast(),
        )
    };
    ensure!(
        status == 0,
        "WinVerifyTrust rejected installer (status=0x{:08X})",
        status as u32
    );
    Ok(())
}

pub(crate) fn quiet_command(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

struct ManagedChild {
    child: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl ManagedChild {
    fn spawn(command: &mut Command) -> Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
            use windows::{
                Win32::{
                    Foundation::HANDLE,
                    System::JobObjects::{
                        AssignProcessToJobObject, CreateJobObjectW,
                        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                        JobObjectExtendedLimitInformation, SetInformationJobObject,
                    },
                },
                core::PCWSTR,
            };
            // The owned handle kills all members, including model runners, when closed.
            let job =
                unsafe { OwnedHandle::from_raw_handle(CreateJobObjectW(None, PCWSTR::null())?.0) };
            let handle = HANDLE(job.as_raw_handle());
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                )?
            };
            let mut child = command.spawn()?;
            if let Err(error) =
                unsafe { AssignProcessToJobObject(handle, HANDLE(child.as_raw_handle())) }
            {
                // A short-lived command can exit before assignment; keep its exit status and output.
                if !child.try_wait().is_ok_and(|status| status.is_some()) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error).context("attach child process to the Ollama job");
                }
            }
            Ok(Self {
                child,
                job: Some(job),
            })
        }
        #[cfg(not(windows))]
        Ok(Self {
            child: command.spawn()?,
        })
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tiny_http::{Method, Request, Response, Server};

    const MODEL: &str = "qwen4:35b-a3b";

    fn expect_request(server: &Server, method: Method, path: &str) -> Result<Request> {
        let request = server
            .recv_timeout(Duration::from_secs(6))?
            .with_context(|| format!("missing {method} {path}"))?;
        assert_eq!(request.method(), &method);
        assert_eq!(request.url(), path);
        Ok(request)
    }

    fn expect_tags(server: &Server) -> Result<()> {
        expect_request(server, Method::Get, "/api/tags")?
            .respond(Response::from_string(r#"{"models":[]}"#))?;
        Ok(())
    }

    fn expect_pull(server: &Server) -> Result<Request> {
        let mut request = expect_request(server, Method::Post, "/api/pull")?;
        let payload: Value = serde_json::from_reader(request.as_reader())?;
        assert_eq!(payload, json!({"model": MODEL, "stream": true}));
        Ok(request)
    }

    #[test]
    fn recommends_presets_at_physical_ram_boundaries() {
        for (ram, preset) in [
            (None, "qwen3.5:9b"),
            (Some(8192), "qwen3.5:4b"),
            (Some(16383), "qwen3.5:4b"),
            (Some(16384), "qwen3.5:9b"),
            (Some(32767), "qwen3.5:9b"),
            (Some(32768), "qwen4:35b-a3b"),
            (Some(65536), "qwen4:35b-a3b"),
        ] {
            assert_eq!(recommend_preset_for_ram_mb(ram), preset, "{ram:?}");
        }
    }

    #[test]
    fn memory_hint_describes_local_and_download_free_options() {
        let hint = detect_system_memory_hint();
        assert_eq!(
            hint.recommended_preset,
            recommend_preset_for_ram_mb(hint.total_ram_mb)
        );
        assert!(
            QWEN_PRESETS
                .iter()
                .any(|preset| preset.tag == hint.recommended_preset)
        );
        for detail in [
            hint.recommended_preset,
            "无需下载本地模型权重",
            "远程 OpenAI 兼容 API",
            "离线 Mock 模式",
        ] {
            assert!(hint.advice.contains(detail));
        }
    }

    #[test]
    fn parses_windows_proxy_server_formats() {
        let single = Some("http://127.0.0.1:7890".to_owned());
        let explicit = Some("http://127.0.0.1:7897".to_owned());
        let socks = Some("socks5h://127.0.0.1:7891".to_owned());
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890"),
            (single.clone(), single.clone())
        );
        assert_eq!(
            parse_windows_proxy_server("http://127.0.0.1:7897"),
            (explicit.clone(), explicit.clone())
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7897"),
            (single, explicit)
        );
        assert_eq!(
            parse_windows_proxy_server("socks=127.0.0.1:7891"),
            (socks.clone(), socks)
        );
        assert_eq!(parse_windows_proxy_server(""), (None, None));
    }

    #[test]
    fn parses_ollama_stream_progress_and_errors() -> Result<()> {
        assert_eq!(
            parse_pull_line(r#"{"status":"pulling manifest"}"#)?,
            ("pulling manifest".into(), None)
        );
        assert_eq!(
            parse_pull_line(r#"{"status":"pulling blob","completed":3,"total":4}"#)?.1,
            Some(75)
        );
        assert_eq!(
            parse_pull_line(r#"{"status":"pulling blob","completed":5,"total":4}"#)?.1,
            Some(100)
        );
        assert_eq!(
            parse_pull_line(r#"{"status":"pulling blob","completed":0,"total":0}"#)?.1,
            None
        );
        assert_eq!(
            parse_pull_line(r#"{"completed":3,"total":4}"#)?,
            (String::new(), Some(75))
        );
        assert!(
            parse_pull_line(r#"{"error":"disk full"}"#)
                .unwrap_err()
                .to_string()
                .contains("disk full")
        );
        let registry_disconnect = parse_pull_line(
            r#"{"error":"pull model manifest: Get https://registry.ollama.ai: EOF"}"#,
        )
        .unwrap_err();
        assert!(is_transient_pull_error(&registry_disconnect));
        Ok(())
    }

    #[test]
    fn detects_running_ollama_and_models() -> Result<()> {
        let server = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let url = format!("http://{}", server.server_addr());
        let state = thread::scope(|scope| {
            scope.spawn(|| {
                let request = server
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/api/tags");
                request
                    .respond(tiny_http::Response::from_string(
                        r#"{"models":[{"name":"qwen3.5:9b","model":"qwen3.5:9b"}]}"#,
                    ))
                    .unwrap();
            });
            detect_ollama_status(&url)
        });
        assert!(state.running);
        assert_eq!(state.installed_models, ["qwen3.5:9b"]);
        assert_eq!(state.presets.len(), 3);
        assert_eq!(state.hardware_hint, detect_system_memory_hint());
        let serialized = serde_json::to_value(&state)?;
        assert_eq!(
            serialized["hardware_hint"],
            json!({
                "total_ram_mb": state.hardware_hint.total_ram_mb,
                "recommended_preset": state.hardware_hint.recommended_preset,
                "advice": state.hardware_hint.advice,
            })
        );
        Ok(())
    }

    #[test]
    fn pulls_model_with_progress_and_statusless_heartbeats() -> Result<()> {
        let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let url = format!("http://{}", server.server_addr());
        let job = SetupJob::default();
        thread::scope(|scope| -> Result<()> {
            let mock = scope.spawn(|| -> Result<()> {
                expect_pull(&server)?.respond(
                    Response::from_string(concat!(
                        "{\"status\":\"pulling manifest\"}\n",
                        "{\"status\":\"pulling blob\"}\n",
                        "{\"completed\":3,\"total\":4}\n",
                        "{\"status\":\"\"}\n",
                        "{}\n",
                        "{\"status\":\"success\"}\n",
                    ))
                    .with_chunked_threshold(0),
                )?;
                Ok(())
            });
            let result = job.pull(MODEL, &url);
            mock.join().unwrap()?;
            result
        })?;

        let state = job.state.lock().unwrap();
        assert_eq!(state.status_message, "success");
        assert_eq!(state.progress_pct, Some(75));
        assert_eq!(state.logs, ["pulling manifest", "pulling blob", "success"]);
        Ok(())
    }

    #[test]
    fn reports_ollama_error_without_retrying() -> Result<()> {
        let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let url = format!("http://{}", server.server_addr());
        let job = Arc::new(SetupJob::default());
        let result = thread::scope(|scope| -> Result<()> {
            let mock = scope.spawn(|| -> Result<()> {
                expect_tags(&server)?;
                expect_pull(&server)?.respond(Response::from_string(concat!(
                    "{\"status\":\"pulling blob\"}\n",
                    "{}\n",
                    "{\"status\":\"success\",\"error\":\"disk full\"}\n",
                )))?;
                Ok(())
            });
            let result = job.run(MODEL, &url);
            mock.join().unwrap()?;
            result
        });
        assert_eq!(result.unwrap_err().to_string(), "Ollama pull: disk full");
        let state = job.state.lock().unwrap();
        assert_eq!(state.status_message, "pulling blob");
        assert_eq!(state.logs, ["Ollama 服务已运行", "pulling blob"]);
        Ok(())
    }

    #[test]
    fn retries_once_after_the_first_pull_stream_ends_early() -> Result<()> {
        let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let url = format!("http://{}", server.server_addr());
        let job = Arc::new(SetupJob::default());
        thread::scope(|scope| -> Result<()> {
            let mock = scope.spawn(|| -> Result<()> {
                expect_tags(&server)?;
                expect_pull(&server)?.respond(
                    Response::from_string("{\"status\":\"pulling manifest\"}\n")
                        .with_chunked_threshold(0),
                )?;
                expect_tags(&server)?;
                expect_pull(&server)?
                    .respond(Response::from_string("{\"status\":\"success\"}\n"))?;
                Ok(())
            });
            let result = job.run(MODEL, &url);
            mock.join().unwrap()?;
            result
        })?;
        let state = job.state.lock().unwrap();
        assert_eq!(state.status_message, "success");
        assert!(
            state
                .logs
                .iter()
                .any(|log| log.contains("before reporting success"))
        );
        assert_eq!(
            state
                .logs
                .iter()
                .filter(|log| log.contains("重试模型下载（1/1）"))
                .count(),
            1
        );
        Ok(())
    }
}
