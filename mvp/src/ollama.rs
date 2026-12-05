use std::{
    env,
    io::{self, BufRead, BufReader},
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

#[derive(Serialize)]
pub struct OllamaStatus {
    pub installed: bool,
    pub exe_path: Option<PathBuf>,
    pub running: bool,
    pub installed_models: Vec<String>,
    pub presets: &'static [ModelPreset],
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
    }
}

pub(crate) fn parse_base_url(value: &str) -> Result<Uri> {
    let base: Uri = value.parse().context("invalid Ollama URL")?;
    ensure!(
        matches!(base.scheme_str(), Some("http" | "https"))
            && base
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            && base.query().is_none()
            && !value.contains('#'),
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

    parse_base_url(base_url)?;
    let config = Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(timeout))
        .build();
    let tags: Tags = Agent::new_with_config(config)
        .get(format!("{}/api/tags", base_url.trim_end_matches('/')))
        .call()?
        .body_mut()
        .read_json()?;
    Ok(tags.models.into_iter().map(|model| model.name).collect())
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
    installer: Option<ManagedChild>,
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
                        state.error = Some(format!("{error:#}"));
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
        let running = fetch_tags(base_url, Duration::from_secs(2)).is_ok();
        if !running {
            // Automatic spawning is limited to a local root URL. Existing services can use a proxy prefix.
            let host = base.host().unwrap_or_default();
            ensure!(
                matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
                    && base.scheme_str() == Some("http")
                    && base.path().trim_matches('/').is_empty(),
                "Ollama automatic startup requires a local HTTP URL; start the configured service first"
            );
            self.check_open()?;
            if find_ollama_exe().is_none() {
                self.install()?;
            }
            self.phase("starting_service", "等待 Ollama 服务");
            let exe =
                find_ollama_exe().context("Ollama executable not found after installation")?;
            // The standard Windows installer may have started the service itself.
            if fetch_tags(base_url, Duration::from_secs(2)).is_err() {
                let mut processes = self.processes.lock().unwrap();
                self.check_open()?;
                processes.serve = Some(
                    ManagedChild::spawn(
                        quiet_command(&exe)
                            .arg("serve")
                            .env(
                                "OLLAMA_HOST",
                                format!("{host}:{}", base.port_u16().unwrap_or(80)),
                            )
                            .stdout(Stdio::null())
                            .stderr(Stdio::null()),
                    )
                    .context("start ollama serve")?,
                );
            }
            let deadline = Instant::now() + Duration::from_secs(25);
            loop {
                self.check_open()?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero(),
                    "Ollama did not respond within 25 seconds"
                );
                if fetch_tags(base_url, remaining.min(Duration::from_secs(2))).is_ok() {
                    break;
                }
                thread::sleep(
                    Duration::from_millis(500)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        } else {
            self.log("Ollama 服务已运行");
        }
        self.check_open()?;
        self.phase("pulling_model", "等待模型下载进度");
        self.pull(model, base_url)
    }

    fn pull(&self, model: &str, base_url: &str) -> Result<()> {
        let config = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(30 * 60)))
            .timeout_recv_body(Some(Duration::from_secs(30 * 60)))
            .build();
        let response = Agent::new_with_config(config)
            .post(format!("{}/api/pull", base_url.trim_end_matches('/')))
            .send_json(serde_json::json!({"name": model, "stream": true}))
            .context("request Ollama model pull")?;
        let status_code = response.status();
        let mut reader = BufReader::new(response.into_body().into_reader());
        if !status_code.is_success() {
            let mut line = String::new();
            use io::Read;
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
            use io::Read;
            let bytes = reader.by_ref().take(64 * 1024).read_line(&mut line)?;
            if bytes == 0 {
                bail!("Ollama ended the download stream before reporting success");
            }
            ensure!(bytes < 64 * 1024, "Ollama progress line exceeds 64 KiB");
            if line.trim().is_empty() {
                continue;
            }
            let (status, percent) = parse_pull_line(&line)?;
            if status != last_status {
                self.log(&status);
                last_status.clone_from(&status);
            }
            let done = status == "success";
            let mut state = self.state.lock().unwrap();
            state.status_message = status;
            if percent.is_some() {
                state.progress_pct = percent;
            }
            if done {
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
            let config = Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(10)))
                .timeout_global(Some(Duration::from_secs(30 * 60)))
                .https_only(true)
                .build();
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
            drop(file);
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
        let (stdout, stderr) = {
            let mut processes = self.processes.lock().unwrap();
            self.check_open()?;
            let mut child =
                ManagedChild::spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
            let pipes = (
                child.child.stdout.take().unwrap(),
                child.child.stderr.take().unwrap(),
            );
            processes.installer = Some(child);
            pipes
        };
        thread::scope(|scope| {
            scope.spawn(|| self.read_installer_log(stdout));
            scope.spawn(|| self.read_installer_log(stderr));
            let result = loop {
                let mut processes = self.processes.lock().unwrap();
                let Some(child) = processes.installer.as_mut() else {
                    break self.check_open();
                };
                match child.child.try_wait() {
                    Ok(Some(status)) if status.success() => break Ok(()),
                    Ok(Some(status)) => {
                        break Err(anyhow::anyhow!("installer exited with {status}"));
                    }
                    Err(error) => break Err(error.into()),
                    Ok(None) => {}
                }
                drop(processes);
                thread::sleep(Duration::from_millis(100));
            };
            // Close inherited pipes before joining the readers, including descendants of the installer.
            self.processes.lock().unwrap().installer.take();
            result
        })
    }

    #[cfg(windows)]
    fn read_installer_log(&self, pipe: impl io::Read) {
        let mut reader = BufReader::new(pipe);
        let mut line = Vec::new();
        while let Ok(bytes) = reader.fill_buf() {
            if bytes.is_empty() {
                break;
            }
            for byte in bytes {
                if matches!(byte, b'\r' | b'\n') {
                    if !line.is_empty() {
                        self.log(&String::from_utf8_lossy(&line));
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
            self.log(&String::from_utf8_lossy(&line));
        }
    }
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
    Ok((
        event
            .status
            .context("Ollama pull progress is missing status")?,
        progress,
    ))
}

fn quiet_command(exe: &Path) -> Command {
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
        assert!(
            parse_pull_line(r#"{"error":"disk full"}"#)
                .unwrap_err()
                .to_string()
                .contains("disk full")
        );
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
        Ok(())
    }
}
