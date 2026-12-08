use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

#[cfg(windows)]
use crate::rime_pipe::RimeTelemetry;
use crate::{
    config::{RimeFuzzyConfig, atomic_write},
    rime::{
        PROCESSOR, RIME_LUA_SCRIPT, patch_schema_custom_yaml, patch_schema_fuzzy_yaml,
        unpatch_schema_custom_yaml, yaml_entry,
    },
};

const PLUGIN: &str = "lua/typeriary_capture.lua";
const DEFAULT_SCHEMAS: &[&str] = &[
    "luna_pinyin_simp",
    "luna_pinyin",
    "rime_ice",
    "double_pinyin",
];

#[derive(Serialize)]
pub struct RimeStatus {
    pub weasel_installed: bool,
    pub deployer_path: Option<PathBuf>,
    pub user_dir: PathBuf,
    pub plugin_deployed: bool,
    pub patched_schemas: Vec<String>,
    pub detected_schemas: Vec<String>,
    pub pipe_listening: bool,
    pub events_received: u64,
    pub last_event_ms: u64,
}

#[cfg(windows)]
pub fn detect_rime_status(telemetry: &RimeTelemetry) -> RimeStatus {
    let (user_dir, deployer_path) = windows_setup::locations();
    let telemetry = telemetry.snapshot();
    RimeStatus {
        weasel_installed: deployer_path.is_some(),
        deployer_path,
        plugin_deployed: user_dir.join(PLUGIN).is_file(),
        patched_schemas: patched_schemas(&user_dir),
        detected_schemas: detected_schemas(&user_dir),
        user_dir,
        pipe_listening: telemetry.pipe_listening,
        events_received: telemetry.events_received,
        last_event_ms: telemetry.last_event_ms,
    }
}

#[derive(Debug, Serialize)]
pub struct RimeActionResult {
    pub user_dir: PathBuf,
    pub updated_schemas: Vec<String>,
    pub lua_changed: bool,
    pub redeployed: bool,
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn schema_id(value: &str) -> Option<&str> {
    let id = value.split('#').next()?.trim().trim_matches(['\'', '"']);
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(id)
}

fn schema_list(yaml: &str) -> (bool, BTreeSet<String>) {
    let mut declared = false;
    let mut indent = None;
    let mut schemas = BTreeSet::new();
    for line in yaml.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let spaces = line.len() - line.trim_start().len();
        let entry = yaml_entry(trimmed);
        if let Some(("schema_list", value)) = entry {
            declared = true;
            indent = Some(spaces);
            // Accept flow-style lists containing the same schema mappings.
            for mapping in value.split('{').skip(1) {
                if let Some(("schema", id)) = mapping.split('}').next().and_then(yaml_entry)
                    && let Some(id) = schema_id(id)
                {
                    schemas.insert(id.to_owned());
                }
            }
            continue;
        }
        if let Some(start) = indent {
            if spaces < start || (spaces == start && !trimmed.starts_with('-')) {
                indent = None;
            } else if let Some(("schema", id)) =
                yaml_entry(trimmed.trim_start_matches('-').trim_start())
                && let Some(id) = schema_id(id)
            {
                schemas.insert(id.to_owned());
            }
        }
        if let Some((key, id)) = entry
            && key.starts_with("schema_list/")
            && let Some(id) = schema_id(id.trim_start_matches("{schema:").trim_end_matches('}'))
        {
            schemas.insert(id.to_owned());
        }
    }
    (declared, schemas)
}

fn user_schemas(yaml: &str) -> BTreeSet<String> {
    let (_, mut schemas) = schema_list(yaml);
    let mut history_indent = None;
    for line in yaml.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let spaces = line.len() - line.trim_start().len();
        let Some((key, value)) = yaml_entry(trimmed) else {
            continue;
        };
        if history_indent.is_some_and(|indent| spaces <= indent) {
            history_indent = None;
        }
        if key == "schema_access_time" {
            history_indent = Some(spaces);
        } else if let Some(id) = match key {
            "previously_selected_schema" | "last_selected_schema" => schema_id(value),
            _ if history_indent.is_some() => schema_id(key),
            _ => None,
        } {
            schemas.insert(id.to_owned());
        }
    }
    schemas
}

fn detected_schemas(user_dir: &Path) -> Vec<String> {
    let (overridden, mut schemas) = fs::read_to_string(user_dir.join("default.custom.yaml"))
        .ok()
        .map(|yaml| schema_list(&yaml))
        .unwrap_or_default();
    if !overridden {
        for file in ["default.yaml", "build/default.yaml"] {
            if let Ok(yaml) = fs::read_to_string(user_dir.join(file)) {
                let (declared, defaults) = schema_list(&yaml);
                schemas.extend(defaults);
                if declared {
                    break;
                }
            }
        }
    }
    if let Ok(yaml) = fs::read_to_string(user_dir.join("user.yaml")) {
        schemas.extend(user_schemas(&yaml));
    }
    if let Ok(files) = fs::read_dir(user_dir) {
        schemas.extend(files.flatten().filter_map(|file| {
            let name = file.file_name();
            schema_id(name.to_str()?.strip_suffix(".schema.yaml")?).map(str::to_owned)
        }));
    }
    if schemas.is_empty() {
        return DEFAULT_SCHEMAS.iter().map(|id| (*id).to_owned()).collect();
    }
    schemas.into_iter().collect()
}

fn custom_schema(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_suffix(".custom.yaml")
}

#[cfg(any(windows, test))]
fn patched_schemas(user_dir: &Path) -> Vec<String> {
    let mut patched: Vec<_> = fs::read_dir(user_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|file| {
            let path = file.path();
            let schema = custom_schema(&path)?;
            fs::read_to_string(&path)
                .ok()?
                .contains(PROCESSOR)
                .then(|| schema.to_owned())
        })
        .collect();
    patched.sort();
    patched
}

pub fn deploy_plugin_to(
    user_dir: &Path,
    deployer: Option<&Path>,
    extra_schemas: &[String],
) -> Result<RimeActionResult> {
    deploy_plugin_with_fuzzy_to(
        user_dir,
        deployer,
        extra_schemas,
        &RimeFuzzyConfig::default(),
    )
}

pub fn deploy_plugin_with_fuzzy_to(
    user_dir: &Path,
    deployer: Option<&Path>,
    extra_schemas: &[String],
    fuzzy: &RimeFuzzyConfig,
) -> Result<RimeActionResult> {
    let mut targets = detected_schemas(user_dir);
    for schema in extra_schemas {
        ensure!(schema_id(schema) == Some(schema), "invalid RIME schema ID");
        targets.push(schema.clone());
    }
    targets.sort();
    targets.dedup();

    // Prepare every patch before writing, so unsupported YAML cannot leave a partial setup.
    let mut patches = Vec::new();
    for schema in targets {
        let path = user_dir.join(format!("{schema}.custom.yaml"));
        let previous = read_optional(&path)?;
        let (yaml, _) = patch_schema_custom_yaml(previous.as_deref());
        ensure!(
            yaml.contains(PROCESSOR),
            "unsupported patch mapping in {}",
            path.display()
        );
        let (yaml, _) = patch_schema_fuzzy_yaml(&yaml, &schema, fuzzy);
        if previous.as_deref() != Some(yaml.as_str()) {
            patches.push((schema, path, yaml));
        }
    }
    let lua = user_dir.join(PLUGIN);
    let lua_changed = read_optional(&lua)?.as_deref() != Some(RIME_LUA_SCRIPT);
    if lua_changed {
        atomic_write(&lua, RIME_LUA_SCRIPT.as_bytes(), true).context("write RIME Lua plugin")?;
    }
    let mut updated_schemas = Vec::new();
    for (schema, path, yaml) in patches {
        atomic_write(&path, yaml.as_bytes(), true)
            .with_context(|| format!("patch {}", path.display()))?;
        updated_schemas.push(schema);
    }
    finish_action(user_dir, deployer, updated_schemas, lua_changed)
}

pub fn uninstall_plugin_from(user_dir: &Path, deployer: Option<&Path>) -> Result<RimeActionResult> {
    let files = match fs::read_dir(user_dir) {
        Ok(files) => Some(files),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("list RIME user directory"),
    };
    let mut updated_schemas = Vec::new();
    for file in files.into_iter().flatten() {
        let path = file?.path();
        let Some(schema) = custom_schema(&path).filter(|_| path.is_file()) else {
            continue;
        };
        let Some(old) = read_optional(&path)? else {
            continue;
        };
        let (yaml, changed) = unpatch_schema_custom_yaml(&old);
        if changed {
            match yaml {
                Some(yaml) => atomic_write(&path, yaml.as_bytes(), true)?,
                None => {
                    fs::remove_file(&path)?;
                }
            }
            updated_schemas.push(schema.to_owned());
        }
    }
    updated_schemas.sort();
    let lua_changed = match fs::remove_file(user_dir.join(PLUGIN)) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("remove RIME Lua plugin"),
    };
    finish_action(user_dir, deployer, updated_schemas, lua_changed)
}

fn finish_action(
    user_dir: &Path,
    deployer: Option<&Path>,
    updated_schemas: Vec<String>,
    lua_changed: bool,
) -> Result<RimeActionResult> {
    let redeployed = if let Some(deployer) = deployer.filter(|path| path.is_file()) {
        #[cfg(windows)]
        {
            windows_setup::redeploy(deployer)?;
            true
        }
        #[cfg(not(windows))]
        anyhow::bail!(
            "Weasel deployment is available only on Windows: {}",
            deployer.display()
        )
    } else {
        false
    };
    Ok(RimeActionResult {
        user_dir: user_dir.to_owned(),
        updated_schemas,
        lua_changed,
        redeployed,
    })
}

#[cfg(windows)]
pub use windows_setup::{RimeInstallManager, RimeSetupAction, deploy_plugin, uninstall_plugin};

#[cfg(windows)]
mod windows_setup {
    use super::*;
    use std::{
        env,
        io::{Read, Write},
        os::windows::{ffi::OsStringExt, process::CommandExt},
        process::{Command, Stdio},
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    use typeriary_poc_privacy_gateway::vault::Vault;
    use windows::{
        Win32::System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS,
                RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY,
                RegGetValueW,
            },
            Threading::CREATE_NO_WINDOW,
        },
        core::{PCWSTR, w},
    };

    fn registry_path(root: HKEY, key: PCWSTR, view: REG_ROUTINE_FLAGS) -> Option<PathBuf> {
        let mut buffer = vec![0u16; 32_768];
        let mut size = (buffer.len() * size_of::<u16>()) as u32;
        unsafe {
            RegGetValueW(
                root,
                w!("Software\\Rime\\Weasel"),
                key,
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | view,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        }
        .ok()
        .ok()?;
        let len = buffer.iter().position(|&unit| unit == 0)?;
        (len > 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])))
    }

    pub(super) fn locations() -> (PathBuf, Option<PathBuf>) {
        let views = [
            REG_ROUTINE_FLAGS(0),
            RRF_SUBKEY_WOW6464KEY,
            RRF_SUBKEY_WOW6432KEY,
        ];
        let user_dir = views
            .into_iter()
            .find_map(|view| registry_path(HKEY_CURRENT_USER, w!("RimeUserDir"), view))
            .unwrap_or_else(|| {
                env::var_os("APPDATA")
                    .filter(|path| !path.is_empty())
                    .map_or_else(
                        || PathBuf::from("Rime"),
                        |dir| PathBuf::from(dir).join("Rime"),
                    )
            });
        let registered = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
            .into_iter()
            .flat_map(|root| views.map(move |view| registry_path(root, w!("WeaselRoot"), view)))
            .flatten()
            .map(|root| root.join("WeaselDeployer.exe"))
            .find(|exe| exe.is_file());
        let deployer = registered.or_else(|| {
            ["ProgramFiles", "ProgramFiles(x86)"]
                .into_iter()
                .filter_map(env::var_os)
                .filter_map(|path| fs::read_dir(PathBuf::from(path).join("Rime")).ok())
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name();
                    let version = name
                        .to_str()?
                        .strip_prefix("weasel-")?
                        .split('.')
                        .map(|part| part.parse::<u32>().unwrap_or(0))
                        .collect::<Vec<_>>();
                    let exe = entry.path().join("WeaselDeployer.exe");
                    exe.is_file().then_some((version, exe))
                })
                .max()
                .map(|(_, path)| path)
        });
        (user_dir, deployer)
    }

    fn quiet_command(exe: &Path) -> Command {
        let mut command = Command::new(exe);
        command
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null());
        command
    }

    pub(super) fn redeploy(deployer: &Path) -> Result<()> {
        let mut command = quiet_command(deployer);
        if let Some(dir) = deployer.parent() {
            command.current_dir(dir);
        }
        let status = command
            .arg("/deploy")
            .status()
            .with_context(|| format!("execute {} /deploy", deployer.display()))?;
        ensure!(
            status.success(),
            "WeaselDeployer /deploy exited with {status}"
        );
        Ok(())
    }

    pub fn deploy_plugin(
        extra_schemas: &[String],
        fuzzy: &RimeFuzzyConfig,
    ) -> Result<RimeActionResult> {
        let (user_dir, deployer) = locations();
        deploy_plugin_with_fuzzy_to(&user_dir, deployer.as_deref(), extra_schemas, fuzzy)
    }

    pub fn uninstall_plugin() -> Result<RimeActionResult> {
        let (user_dir, deployer) = locations();
        uninstall_plugin_from(&user_dir, deployer.as_deref())
    }

    #[derive(Clone, Copy, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum RimeSetupAction {
        Install,
        Deploy,
        Uninstall,
    }

    #[derive(Clone, Default, Serialize)]
    pub struct RimeSetupJob {
        pub running: bool,
        pub action: Option<RimeSetupAction>,
        pub logs: Vec<String>,
        pub error: Option<String>,
    }

    #[derive(Default)]
    pub struct RimeInstallManager {
        job: Arc<Mutex<RimeSetupJob>>,
    }

    impl RimeInstallManager {
        pub fn state(&self) -> RimeSetupJob {
            self.job.lock().unwrap().clone()
        }

        pub fn start(
            &self,
            action: RimeSetupAction,
            extra_schemas: Vec<String>,
            fuzzy: RimeFuzzyConfig,
        ) -> Result<()> {
            let mut job = self.job.lock().unwrap();
            ensure!(!job.running, "a RIME setup operation is already running");
            *job = RimeSetupJob {
                running: true,
                action: Some(action),
                ..Default::default()
            };
            let shared = Arc::clone(&self.job);
            let worker = thread::Builder::new()
                .name("RIME setup".into())
                .spawn(move || {
                    let log = |line: String| shared.lock().unwrap().logs.push(line);
                    let result = match action {
                        RimeSetupAction::Install => install(&log, &fuzzy),
                        RimeSetupAction::Deploy => {
                            log("正在部署小狼毫采集插件…".into());
                            deploy_plugin(&extra_schemas, &fuzzy)
                        }
                        RimeSetupAction::Uninstall => {
                            log("正在卸载小狼毫采集插件…".into());
                            uninstall_plugin()
                        }
                    };
                    let mut job = shared.lock().unwrap();
                    job.running = false;
                    match result {
                        Ok(result) => {
                            job.logs
                                .push(format!("RIME 用户目录  {}", result.user_dir.display()));
                            if !result.updated_schemas.is_empty() {
                                job.logs.push(format!(
                                    "已更新方案  {}",
                                    result.updated_schemas.join("、")
                                ));
                            }
                            job.logs.push(if result.redeployed {
                                "小狼毫已重新部署。".into()
                            } else {
                                "文件操作完成，检测到小狼毫后可重新部署。".into()
                            });
                        }
                        Err(error) => job.error = Some(format!("{error:#}")),
                    }
                });
            if let Err(error) = worker {
                job.running = false;
                job.error = Some(error.to_string());
                return Err(error).context("start RIME setup worker");
            }
            Ok(())
        }
    }

    fn install(log: &impl Fn(String), fuzzy: &RimeFuzzyConfig) -> Result<RimeActionResult> {
        if locations().1.is_none() {
            let args = [
                "install",
                "--id",
                "Rime.Weasel",
                "-e",
                "--accept-source-agreements",
                "--accept-package-agreements",
                "--silent",
            ];
            log(format!("winget {}", args.join(" ")));
            let files = InstallLogs::new()?;
            let mut stdout = files.open("stdout")?;
            let mut stderr = files.open("stderr")?;
            // Keep the installer independent of GUI and daemon lifetime.
            let mut child = quiet_command(Path::new("winget.exe"))
                .args(args)
                .stdout(files.writer("stdout")?)
                .stderr(files.writer("stderr")?)
                .spawn()
                .context("start winget.exe")?;
            let status = loop {
                let status = child.try_wait().context("wait for winget.exe")?;
                stdout.drain(status.is_some(), log)?;
                stderr.drain(status.is_some(), log)?;
                if let Some(status) = status {
                    break status;
                }
                thread::sleep(Duration::from_millis(150));
            };
            log(format!("winget 退出状态  {status}"));
            ensure!(status.success(), "winget exited with {status}");
            ensure!(
                locations().1.is_some(),
                "winget completed but WeaselDeployer.exe was not found"
            );
        } else {
            log("已检测到小狼毫。".into());
        }
        log("正在部署小狼毫采集插件…".into());
        deploy_plugin(&[], fuzzy)
    }

    struct InstallLogs(PathBuf);

    impl InstallLogs {
        fn new() -> Result<Self> {
            let dir = env::temp_dir().join(format!(
                "typeriary-rime-{}",
                hex::encode(Vault::generate_key().as_ref())
            ));
            fs::create_dir(&dir)?;
            Ok(Self(dir))
        }

        fn open(&self, name: &'static str) -> Result<LogReader> {
            let path = self.0.join(name);
            fs::File::create_new(&path)?.flush()?;
            Ok(LogReader {
                name,
                file: fs::File::open(path)?,
                pending: Vec::new(),
            })
        }

        fn writer(&self, name: &str) -> Result<fs::File> {
            Ok(fs::OpenOptions::new().write(true).open(self.0.join(name))?)
        }
    }

    impl Drop for InstallLogs {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("stdout"));
            let _ = fs::remove_file(self.0.join("stderr"));
            let _ = fs::remove_dir(&self.0);
        }
    }

    struct LogReader {
        name: &'static str,
        file: fs::File,
        pending: Vec<u8>,
    }

    impl LogReader {
        fn drain(&mut self, finished: bool, log: &impl Fn(String)) -> Result<()> {
            self.file.read_to_end(&mut self.pending)?;
            let complete = if finished {
                self.pending.len()
            } else {
                self.pending
                    .iter()
                    .rposition(|&byte| matches!(byte, b'\n' | b'\r'))
                    .map_or(0, |i| i + 1)
            };
            let lines = String::from_utf8_lossy(&self.pending[..complete]);
            for line in lines
                .split(['\n', '\r'])
                .filter(|line| !line.trim().is_empty())
            {
                log(format!("{}  {line}", self.name));
            }
            self.pending.drain(..complete);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rime::{FUZZY_PATCH_MARKER, PATCH_MARKER},
        test_support::ScratchDir,
    };

    #[test]
    fn discovers_enabled_and_previously_selected_schemas() -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("default.custom.yaml"),
            "patch:\n  schema_list:\n    - schema: rime_ice\n    - schema: 'double_pinyin' # user choice\n",
        )?;
        fs::write(
            dir.path().join("default.yaml"),
            "schema_list:\n  - schema: default_only\n",
        )?;
        fs::write(
            dir.path().join("user.yaml"),
            "var:\n  previously_selected_schema: luna_pinyin\n  schema_access_time:\n    wubi86: 123\n  last_build_time: 200\n",
        )?;
        fs::write(
            dir.path().join("custom.schema.yaml"),
            "schema:\n  schema_id: custom\n",
        )?;
        assert_eq!(
            detected_schemas(dir.path()),
            [
                "custom",
                "double_pinyin",
                "luna_pinyin",
                "rime_ice",
                "wubi86"
            ]
        );
        Ok(())
    }

    #[test]
    fn deployment_is_idempotent_and_uninstall_restores_custom_yaml() -> Result<()> {
        let dir = ScratchDir::new()?;
        let schema = dir.path().join("rime_ice.custom.yaml");
        let original =
            "# user settings\r\npatch:\r\n  \"engine/processors/@next\": lua_processor@custom\r\n";
        fs::write(
            dir.path().join("default.yaml"),
            "schema_list: [{schema: rime_ice}, {schema: luna_pinyin}]\n",
        )?;
        fs::write(&schema, original)?;
        assert!(deploy_plugin_to(dir.path(), None, &["../outside".into()]).is_err());
        let first = deploy_plugin_to(dir.path(), None, &[])?;
        assert_eq!(first.updated_schemas, ["luna_pinyin", "rime_ice"]);
        assert!(first.lua_changed);
        assert_eq!(
            fs::read_to_string(dir.path().join(PLUGIN))?,
            RIME_LUA_SCRIPT
        );
        assert!(fs::read_to_string(&schema)?.contains(FUZZY_PATCH_MARKER));
        assert_eq!(patched_schemas(dir.path()), first.updated_schemas);
        let second = deploy_plugin_to(dir.path(), None, &[])?;
        assert!(!second.lua_changed && second.updated_schemas.is_empty());
        let removed = uninstall_plugin_from(dir.path(), None)?;
        assert_eq!(removed.updated_schemas, first.updated_schemas);
        assert!(removed.lua_changed);
        assert_eq!(fs::read_to_string(&schema)?, original);
        assert!(!dir.path().join("luna_pinyin.custom.yaml").exists());
        assert!(!dir.path().join(PLUGIN).exists());
        let repeated = uninstall_plugin_from(dir.path(), None)?;
        assert!(!repeated.lua_changed && repeated.updated_schemas.is_empty());
        fs::remove_dir(dir.path().join("lua"))?;
        Ok(())
    }

    #[test]
    fn fuzzy_deployment_respects_schema_and_can_be_disabled() -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("default.yaml"),
            "schema_list: [{schema: luna_pinyin}, {schema: luna_pinyin_simp}, {schema: double_pinyin}, {schema: wubi86}]\n",
        )?;
        let pinyin = ["luna_pinyin", "luna_pinyin_simp"];
        let schemas = ["double_pinyin", "luna_pinyin", "luna_pinyin_simp", "wubi86"];
        let schema_path = |id: &str| dir.path().join(format!("{id}.custom.yaml"));
        let deployed = deploy_plugin_to(dir.path(), None, &[])?;
        assert_eq!(deployed.updated_schemas, schemas);
        for id in schemas {
            let yaml = fs::read_to_string(schema_path(id))?;
            assert!(yaml.contains(PATCH_MARKER), "{id}");
            assert_eq!(
                yaml.contains(FUZZY_PATCH_MARKER),
                pinyin.contains(&id),
                "{id}"
            );
        }

        let fuzzy = RimeFuzzyConfig {
            enabled: false,
            ..Default::default()
        };
        let disabled = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert_eq!(disabled.updated_schemas, pinyin);
        for id in schemas {
            let yaml = fs::read_to_string(schema_path(id))?;
            assert!(yaml.contains(PATCH_MARKER), "{id}");
            assert!(!yaml.contains(FUZZY_PATCH_MARKER), "{id}");
        }
        let repeated = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert!(repeated.updated_schemas.is_empty());

        assert_eq!(
            deploy_plugin_to(dir.path(), None, &[])?.updated_schemas,
            pinyin
        );
        let uninstalled = uninstall_plugin_from(dir.path(), None)?;
        assert_eq!(uninstalled.updated_schemas, schemas);
        for id in schemas {
            assert!(!schema_path(id).exists(), "{id}");
        }
        Ok(())
    }
}
