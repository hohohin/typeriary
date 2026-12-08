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
        PROCESSOR, RIME_CORRECTOR_LUA_SCRIPT, RIME_LUA_SCRIPT, insert_schema_patch,
        patch_schema_corrector_yaml, patch_schema_custom_yaml, patch_schema_fuzzy_yaml,
        patch_schema_punct_yaml, patch_value_offset, unpatch_schema_custom_yaml, yaml_entry,
    },
};

const PLUGIN: &str = "lua/typeriary_capture.lua";
const CORRECTOR_PLUGIN: &str = "lua/typeriary_corrector.lua";
const DEFAULT_SCHEMAS: &[&str] = &[
    "luna_pinyin_simp",
    "luna_pinyin",
    "rime_ice",
    "double_pinyin",
];

#[derive(Serialize)]
pub struct RimeStatus {
    pub weasel_installed: bool,
    pub rime_ice_installed: bool,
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
        rime_ice_installed: user_dir.join("rime_ice.schema.yaml").is_file(),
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
        let trimmed = line.split('#').next().unwrap_or_default().trim();
        if trimmed.is_empty() {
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
            } else if let Some(id) = schema_mapping_id(trimmed) {
                schemas.insert(id.to_owned());
            }
        }
        if let Some((key, id)) = entry
            && key.starts_with("schema_list/")
        {
            for mapping in id.split('{').skip(1) {
                if let Some(id) = schema_mapping_id(mapping) {
                    schemas.insert(id.to_owned());
                }
            }
            if let Some(id) = schema_id(id) {
                schemas.insert(id.to_owned());
            }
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

const ICE_DEFAULT_CUSTOM: &str = r#"patch:
  schema_list:
    - schema: rime_ice
    - schema: luna_pinyin_simp
  "key_binder/bindings/+":
    - { when: has_menu, accept: bracketleft, send: Page_Up }
    - { when: has_menu, accept: bracketright, send: Page_Down }
"#;

fn schema_mapping_id(entry: &str) -> Option<&str> {
    let entry = entry
        .trim()
        .trim_start_matches('-')
        .trim()
        .trim_start_matches('{')
        .trim();
    let entry = entry.split(['}', ',']).next().unwrap_or_default();
    let (key, id) = yaml_entry(entry)?;
    (key == "schema").then(|| schema_id(id)).flatten()
}

pub fn ensure_rime_ice_default_custom(existing: Option<&str>) -> String {
    merge_ice_default_custom(existing).unwrap_or_else(|| existing.unwrap_or_default().to_owned())
}

fn merge_ice_default_custom(existing: Option<&str>) -> Option<String> {
    let Some(yaml) = existing else {
        return Some(ICE_DEFAULT_CUSTOM.into());
    };
    let mut updated = yaml.to_owned();
    if schema_list(yaml).1.contains("rime_ice") {
        return Some(updated);
    }
    if let Some(pos) = patch_value_offset(yaml, "schema_list") {
        let tail = &yaml[pos..];
        let mut value = tail.trim_start();
        while value.starts_with('#') {
            value = value
                .split_once('\n')
                .map_or("", |(_, rest)| rest.trim_start());
        }
        if let Some(list) = value.strip_prefix('[') {
            // Ignore comments while looking through an inline or multi-line flow list.
            let contents = list
                .lines()
                .map(|line| line.split('#').next().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            if let Some((items, _)) = contents.split_once(']') {
                if !items
                    .split('{')
                    .skip(1)
                    .any(|e| schema_mapping_id(e) == Some("rime_ice"))
                {
                    let delimiter = if items.trim().is_empty() { "" } else { ", " };
                    updated.insert_str(
                        yaml.len() - list.len(),
                        &format!("{{schema: rime_ice}}{delimiter}"),
                    );
                }
                return Some(updated);
            }
            return None;
        }
        let header = tail.lines().next().unwrap_or_default().trim();
        if header.is_empty() || header.starts_with('#') {
            let line_start = yaml[..pos].rfind('\n').map_or(0, |i| i + 1);
            let header = &yaml[line_start..pos];
            let indent = header.len() - header.trim_start().len();
            let end = pos + tail.find('\n').map_or(tail.len(), |i| i + 1);
            let first_child = yaml[end..]
                .lines()
                .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
                .take_while(|line| {
                    let spaces = line.len() - line.trim_start().len();
                    spaces > indent || (spaces == indent && line.trim_start().starts_with('-'))
                })
                .next();
            // A map here may contain Rime's __include or __patch. Add to the
            // resolved list via @before below instead of mixing YAML node types.
            if first_child.is_none_or(|line| line.trim_start().starts_with('-')) {
                let list_indent =
                    first_child.map_or(indent + 2, |line| line.len() - line.trim_start().len());
                let nl = if yaml.contains("\r\n") { "\r\n" } else { "\n" };
                let leading = if yaml[..end].ends_with('\n') { "" } else { nl };
                updated.insert_str(
                    end,
                    &format!("{leading}{}- schema: rime_ice{nl}", " ".repeat(list_indent)),
                );
                return Some(updated);
            }
        }
    }
    // Keep inherited schemes (and alias-based lists) by adding to the list in place.
    let mut key = String::from("schema_list/@before 0");
    while let Some(pos) = patch_value_offset(yaml, &key) {
        if schema_mapping_id(yaml[pos..].trim_start()) == Some("rime_ice") {
            return Some(updated);
        }
        key.push(' ');
    }
    let (yaml, inserted) =
        insert_schema_patch(yaml, &format!("\"{key}\": {{schema: rime_ice}}"), None);
    inserted.then_some(yaml)
}

#[cfg(any(windows, test))]
fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
            != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

#[cfg(any(windows, test))]
fn check_destination(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(
            !is_link(&meta),
            "目标是链接，无法安全更新 {}",
            path.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn copy_ice_assets(src: &Path, dest: &Path, root: bool) -> Result<()> {
    check_destination(dest)?;
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with('.')
            || lower.starts_with("readme")
            || lower.starts_with("license")
            || lower.ends_with(".custom.yaml")
            || lower.ends_with(".userdb")
            || matches!(lower.as_str(), "build" | "sync")
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if is_link(&meta) {
            continue;
        }
        let target = dest.join(name);
        if meta.is_dir() {
            if !root || matches!(name, "cn_dicts" | "en_dicts" | "opencc" | "lua") {
                copy_ice_assets(&path, &target, false)?;
            }
        } else if meta.is_file() {
            if root
                && !(name.ends_with(".schema.yaml")
                    || name.ends_with(".dict.yaml")
                    || (name.starts_with("symbols_") && name.ends_with(".yaml"))
                    || name == "custom_phrase.txt")
            {
                continue;
            }
            check_destination(&target)?;
            if name == "custom_phrase.txt" && target.exists() {
                continue;
            }
            atomic_write(&target, &fs::read(&path)?, name != "custom_phrase.txt")
                .with_context(|| format!("无法复制 {}", target.display()))?;
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn install_ice_files(repo: &Path, user_dir: &Path) -> Result<()> {
    for file in ["rime_ice.schema.yaml", "rime_ice.dict.yaml"] {
        let meta = fs::symlink_metadata(repo.join(file))
            .with_context(|| format!("下载内容缺少 {file}"))?;
        ensure!(
            meta.is_file() && !is_link(&meta),
            "下载的 {file} 不是常规文件"
        );
    }
    check_destination(user_dir)?;
    let path = user_dir.join("default.custom.yaml");
    check_destination(&path)?;
    let previous = read_optional(&path)?;
    let updated = merge_ice_default_custom(previous.as_deref())
        .context("无法安全更新 default.custom.yaml 中的 patch，请检查配置格式")?;
    copy_ice_assets(repo, user_dir, true)?;
    if previous.as_deref() != Some(&updated) {
        atomic_write(&path, updated.as_bytes(), previous.is_some())
            .context("无法更新 default.custom.yaml")?;
    }
    Ok(())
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
        let (yaml, _) = patch_schema_corrector_yaml(&yaml, &schema, fuzzy.smart_corrector);
        let (yaml, _) = patch_schema_punct_yaml(&yaml, fuzzy.direct_punct);
        if previous.as_deref() != Some(yaml.as_str()) {
            patches.push((schema, path, yaml));
        }
    }
    let mut lua_changed = false;
    for (name, script) in [
        (PLUGIN, RIME_LUA_SCRIPT),
        (CORRECTOR_PLUGIN, RIME_CORRECTOR_LUA_SCRIPT),
    ] {
        let lua = user_dir.join(name);
        if read_optional(&lua)?.as_deref() != Some(script) {
            atomic_write(&lua, script.as_bytes(), true).with_context(|| format!("write {name}"))?;
            lua_changed = true;
        }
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
    let mut lua_changed = false;
    for name in [PLUGIN, CORRECTOR_PLUGIN] {
        match fs::remove_file(user_dir.join(name)) {
            Ok(()) => lua_changed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("remove {name}")),
        }
    }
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
        #[serde(rename = "install_ice")]
        InstallRimeIce,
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
                        RimeSetupAction::InstallRimeIce => install_rime_ice(&log, &fuzzy),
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

    fn install_rime_ice(
        log: &impl Fn(String),
        fuzzy: &RimeFuzzyConfig,
    ) -> Result<RimeActionResult> {
        let (user_dir, deployer) = locations();
        ensure!(deployer.is_some(), "请先安装小狼毫，再安装雾凇拼音。");
        let files = InstallLogs::new().context("无法创建雾凇拼音临时目录")?;
        let repo = files.0.join("rime-ice");
        log("正在从 GitHub 下载雾凇拼音…".into());
        let mut stderr = files.open("stderr")?;
        let mut child = quiet_command(Path::new("git.exe"))
            .args([
                "clone",
                "--depth",
                "1",
                "https://github.com/iDvel/rime-ice.git",
            ])
            .arg(&repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdout(Stdio::null())
            .stderr(files.writer("stderr")?)
            .spawn()
            .context("无法启动 git.exe，请确认 Git 已安装并在 PATH 中")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        loop {
            let status = child.try_wait();
            if let Ok(Some(status)) = status {
                stderr.drain(true, log)?;
                ensure!(
                    status.success(),
                    "雾凇拼音下载失败（{status}），请检查网络并查看部署日志。"
                );
                break;
            }
            if status.is_err() || std::time::Instant::now() >= deadline {
                // Git for Windows runs HTTPS and index-pack in child processes.
                let _ = quiet_command(Path::new("taskkill.exe"))
                    .args(["/PID", &child.id().to_string(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = child.kill();
                let _ = child.wait();
                if let Err(err) = status {
                    return Err(err).context("无法获取 Git 下载状态");
                }
                anyhow::bail!("雾凇拼音下载超时（180 秒），请检查 GitHub 连接后重试。");
            }
            thread::sleep(Duration::from_millis(100));
        }
        log("正在更新方案和词库…".into());
        install_ice_files(&repo, &user_dir)?;
        log("正在应用拼音设置并重新部署小狼毫…".into());
        deploy_plugin(&["rime_ice".into()], fuzzy)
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
            let _ = fs::remove_dir_all(&self.0);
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
        rime::{CORRECTOR_PATCH_MARKER, FUZZY_PATCH_MARKER, PATCH_MARKER, PUNCT_PATCH_MARKER},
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
        assert_eq!(
            fs::read_to_string(dir.path().join(CORRECTOR_PLUGIN))?,
            RIME_CORRECTOR_LUA_SCRIPT
        );
        let yaml = fs::read_to_string(&schema)?;
        assert!(yaml.contains(CORRECTOR_PATCH_MARKER) && yaml.contains(PUNCT_PATCH_MARKER));
        assert!(!yaml.contains(FUZZY_PATCH_MARKER));
        assert_eq!(patched_schemas(dir.path()), first.updated_schemas);
        let second = deploy_plugin_to(dir.path(), None, &[])?;
        assert!(!second.lua_changed && second.updated_schemas.is_empty());
        let removed = uninstall_plugin_from(dir.path(), None)?;
        assert_eq!(removed.updated_schemas, first.updated_schemas);
        assert!(removed.lua_changed);
        assert_eq!(fs::read_to_string(&schema)?, original);
        assert!(!dir.path().join("luna_pinyin.custom.yaml").exists());
        assert!(!dir.path().join(PLUGIN).exists());
        assert!(!dir.path().join(CORRECTOR_PLUGIN).exists());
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
        let mild = RimeFuzzyConfig {
            enabled: true,
            ..Default::default()
        };
        let deployed = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &mild)?;
        assert_eq!(deployed.updated_schemas, schemas);
        for id in schemas {
            let yaml = fs::read_to_string(schema_path(id))?;
            assert!(yaml.contains(PATCH_MARKER), "{id}");
            assert!(yaml.contains(PUNCT_PATCH_MARKER), "{id}");
            assert_eq!(
                yaml.contains(CORRECTOR_PATCH_MARKER),
                pinyin.contains(&id),
                "{id}"
            );
            assert_eq!(
                yaml.contains(FUZZY_PATCH_MARKER),
                pinyin.contains(&id),
                "{id}"
            );
        }

        let fuzzy = RimeFuzzyConfig {
            enabled: false,
            smart_corrector: false,
            direct_punct: false,
            ..Default::default()
        };
        let disabled = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert_eq!(disabled.updated_schemas, schemas);
        for id in schemas {
            let yaml = fs::read_to_string(schema_path(id))?;
            assert!(yaml.contains(PATCH_MARKER), "{id}");
            assert!(!yaml.contains(FUZZY_PATCH_MARKER), "{id}");
            assert!(
                !yaml.contains(CORRECTOR_PATCH_MARKER) && !yaml.contains(PUNCT_PATCH_MARKER),
                "{id}"
            );
        }
        let repeated = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert!(repeated.updated_schemas.is_empty());

        assert_eq!(
            deploy_plugin_to(dir.path(), None, &[])?.updated_schemas,
            schemas
        );
        let uninstalled = uninstall_plugin_from(dir.path(), None)?;
        assert_eq!(uninstalled.updated_schemas, schemas);
        for id in schemas {
            assert!(!schema_path(id).exists(), "{id}");
        }
        Ok(())
    }

    #[test]
    fn ice_defaults_keep_existing_schemas_and_paging_preferences() {
        let fresh = ensure_rime_ice_default_custom(None);
        assert_eq!(
            schema_list(&fresh).1,
            BTreeSet::from(["rime_ice".into(), "luna_pinyin_simp".into()])
        );
        assert!(
            fresh.contains("accept: bracketleft, send: Page_Up")
                && fresh.contains("accept: bracketright, send: Page_Down")
        );
        let block = "\u{feff}patch:\r\n    schema_list: # my list\r\n    - schema: wubi86\r\n    'key_binder/bindings/+': [{when: has_menu, accept: bracketleft, send: Page_Up}]\r\n";
        let inline = "patch: {schema_list: [{schema: luna_pinyin}], menu/page_size: 9}\n";
        let flow =
            "patch:\n  schema_list: [\n    # schema: rime_ice\n    {schema: luna_pinyin},\n  ]\n";
        for (original, expected) in [
            (
                block,
                block.replace(
                    "    - schema: wubi86",
                    "    - schema: rime_ice\r\n    - schema: wubi86",
                ),
            ),
            (
                inline,
                inline.replace("[{schema:", "[{schema: rime_ice}, {schema:"),
            ),
            (flow, flow.replace("list: [", "list: [{schema: rime_ice}, ")),
            (
                "patch:\n  schema_list: []",
                "patch:\n  schema_list: [{schema: rime_ice}]".into(),
            ),
            (
                "patch:\n  schema_list:",
                "patch:\n  schema_list:\n    - schema: rime_ice\n".into(),
            ),
        ] {
            assert_eq!(ensure_rime_ice_default_custom(Some(original)), expected);
            assert_eq!(ensure_rime_ice_default_custom(Some(&expected)), expected);
        }
        for existing in [
            fresh.as_str(),
            "patch:\n  schema_list:\n    - { schema: 'rime_ice' }\n",
            "patch:\n  \"schema_list/@next\": {schema: rime_ice}\n",
            "patch:\n  schema_list: [{schema: luna_pinyin}]\n  'schema_list/+': [{ schema: rime_ice }]\n",
        ] {
            assert_eq!(ensure_rime_ice_default_custom(Some(existing)), existing);
        }
        let inherited = "patch:\n  'key_binder/bindings/+': [{when: has_menu, accept: bracketright, send: Page_Down}]\n";
        let patched = ensure_rime_ice_default_custom(Some(inherited));
        assert!(patched.starts_with(inherited) && patched.contains("schema_list/@before 0"));
        assert_eq!(ensure_rime_ice_default_custom(Some(&patched)), patched);
        let unsupported = "patch: *my_settings\n";
        assert_eq!(
            ensure_rime_ice_default_custom(Some(unsupported)),
            unsupported
        );
        assert!(merge_ice_default_custom(Some(unsupported)).is_none());
        let imported = "patch:\n  schema_list:\n    __include: my_schemas:/list\n";
        let updated = ensure_rime_ice_default_custom(Some(imported));
        assert!(updated.starts_with(imported) && updated.contains("schema_list/@before 0"));
    }

    #[test]
    fn ice_install_updates_only_assets_and_preserves_user_data() -> Result<()> {
        let dir = ScratchDir::new()?;
        let src = dir.path().join("repo");
        let dest = dir.path().join("user");
        fs::create_dir(&src)?;
        fs::create_dir(&dest)?;
        for file in [
            "rime_ice.schema.yaml",
            "rime_ice.dict.yaml",
            "melt_eng.dict.yaml",
            "symbols_v.yaml",
            "cn_dicts/base.dict.yaml",
            "en_dicts/words.dict.yaml",
            "opencc/config.json",
            "lua/nested/util.lua",
            "default.custom.yaml",
            "rime_ice.custom.yaml",
            "custom_phrase.txt",
            ".git/config",
            "build/generated.yaml",
            "sync/backup.yaml",
            "lua/README.md",
            "lua/LICENSE",
            "lua/private.custom.yaml",
            "cn_dicts/private.userdb/index",
            "weasel.yaml",
            "default.yaml",
        ] {
            let path = src.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, "upstream")?;
        }
        for name in [
            "rime_ice.custom.yaml",
            "custom_phrase.txt",
            "weasel.yaml",
            "default.yaml",
        ] {
            fs::write(dest.join(name), "user")?;
        }
        install_ice_files(&src, &dest)?;
        let default = fs::read_to_string(dest.join("default.custom.yaml"))?;
        assert_eq!(default, ICE_DEFAULT_CUSTOM);
        fs::write(src.join("cn_dicts/base.dict.yaml"), "updated")?;
        install_ice_files(&src, &dest)?;
        assert_eq!(
            fs::read_to_string(dest.join("cn_dicts/base.dict.yaml"))?,
            "updated"
        );
        assert_eq!(
            fs::read_to_string(dest.join("default.custom.yaml"))?,
            default
        );
        for file in [
            "rime_ice.custom.yaml",
            "custom_phrase.txt",
            "weasel.yaml",
            "default.yaml",
        ] {
            assert_eq!(fs::read_to_string(dest.join(file))?, "user");
        }
        for file in [
            "rime_ice.schema.yaml",
            "melt_eng.dict.yaml",
            "symbols_v.yaml",
            "en_dicts/words.dict.yaml",
            "opencc/config.json",
            "lua/nested/util.lua",
        ] {
            assert_eq!(fs::read_to_string(dest.join(file))?, "upstream");
        }
        for file in [
            ".git",
            "build",
            "sync",
            "lua/README.md",
            "lua/LICENSE",
            "lua/private.custom.yaml",
            "cn_dicts/private.userdb",
        ] {
            assert!(!dest.join(file).exists(), "{file}");
        }
        fs::remove_dir_all(src)?;
        fs::remove_dir_all(dest)?;
        Ok(())
    }
}
