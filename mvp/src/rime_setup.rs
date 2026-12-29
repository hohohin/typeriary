use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

#[cfg(test)]
use crate::config::RimeThemeMode;
#[cfg(windows)]
use crate::rime_pipe::RimeTelemetry;
use crate::{
    config::{RimeFuzzyConfig, atomic_write},
    rime::{
        CANTONESE_DICT_FILE, PROCESSOR, RIME_ASCII_LUA_SCRIPT, RIME_CANTONESE_DICT,
        RIME_CONTEXT_LUA_SCRIPT, RIME_CORRECTOR_LUA_SCRIPT, RIME_LUA_SCRIPT, RIME_SYMBOLS_DICT,
        SYMBOLS_DICT_FILE, WANXIANG_GRAMMAR_FILE, insert_schema_patch, patch_default_ascii_yaml,
        patch_default_half_shape_yaml, patch_schema_auto_pair_yaml, patch_schema_cantonese_yaml,
        patch_schema_context_yaml, patch_schema_corrector_yaml, patch_schema_custom_yaml,
        patch_schema_fuzzy_yaml, patch_schema_grammar_yaml, patch_schema_half_shape_yaml,
        patch_schema_punct_yaml, patch_schema_symbols_yaml, patch_schema_uppercase_yaml,
        patch_value_offset, patch_weasel_custom_yaml_with_theme, schema_speller_handles_uppercase,
        unpatch_default_ascii_yaml, unpatch_default_half_shape_yaml, unpatch_schema_custom_yaml,
        unpatch_weasel_custom_yaml, yaml_entry,
    },
};

const PLUGIN: &str = "lua/typeriary_capture.lua";
const ASCII_PLUGIN: &str = "lua/typeriary_capture_ascii.lua";
const CORRECTOR_PLUGIN: &str = "lua/typeriary_corrector.lua";
const CONTEXT_PLUGIN: &str = "lua/typeriary_context.lua";
const LEGACY_PREDICT_GUARD_PLUGIN: &str = "lua/typeriary_predict_guard.lua";
pub const RECOMMENDED_WEASEL_VERSION: &str = "0.17.4";
#[cfg(any(windows, test))]
const RECOMMENDED_WEASEL_INSTALLER_URL: &str =
    "https://github.com/rime/weasel/releases/download/0.17.4/weasel-0.17.4.0-installer.exe";
#[cfg(any(windows, test))]
const RECOMMENDED_WEASEL_INSTALLER_SHA256: &str =
    "cf509534a8f5f8af9c98ed7cbb8f135439f145a8cbe7e50ede42bb5b5ab45c29";
#[cfg(any(windows, test))]
const MAX_WEASEL_INSTALLER_BYTES: u64 = 128 * 1024 * 1024;

const DEFAULT_SCHEMAS: &[&str] = &[
    "luna_pinyin_simp",
    "luna_pinyin",
    "rime_ice",
    "double_pinyin",
];

#[derive(Serialize)]
pub struct RimeStatus {
    pub weasel_installed: bool,
    pub weasel_version: Option<String>,
    pub weasel_version_warning: Option<String>,
    pub weasel_ipc_warning: Option<String>,
    pub weasel_needs_signout: bool,
    pub rime_ice_installed: bool,
    pub grammar_installed: bool,
    pub grammar_size_bytes: u64,
    pub deployer_path: Option<PathBuf>,
    pub user_dir: PathBuf,
    pub plugin_deployed: bool,
    pub patched_schemas: Vec<String>,
    pub detected_schemas: Vec<String>,
    pub pipe_listening: bool,
    pub events_received: u64,
    pub last_event_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WeaselIpcHealth {
    Healthy,
    /// `System32\weasel.dll` (or `SysWOW64\weasel.dll`) on disk differs in size from
    /// `<WeaselRoot>\weaselx64.dll` (`weasel.dll`), meaning a mixed/incomplete installation.
    DiskDllMismatch,
    /// Disk binaries match, but one or more running desktop processes (`explorer.exe` or open
    /// windows) still hold a renamed `.old` or size-mismatched `weasel.dll` in memory from before
    /// a version switch, causing `IPC exception: boost::archive::archive_exception: input stream error`.
    PendingSignOut,
}

pub(crate) fn pe_size_of_image_from_header(buf: &[u8]) -> Option<u32> {
    if buf.len() < 0x40 || &buf[0..2] != b"MZ" {
        return None;
    }
    let pe_off = u32::from_le_bytes(buf[0x3c..0x40].try_into().ok()?) as usize;
    if pe_off.checked_add(24 + 60)? > buf.len() || &buf[pe_off..pe_off + 4] != b"PE\0\0" {
        return None;
    }
    let opt = pe_off + 24;
    let magic = u16::from_le_bytes([buf[opt], buf[opt + 1]]);
    if !matches!(magic, 0x10b | 0x20b) {
        return None;
    }
    let size = u32::from_le_bytes(buf[opt + 56..opt + 60].try_into().ok()?);
    (size > 0).then_some(size)
}

#[cfg(any(windows, test))]
pub(crate) fn pe_size_of_image(path: &Path) -> Option<u32> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let mut buf = [0u8; 1024];
    let n = file.read(&mut buf).ok()?;
    pe_size_of_image_from_header(&buf[..n])
}

pub(crate) fn classify_weasel_ipc_state(
    root_x64_dll_len: Option<u64>,
    sys32_dll_len: Option<u64>,
    root_x86_dll_len: Option<u64>,
    syswow64_dll_len: Option<u64>,
    expected_x64_image_size: Option<u32>,
    loaded_modules: &[(String, u32)],
) -> WeaselIpcHealth {
    if let (Some(root_len), Some(sys_len)) = (root_x64_dll_len, sys32_dll_len)
        && root_len != sys_len
    {
        return WeaselIpcHealth::DiskDllMismatch;
    }
    if let (Some(root32), Some(wow32)) = (root_x86_dll_len, syswow64_dll_len)
        && root32 != wow32
    {
        return WeaselIpcHealth::DiskDllMismatch;
    }
    for (mapped_path, image_size) in loaded_modules {
        let lower = mapped_path.to_ascii_lowercase();
        let file_name = lower.rsplit(['\\', '/']).next().unwrap_or(lower.as_str());
        if !file_name.starts_with("weasel") || file_name.ends_with(".exe") {
            continue;
        }
        if file_name.contains(".old") {
            return WeaselIpcHealth::PendingSignOut;
        }
        if matches!(file_name, "weasel.dll" | "weaselx64.dll")
            && !lower.contains("\\syswow64\\")
            && let Some(expected_img) = expected_x64_image_size
            && *image_size > 0
            && *image_size != expected_img
        {
            return WeaselIpcHealth::PendingSignOut;
        }
    }
    WeaselIpcHealth::Healthy
}

fn clean_weasel_version(raw: &str) -> Option<String> {
    let trimmed = raw
        .split('#')
        .next()?
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() < 2
        || parts.len() > 4
        || !parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(crate) fn parse_weasel_version_from_deployer(deployer: &Path) -> Option<String> {
    let dir_name = deployer.parent()?.file_name()?.to_str()?;
    let lower = dir_name.to_ascii_lowercase();
    let suffix = lower.strip_prefix("weasel-")?;
    clean_weasel_version(&dir_name[dir_name.len() - suffix.len()..])
}

pub(crate) fn parse_weasel_version_from_yaml(yaml: &str) -> Option<String> {
    for line in yaml.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if let Some(("distribution_version", value)) = yaml_entry(trimmed)
            && let Some(ver) = clean_weasel_version(value)
        {
            return Some(ver);
        }
    }
    None
}

pub(crate) fn detect_weasel_version(deployer: Option<&Path>, user_dir: &Path) -> Option<String> {
    if let Some(version) = deployer.and_then(parse_weasel_version_from_deployer) {
        return Some(version);
    }
    for file in ["installation.yaml", "weasel.custom.yaml"] {
        if let Ok(yaml) = fs::read_to_string(user_dir.join(file))
            && let Some(version) = parse_weasel_version_from_yaml(&yaml)
        {
            return Some(version);
        }
    }
    None
}

pub fn weasel_version_warning(version: Option<&str>) -> Option<String> {
    let version = version?;
    let mut parts = version.split('.').filter_map(|p| p.parse::<u32>().ok());
    let (major, minor, patch) = (parts.next()?, parts.next()?, parts.next().unwrap_or(0));
    if (major, minor, patch) == (0, 18, 0) {
        return Some(format!(
            "当前小狼毫 {version} 存在兼容性问题，建议切回 {RECOMMENDED_WEASEL_VERSION}。"
        ));
    }
    None
}

fn asset_file_size(user_dir: &Path, file: &str) -> u64 {
    fs::metadata(user_dir.join(file))
        .ok()
        .filter(|meta| meta.is_file() && meta.len() > 0)
        .map_or(0, |meta| meta.len())
}

#[cfg(windows)]
pub fn detect_rime_status(telemetry: &RimeTelemetry) -> RimeStatus {
    let (user_dir, deployer_path) = windows_setup::locations();
    let telemetry = telemetry.snapshot();
    let grammar_size_bytes = asset_file_size(&user_dir, WANXIANG_GRAMMAR_FILE);
    let weasel_installed = deployer_path.is_some();
    let weasel_version = if weasel_installed {
        detect_weasel_version(deployer_path.as_deref(), &user_dir)
    } else {
        None
    };
    let mut weasel_version_warning = weasel_version_warning(weasel_version.as_deref());
    let ipc_health = if weasel_installed {
        windows_setup::detect_weasel_ipc_health(deployer_path.as_deref())
    } else {
        WeaselIpcHealth::Healthy
    };
    let (weasel_ipc_warning, weasel_needs_signout) = match ipc_health {
        WeaselIpcHealth::Healthy => (None, false),
        WeaselIpcHealth::DiskDllMismatch => {
            if weasel_version_warning.is_none() {
                weasel_version_warning = Some(format!(
                    "检测到系统目录中的小狼毫组件与当前服务版本不一致（会弹出 IPC exception），请重新安装 {RECOMMENDED_WEASEL_VERSION} 稳定版并在完成后注销 Windows。"
                ));
            }
            (None, false)
        }
        WeaselIpcHealth::PendingSignOut => (
            Some(
                "已切换小狼毫版本，但当前已打开的程序仍驻留旧版输入法组件，会反复弹出 IPC exception。请保存工作后注销并重新登录 Windows（或重启电脑）以彻底生效。"
                    .to_owned(),
            ),
            true,
        ),
    };
    RimeStatus {
        weasel_installed,
        weasel_version,
        weasel_version_warning,
        weasel_ipc_warning,
        weasel_needs_signout,
        rime_ice_installed: user_dir.join("rime_ice.schema.yaml").is_file(),
        grammar_installed: grammar_size_bytes > 0,
        grammar_size_bytes,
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
#[derive(Debug, PartialEq, Eq)]
enum RimeIceSource {
    LocalDir(PathBuf),
    LocalZip(PathBuf),
    ArchiveZipUrl(String),
    GitRepoUrl(String),
}

#[cfg(any(windows, test))]
const ICE_REPO: &str = "https://github.com/iDvel/rime-ice.git";

#[cfg(any(windows, test))]
fn resolve_rime_ice_source(override_url: Option<&str>) -> Result<RimeIceSource> {
    let source = override_url.unwrap_or_default().trim();
    if source.is_empty() {
        return Ok(RimeIceSource::GitRepoUrl(ICE_REPO.into()));
    }
    if let Some((scheme, _)) = source.split_once("://") {
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            let uri: ureq::http::Uri = source.parse().context("雾凇拼音源的 HTTP 地址无效")?;
            ensure!(uri.host().is_some(), "雾凇拼音源缺少主机名");
            return Ok(if uri.path().to_ascii_lowercase().ends_with(".zip") {
                RimeIceSource::ArchiveZipUrl(source.into())
            } else {
                RimeIceSource::GitRepoUrl(source.into())
            });
        }
        if ["git", "ssh", "file"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
        {
            return Ok(RimeIceSource::GitRepoUrl(source.into()));
        }
    }
    if source.starts_with("git@") {
        return Ok(RimeIceSource::GitRepoUrl(source.into()));
    }

    let path = Path::new(source).components().as_path();
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("无法访问雾凇拼音本地源 {}", path.display()))?;
    ensure!(!is_link(&meta), "雾凇拼音本地源是链接：{}", path.display());
    if meta.is_dir() {
        return Ok(RimeIceSource::LocalDir(path.into()));
    }
    ensure!(
        meta.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip")),
        "雾凇拼音本地源必须是目录或常规 ZIP 文件：{}",
        path.display()
    );
    Ok(RimeIceSource::LocalZip(path.into()))
}

#[cfg(any(windows, test))]
fn github_archive_url(repo_url: &str) -> Option<String> {
    let uri;
    let path = if let Some(address) = repo_url.strip_prefix("git@") {
        let (host, path) = address.split_once(':')?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    } else {
        uri = repo_url.parse::<ureq::http::Uri>().ok()?;
        if !matches!(uri.scheme_str(), Some("https" | "http" | "git" | "ssh"))
            || !uri.host()?.eq_ignore_ascii_case("github.com")
        {
            return None;
        }
        uri.path().strip_prefix('/')?
    };
    let path = path.trim_end_matches('/');
    let slug = path
        .strip_suffix(".git")
        .or_else(|| path.eq_ignore_ascii_case("iDvel/rime-ice").then_some(path))?;
    let (owner, repo) = slug.split_once('/')?;
    if ![owner, repo].iter().all(|part| {
        !part.is_empty()
            && !matches!(*part, "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    }) {
        return None;
    }
    Some(format!(
        "https://github.com/{slug}/archive/refs/heads/main.zip"
    ))
}

#[cfg(any(windows, test))]
fn locate_ice_root(extracted_or_dir: &Path) -> Result<PathBuf> {
    fn contains_schema(dir: &Path) -> Result<bool> {
        let schema = dir.join("rime_ice.schema.yaml");
        match fs::symlink_metadata(&schema) {
            Ok(meta) => {
                ensure!(
                    !is_link(&meta) && meta.is_file(),
                    "{} 必须是常规文件，不能是链接",
                    schema.display()
                );
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).with_context(|| format!("无法检查 {}", schema.display())),
        }
    }

    let extracted_or_dir = extracted_or_dir.components().as_path();
    let meta = fs::symlink_metadata(extracted_or_dir)
        .with_context(|| format!("无法检查雾凇拼音目录 {}", extracted_or_dir.display()))?;
    ensure!(
        !is_link(&meta) && meta.is_dir(),
        "雾凇拼音入口必须是目录，不能是链接：{}",
        extracted_or_dir.display()
    );
    if contains_schema(extracted_or_dir)? {
        return Ok(extracted_or_dir.to_owned());
    }
    let mut root = None;
    for entry in fs::read_dir(extracted_or_dir)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
            if meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN.0 != 0 {
                continue;
            }
        }
        ensure!(!is_link(&meta), "雾凇拼音归档包含链接：{}", path.display());
        if meta.is_dir() && contains_schema(&path)? {
            ensure!(
                root.is_none(),
                "多个子目录包含 rime_ice.schema.yaml，无法确定雾凇拼音根目录"
            );
            root = Some(path);
        }
    }
    root.context("雾凇拼音目录及其直接子目录中均未找到 rime_ice.schema.yaml")
}

#[cfg(any(windows, test))]
fn weasel_manual_install_hint(reason: &str) -> String {
    format!(
        "{reason}。请从 https://github.com/rime/weasel/releases 下载并手动安装小狼毫（推荐稳定版 {RECOMMENDED_WEASEL_VERSION}）。安装完成后按提示注销并重新登录，再点击“部署小狼毫采集插件”重新部署。"
    )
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
    let stem = path.file_name()?.to_str()?.strip_suffix(".custom.yaml")?;
    (!matches!(
        stem,
        "default" | "weasel" | "squirrel" | "installation" | "user"
    ))
    .then_some(stem)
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

enum ManagedDictSync {
    Unchanged,
    Write,
    Remove,
}

struct PreparedDeployment {
    patches: Vec<(String, PathBuf, String)>,
    weasel_path: PathBuf,
    previous_weasel: Option<String>,
    next_weasel: Option<String>,
    weasel_changed: bool,
    default_path: PathBuf,
    previous_default: Option<String>,
    next_default: Option<String>,
    default_changed: bool,
    lua_updates: Vec<(&'static str, &'static str)>,
    remove_legacy_guard: bool,
    cantonese_path: PathBuf,
    cantonese_sync: ManagedDictSync,
    symbols_path: PathBuf,
    symbols_sync: ManagedDictSync,
}

impl PreparedDeployment {
    fn has_changes(&self) -> bool {
        !self.patches.is_empty()
            || self.weasel_changed
            || self.default_changed
            || !self.lua_updates.is_empty()
            || self.remove_legacy_guard
            || !matches!(self.cantonese_sync, ManagedDictSync::Unchanged)
            || !matches!(self.symbols_sync, ManagedDictSync::Unchanged)
    }
}

fn schema_clears_uppercase_recognizer(user_dir: &Path, schema: &str) -> bool {
    let schema_file = user_dir.join(format!("{schema}.schema.yaml"));
    if let Ok(Some(schema_yaml)) = read_optional(&schema_file)
        && let Some(handles_upper) = schema_speller_handles_uppercase(&schema_yaml)
    {
        return handles_upper;
    }
    matches!(schema, "rime_ice" | "melt_eng")
}

fn prepare_plugin_deployment(
    user_dir: &Path,
    extra_schemas: &[String],
    fuzzy: &RimeFuzzyConfig,
) -> Result<PreparedDeployment> {
    let mut targets = detected_schemas(user_dir);
    for schema in extra_schemas {
        ensure!(schema_id(schema) == Some(schema), "invalid RIME schema ID");
        targets.push(schema.clone());
    }
    targets.sort();
    targets.dedup();

    let grammar_ready = asset_file_size(user_dir, WANXIANG_GRAMMAR_FILE) > 0;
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
        let (yaml, _) = patch_schema_symbols_yaml(&yaml, &schema, fuzzy.direct_punct);
        let (yaml, _) =
            patch_schema_grammar_yaml(&yaml, &schema, fuzzy.grammar_model && grammar_ready);
        let (yaml, _) = patch_schema_cantonese_yaml(&yaml, &schema, fuzzy.cantonese_mix);
        let (yaml, _) = patch_schema_context_yaml(&yaml, &schema, fuzzy.context_rerank);
        let (yaml, _) = patch_schema_auto_pair_yaml(&yaml, fuzzy.auto_pair_punct);
        let (yaml, _) = patch_schema_half_shape_yaml(&yaml, fuzzy.lock_half_shape);
        let clear_uppercase = schema_clears_uppercase_recognizer(user_dir, &schema);
        let (yaml, _) = patch_schema_uppercase_yaml(&yaml, clear_uppercase);
        if previous.as_deref() != Some(yaml.as_str()) {
            patches.push((schema, path, yaml));
        }
    }
    let weasel_path = user_dir.join("weasel.custom.yaml");
    let previous_weasel = read_optional(&weasel_path)?;
    let (next_weasel, weasel_changed) = patch_weasel_custom_yaml_with_theme(
        previous_weasel.as_deref(),
        fuzzy.horizontal_candidates,
        fuzzy.theme_mode,
    );
    let default_path = user_dir.join("default.custom.yaml");
    let previous_default = read_optional(&default_path)?;
    let (next_default, _) =
        patch_default_ascii_yaml(previous_default.as_deref(), fuzzy.ascii_commit_code);
    let (next_default, _) =
        patch_default_half_shape_yaml(next_default.as_deref(), fuzzy.lock_half_shape);
    let default_changed = next_default != previous_default;

    let mut lua_updates = Vec::new();
    for (name, script) in [
        (PLUGIN, RIME_LUA_SCRIPT),
        (ASCII_PLUGIN, RIME_ASCII_LUA_SCRIPT),
        (CORRECTOR_PLUGIN, RIME_CORRECTOR_LUA_SCRIPT),
        (CONTEXT_PLUGIN, RIME_CONTEXT_LUA_SCRIPT),
    ] {
        let lua = user_dir.join(name);
        if read_optional(&lua)?.as_deref() != Some(script) {
            lua_updates.push((name, script));
        }
    }
    let remove_legacy_guard = user_dir.join(LEGACY_PREDICT_GUARD_PLUGIN).exists();
    let cantonese_path = user_dir.join(CANTONESE_DICT_FILE);
    let cantonese_sync = if fuzzy.cantonese_mix {
        if read_optional(&cantonese_path)?.as_deref() != Some(RIME_CANTONESE_DICT) {
            ManagedDictSync::Write
        } else {
            ManagedDictSync::Unchanged
        }
    } else if cantonese_path.exists() {
        ManagedDictSync::Remove
    } else {
        ManagedDictSync::Unchanged
    };
    let symbols_path = user_dir.join(SYMBOLS_DICT_FILE);
    let symbols_sync = if fuzzy.direct_punct {
        if read_optional(&symbols_path)?.as_deref() != Some(RIME_SYMBOLS_DICT) {
            ManagedDictSync::Write
        } else {
            ManagedDictSync::Unchanged
        }
    } else if symbols_path.exists() {
        ManagedDictSync::Remove
    } else {
        ManagedDictSync::Unchanged
    };

    Ok(PreparedDeployment {
        patches,
        weasel_path,
        previous_weasel,
        next_weasel,
        weasel_changed,
        default_path,
        previous_default,
        next_default,
        default_changed,
        lua_updates,
        remove_legacy_guard,
        cantonese_path,
        cantonese_sync,
        symbols_path,
        symbols_sync,
    })
}

pub(crate) fn plugin_needs_sync_in(user_dir: &Path, fuzzy: &RimeFuzzyConfig) -> bool {
    user_dir.join(PLUGIN).is_file()
        && prepare_plugin_deployment(user_dir, &[], fuzzy)
            .is_ok_and(|prepared| prepared.has_changes())
}

pub fn deploy_plugin_with_fuzzy_to(
    user_dir: &Path,
    deployer: Option<&Path>,
    extra_schemas: &[String],
    fuzzy: &RimeFuzzyConfig,
) -> Result<RimeActionResult> {
    let plan = prepare_plugin_deployment(user_dir, extra_schemas, fuzzy)?;
    let mut lua_changed = false;
    for (name, script) in plan.lua_updates {
        let lua = user_dir.join(name);
        atomic_write(&lua, script.as_bytes(), true).with_context(|| format!("write {name}"))?;
        lua_changed = true;
    }
    if plan.remove_legacy_guard {
        match fs::remove_file(user_dir.join(LEGACY_PREDICT_GUARD_PLUGIN)) {
            Ok(()) => lua_changed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("remove {LEGACY_PREDICT_GUARD_PLUGIN}"));
            }
        }
    }
    for (sync, dict_path, dict_file, dict_body) in [
        (
            plan.cantonese_sync,
            &plan.cantonese_path,
            CANTONESE_DICT_FILE,
            RIME_CANTONESE_DICT,
        ),
        (
            plan.symbols_sync,
            &plan.symbols_path,
            SYMBOLS_DICT_FILE,
            RIME_SYMBOLS_DICT,
        ),
    ] {
        match sync {
            ManagedDictSync::Write => {
                atomic_write(dict_path, dict_body.as_bytes(), true)
                    .with_context(|| format!("write {dict_file}"))?;
            }
            ManagedDictSync::Remove => match fs::remove_file(dict_path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {dict_file}"));
                }
            },
            ManagedDictSync::Unchanged => {}
        }
    }
    let mut updated_schemas = Vec::new();
    for (schema, path, yaml) in plan.patches {
        atomic_write(&path, yaml.as_bytes(), true)
            .with_context(|| format!("patch {}", path.display()))?;
        updated_schemas.push(schema);
    }
    if plan.weasel_changed {
        match plan.next_weasel {
            Some(yaml) => atomic_write(&plan.weasel_path, yaml.as_bytes(), true)
                .with_context(|| format!("patch {}", plan.weasel_path.display()))?,
            None if plan.previous_weasel.is_some() => {
                fs::remove_file(&plan.weasel_path)
                    .with_context(|| format!("remove {}", plan.weasel_path.display()))?;
            }
            None => {}
        }
    }
    if plan.default_changed {
        match plan.next_default {
            Some(yaml) => atomic_write(&plan.default_path, yaml.as_bytes(), true)
                .with_context(|| format!("patch {}", plan.default_path.display()))?,
            None if plan.previous_default.is_some() => {
                fs::remove_file(&plan.default_path)
                    .with_context(|| format!("remove {}", plan.default_path.display()))?;
            }
            None => {}
        }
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
    let weasel_path = user_dir.join("weasel.custom.yaml");
    if let Some(old) = read_optional(&weasel_path)? {
        let (yaml, changed) = unpatch_weasel_custom_yaml(&old);
        if changed {
            match yaml {
                Some(yaml) => atomic_write(&weasel_path, yaml.as_bytes(), true)?,
                None => fs::remove_file(&weasel_path)?,
            }
        }
    }
    let default_path = user_dir.join("default.custom.yaml");
    if let Some(old) = read_optional(&default_path)? {
        let (yaml, ascii_changed) = unpatch_default_ascii_yaml(&old);
        let (yaml, hs_changed) = match yaml {
            Some(ref text) => unpatch_default_half_shape_yaml(text),
            None => (None, false),
        };
        if ascii_changed || hs_changed {
            match yaml {
                Some(yaml) => atomic_write(&default_path, yaml.as_bytes(), true)?,
                None => fs::remove_file(&default_path)?,
            }
        }
    }
    updated_schemas.sort();
    let mut lua_changed = false;
    for name in [
        PLUGIN,
        ASCII_PLUGIN,
        CORRECTOR_PLUGIN,
        CONTEXT_PLUGIN,
        LEGACY_PREDICT_GUARD_PLUGIN,
    ] {
        match fs::remove_file(user_dir.join(name)) {
            Ok(()) => lua_changed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("remove {name}")),
        }
    }
    for dict_file in [CANTONESE_DICT_FILE, SYMBOLS_DICT_FILE] {
        match fs::remove_file(user_dir.join(dict_file)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("remove {dict_file}")),
        }
    }
    finish_action(user_dir, deployer, updated_schemas, lua_changed)
}

const BASE_REDEPLOY_TIMEOUT: Duration = Duration::from_secs(60);
const GRAMMAR_REDEPLOY_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn redeploy_timeout(user_dir: &Path) -> Duration {
    if user_dir.join(WANXIANG_GRAMMAR_FILE).is_file() {
        GRAMMAR_REDEPLOY_TIMEOUT
    } else {
        BASE_REDEPLOY_TIMEOUT
    }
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
            windows_setup::redeploy(deployer, redeploy_timeout(user_dir))?;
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
pub use windows_setup::{
    RimeInstallManager, RimeSetupAction, WeaselRepairResult, deploy_plugin, plugin_needs_sync,
    repair_weasel_if_needed, signout_windows_session, uninstall_plugin,
};

#[cfg(windows)]
mod windows_setup {
    use super::*;
    use crate::download::{
        RedirectPolicy, RetryPolicy, download_file_resumable, format_error_chain,
    };
    use crate::net_util::{apply_windows_proxy, is_loopback, quiet_command};
    use std::{
        cell::Cell,
        env,
        io::{Read, Write},
        os::windows::ffi::OsStringExt,
        process::Stdio,
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use typeriary_poc_privacy_gateway::vault::Vault;
    use windows::{
        Win32::{
            Foundation::{CloseHandle, ERROR_CANCELLED, HANDLE, HWND, LPARAM, WAIT_OBJECT_0},
            System::{
                Registry::{
                    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS,
                    RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
                    RRF_SUBKEY_WOW6464KEY, RegGetValueW,
                },
                Threading::{
                    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
                    WaitForSingleObject,
                },
            },
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::{
                    EnumWindows, FindWindowW, GetWindowThreadProcessId, IsWindowVisible, SW_HIDE,
                    SW_SHOWNORMAL,
                },
            },
        },
        core::{BOOL, PCWSTR, w},
    };

    #[repr(C)]
    struct RawModuleInfo {
        base_of_dll: *mut std::ffi::c_void,
        size_of_image: u32,
        entry_point: *mut std::ffi::c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32EnumProcessModules(
            hprocess: isize,
            lphmodule: *mut isize,
            cb: u32,
            lpcbneeded: *mut u32,
        ) -> i32;
        fn K32GetMappedFileNameW(
            hprocess: isize,
            lpv: *const std::ffi::c_void,
            lpfilename: *mut u16,
            nsize: u32,
        ) -> u32;
        fn K32GetModuleInformation(
            hprocess: isize,
            hmodule: isize,
            lpmodinfo: *mut RawModuleInfo,
            cb: u32,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn ExitWindowsEx(uflags: u32, dwreason: u32) -> i32;
    }

    const EWX_LOGOFF: u32 = 0;

    fn file_len(path: &Path) -> Option<u64> {
        fs::metadata(path)
            .ok()
            .filter(|m| m.is_file() && m.len() > 0)
            .map(|m| m.len())
    }

    fn contains_ascii_weasel_utf16(units: &[u16]) -> bool {
        const NEEDLE: [u8; 6] = *b"weasel";
        units.windows(NEEDLE.len()).any(|w| {
            w.iter()
                .zip(NEEDLE)
                .all(|(&u, b)| u <= 0x7f && (u as u8).to_ascii_lowercase() == b)
        })
    }

    fn collect_session_candidate_pids() -> Vec<u32> {
        const MAX_PIDS: usize = 24;
        let self_pid = std::process::id();
        let mut pids = Vec::with_capacity(MAX_PIDS);
        if let Ok(tray) = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
            && !tray.0.is_null()
        {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(tray, Some(&mut pid)) };
            if pid != 0 && pid != self_pid {
                pids.push(pid);
            }
        }
        struct EnumCtx<'a> {
            self_pid: u32,
            pids: &'a mut Vec<u32>,
        }
        unsafe extern "system" fn visit_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx<'_>) };
            if ctx.pids.len() >= MAX_PIDS {
                return BOOL(0);
            }
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
                if pid != 0 && pid != ctx.self_pid && !ctx.pids.contains(&pid) {
                    ctx.pids.push(pid);
                }
            }
            BOOL(1)
        }
        let mut ctx = EnumCtx {
            self_pid,
            pids: &mut pids,
        };
        let _ = unsafe { EnumWindows(Some(visit_window), LPARAM((&raw mut ctx) as isize)) };
        pids
    }

    fn probe_session_weasel_modules() -> Vec<(String, u32)> {
        let mut found = Vec::new();
        let mut mods = [0isize; 512];
        let mut path_buf = [0u16; 512];
        for pid in collect_session_candidate_pids() {
            let Ok(raw_handle) =
                (unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) })
            else {
                continue;
            };
            let proc = OwnedWinHandle(raw_handle);
            let hproc = proc.0.0 as isize;
            let mut needed = 0u32;
            let ok = unsafe {
                K32EnumProcessModules(
                    hproc,
                    mods.as_mut_ptr(),
                    (mods.len() * size_of::<isize>()) as u32,
                    &mut needed,
                )
            };
            if ok == 0 || needed == 0 {
                continue;
            }
            let count = ((needed as usize) / size_of::<isize>()).min(mods.len());
            for &hmod in &mods[..count] {
                let len = unsafe {
                    K32GetMappedFileNameW(
                        hproc,
                        hmod as *const std::ffi::c_void,
                        path_buf.as_mut_ptr(),
                        path_buf.len() as u32,
                    )
                } as usize;
                if len == 0 || len > path_buf.len() {
                    continue;
                }
                let slice = &path_buf[..len];
                if !contains_ascii_weasel_utf16(slice) {
                    continue;
                }
                let mapped = std::ffi::OsString::from_wide(slice)
                    .to_string_lossy()
                    .into_owned();
                let mut info = RawModuleInfo {
                    base_of_dll: std::ptr::null_mut(),
                    size_of_image: 0,
                    entry_point: std::ptr::null_mut(),
                };
                let _ = unsafe {
                    K32GetModuleInformation(
                        hproc,
                        hmod,
                        &mut info,
                        size_of::<RawModuleInfo>() as u32,
                    )
                };
                found.push((mapped, info.size_of_image));
            }
        }
        found
    }

    pub(super) fn detect_weasel_ipc_health(deployer: Option<&Path>) -> WeaselIpcHealth {
        let Some(weasel_root) = deployer.and_then(Path::parent) else {
            return WeaselIpcHealth::Healthy;
        };
        let sys_root = env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let root_x64 = weasel_root.join("weaselx64.dll");
        let root_x86 = weasel_root.join("weasel.dll");
        let sys32_dll = sys_root.join("System32").join("weasel.dll");
        let syswow64_dll = sys_root.join("SysWOW64").join("weasel.dll");
        let loaded = probe_session_weasel_modules();
        classify_weasel_ipc_state(
            file_len(&root_x64),
            file_len(&sys32_dll),
            file_len(&root_x86),
            file_len(&syswow64_dll),
            pe_size_of_image(&root_x64),
            &loaded,
        )
    }

    pub fn signout_windows_session() -> Result<()> {
        let ok = unsafe { ExitWindowsEx(EWX_LOGOFF, 0) };
        ensure!(
            ok != 0,
            "请求注销 Windows 会话失败，请通过开始菜单手动注销并重新登录"
        );
        Ok(())
    }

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

    pub(super) fn redeploy(deployer: &Path, timeout: Duration) -> Result<()> {
        let mut command = quiet_command(deployer);
        if let Some(dir) = deployer.parent() {
            command.current_dir(dir);
        }
        let mut child = command
            .arg("/deploy")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("execute {} /deploy", deployer.display()))?;
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .with_context(|| format!("wait for {} /deploy", deployer.display()))?
            {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!(
                    "WeaselDeployer /deploy timed out after {}s",
                    timeout.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(100));
        };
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

    pub fn plugin_needs_sync(fuzzy: &RimeFuzzyConfig) -> bool {
        let (user_dir, deployer) = locations();
        deployer.is_some() && plugin_needs_sync_in(&user_dir, fuzzy)
    }

    pub fn uninstall_plugin() -> Result<RimeActionResult> {
        let (user_dir, deployer) = locations();
        uninstall_plugin_from(&user_dir, deployer.as_deref())
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum RimeSetupAction {
        Install,
        #[serde(rename = "switch_weasel")]
        SwitchWeasel,
        #[serde(rename = "install_ice")]
        InstallRimeIce,
        #[serde(rename = "install_grammar")]
        InstallGrammar,
        #[serde(rename = "setup_all")]
        SetupAll,
        Deploy,
        Uninstall,
    }

    #[derive(Clone, Default, Serialize)]
    pub struct RimeSetupJob {
        pub running: bool,
        pub action: Option<RimeSetupAction>,
        pub logs: Vec<String>,
        pub error: Option<String>,
        pub step_index: u8,
        pub step_total: u8,
        pub step_label: Option<String>,
        pub warning: Option<String>,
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
            self.start_with_options(action, extra_schemas, fuzzy, true)
        }

        pub fn start_setup_all(&self, include_grammar: bool, fuzzy: RimeFuzzyConfig) -> Result<()> {
            self.start_with_options(
                RimeSetupAction::SetupAll,
                Vec::new(),
                fuzzy,
                include_grammar,
            )
        }

        fn start_with_options(
            &self,
            action: RimeSetupAction,
            extra_schemas: Vec<String>,
            fuzzy: RimeFuzzyConfig,
            include_grammar: bool,
        ) -> Result<()> {
            let mut job = self.job.lock().unwrap();
            ensure!(!job.running, "a RIME setup operation is already running");
            let step_total = match action {
                RimeSetupAction::SetupAll => {
                    if include_grammar {
                        4
                    } else {
                        3
                    }
                }
                RimeSetupAction::SwitchWeasel => 4,
                _ => 0,
            };
            *job = RimeSetupJob {
                running: true,
                action: Some(action),
                step_total,
                ..Default::default()
            };
            let shared = Arc::clone(&self.job);
            let worker = thread::Builder::new()
                .name("RIME setup".into())
                .spawn(move || {
                    let log = |line: String| shared.lock().unwrap().logs.push(line);
                    let on_step = |idx: u8, total: u8, label: &str| {
                        let mut job = shared.lock().unwrap();
                        job.step_index = idx;
                        job.step_total = total;
                        job.step_label = Some(label.to_owned());
                    };
                    let mut warning = None;
                    let result = match action {
                        RimeSetupAction::Install => install(&log, &fuzzy),
                        RimeSetupAction::SwitchWeasel => {
                            switch_weasel_to_recommended(&on_step, &log, &fuzzy)
                        }
                        RimeSetupAction::InstallRimeIce => install_rime_ice(&log, &fuzzy),
                        RimeSetupAction::InstallGrammar => install_grammar(&log, &fuzzy),
                        RimeSetupAction::SetupAll => {
                            setup_all(include_grammar, &on_step, &log, &fuzzy).map(|(res, warn)| {
                                warning = warn;
                                res
                            })
                        }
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
                    job.step_label = None;
                    match result {
                        Ok(result) => {
                            job.warning = warning;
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
                        Err(error) => job.error = Some(format_error_chain(&error)),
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

    struct OwnedWinHandle(HANDLE);

    impl Drop for OwnedWinHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    fn run_winget(args: &[&str], timeout: Duration, log: &impl Fn(String)) -> Result<()> {
        log(format!("winget {}", args.join(" ")));
        let files = InstallLogs::new()?;
        let mut stdout = files.open("stdout")?;
        let mut stderr = files.open("stderr")?;
        let mut command = quiet_command(Path::new("winget.exe"));
        apply_windows_proxy(&mut command);
        let mut child = command
            .args(args)
            .stdout(files.writer("stdout")?)
            .stderr(files.writer("stderr")?)
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    anyhow::anyhow!("未找到 winget.exe")
                } else {
                    anyhow::anyhow!("无法启动 winget.exe（{err}）")
                }
            })?;
        let deadline = Instant::now() + timeout;
        let status = loop {
            let status = child.try_wait().context("wait for winget.exe")?;
            stdout.drain(status.is_some(), log)?;
            stderr.drain(status.is_some(), log)?;
            if let Some(status) = status {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("winget 执行超时（超过 {} 秒）", timeout.as_secs());
            }
            thread::sleep(Duration::from_millis(150));
        };
        log(format!("winget 退出状态  {status}"));
        ensure!(status.success(), "winget 退出状态为 {status}");
        Ok(())
    }

    fn run_elevated_exe_with_show(
        exe: &Path,
        args: &str,
        show: i32,
        timeout: Duration,
    ) -> Result<()> {
        let meta =
            fs::symlink_metadata(exe).with_context(|| format!("无法访问 {}", exe.display()))?;
        ensure!(
            meta.is_file() && !is_link(&meta),
            "目标不是常规可执行文件：{}",
            exe.display()
        );
        let file_w: Vec<u16> = exe
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        let params_w: Vec<u16> = args.encode_utf16().chain([0]).collect();
        let dir_w: Option<Vec<u16>> = exe.parent().map(|dir| {
            dir.as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain([0])
                .collect()
        });
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            lpDirectory: dir_w
                .as_ref()
                .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr())),
            nShow: show,
            ..Default::default()
        };
        if let Err(err) = unsafe { ShellExecuteExW(&mut info) } {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                anyhow::bail!("已取消系统管理员授权（UAC），操作未完成");
            }
            return Err(err).with_context(|| format!("无法以管理员权限启动 {}", exe.display()));
        }
        let process = OwnedWinHandle(info.hProcess);
        ensure!(
            !process.0.is_invalid(),
            "未能获取安装程序进程句柄：{}",
            exe.display()
        );
        let wait_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        let state = unsafe { WaitForSingleObject(process.0, wait_ms) };
        ensure!(
            state == WAIT_OBJECT_0,
            "等待 {} 执行超时（超过 {} 秒）",
            exe.display(),
            timeout.as_secs()
        );
        let mut exit_code = 0u32;
        unsafe { GetExitCodeProcess(process.0, &mut exit_code) }
            .with_context(|| format!("无法读取 {} 退出码", exe.display()))?;
        ensure!(exit_code == 0, "{} 退出码为 {exit_code}", exe.display());
        Ok(())
    }

    fn run_elevated_exe(exe: &Path, args: &str, timeout: Duration) -> Result<()> {
        run_elevated_exe_with_show(exe, args, SW_SHOWNORMAL.0, timeout)
    }

    fn system_powershell_exe() -> PathBuf {
        env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
    }

    fn quote_win_arg(value: &str) -> String {
        format!("\"{}\"", value.replace('"', "\\\""))
    }

    fn download_official_weasel_installer(
        temp_dir: &InstallLogs,
        log: &impl Fn(String),
    ) -> Result<PathBuf> {
        let installer_path = temp_dir.0.join(format!(
            "weasel-{RECOMMENDED_WEASEL_VERSION}.0-installer.exe"
        ));
        download_verified_weasel_installer(
            RECOMMENDED_WEASEL_INSTALLER_URL,
            &installer_path,
            RECOMMENDED_WEASEL_INSTALLER_SHA256,
            MAX_WEASEL_INSTALLER_BYTES,
            log,
        )?;
        Ok(installer_path)
    }

    fn download_verified_weasel_installer(
        url: &str,
        dest: &Path,
        expected_sha256: &str,
        max_bytes: u64,
        log: &impl Fn(String),
    ) -> Result<()> {
        let parent = dest.parent().context("安装包路径缺少父目录")?;
        check_destination(parent)?;
        fs::create_dir_all(parent)?;
        check_destination(dest)?;
        let temp = parent.join(format!(
            ".weasel-{}.tmp",
            hex::encode(Vault::generate_key().as_ref())
        ));
        let mut guard = TempFileGuard(Some(temp.clone()));
        let label = format!("小狼毫 {RECOMMENDED_WEASEL_VERSION} 安装包");
        log(format!(
            "正在下载小狼毫 {RECOMMENDED_WEASEL_VERSION} 官方安装包…"
        ));
        let last_log = Cell::new(Instant::now());
        let policy = RedirectPolicy::Standard {
            require_https_non_loopback: true,
        };
        let downloaded = download_file_resumable(
            url,
            &temp,
            max_bytes,
            &label,
            &policy,
            &[],
            &RetryPolicy::for_asset(),
            None,
            &|prog| {
                if last_log.get().elapsed() >= Duration::from_secs(2) {
                    log(format!(
                        "正在下载小狼毫 {RECOMMENDED_WEASEL_VERSION} 安装包… {:.1} MB",
                        prog.bytes_done as f64 / (1024.0 * 1024.0)
                    ));
                    last_log.set(Instant::now());
                }
            },
        )?;
        ensure!(
            downloaded.sha256.eq_ignore_ascii_case(expected_sha256),
            "小狼毫安装包 SHA-256 校验失败（期望 {expected_sha256}，实际 {}）",
            downloaded.sha256
        );
        fs::rename(&temp, dest).context("保存小狼毫安装包失败")?;
        guard.disarm();
        Ok(())
    }

    fn install_weasel_from_official_installer(log: &impl Fn(String)) -> Result<()> {
        let temp_dir = InstallLogs::new()?;
        let installer_path = download_official_weasel_installer(&temp_dir, log)?;
        log(format!(
            "安装包校验通过，正在静默安装小狼毫 {RECOMMENDED_WEASEL_VERSION}…"
        ));
        run_elevated_exe(&installer_path, "/S", Duration::from_secs(180))
    }

    fn install_weasel_version(log: &impl Fn(String)) -> Result<()> {
        let args = [
            "install",
            "--id",
            "Rime.Weasel",
            "--version",
            RECOMMENDED_WEASEL_VERSION,
            "-e",
            "--accept-source-agreements",
            "--accept-package-agreements",
            "--silent",
        ];
        let winget_err = match run_winget(&args, Duration::from_secs(300), log) {
            Ok(()) if locations().1.is_some() => return Ok(()),
            Ok(()) => anyhow::anyhow!("winget 安装完成后仍未找到 WeaselDeployer.exe"),
            Err(err) => err,
        };
        log(format!(
            "winget 安装未完成（{winget_err:#}），改用官方安装包（SHA-256 校验）继续安装…"
        ));
        install_weasel_from_official_installer(log)?;
        ensure!(
            locations().1.is_some(),
            "官方安装包执行完成后仍未找到 WeaselDeployer.exe"
        );
        Ok(())
    }

    fn install_weasel_only(log: &impl Fn(String)) -> Result<()> {
        if locations().1.is_some() {
            log("已检测到小狼毫。".into());
            return Ok(());
        }
        install_weasel_version(log).map_err(|err| {
            let hint = weasel_manual_install_hint(&format!("{err:#}"));
            log(hint.clone());
            anyhow::Error::msg(hint)
        })
    }

    fn stop_weasel_service(deployer: Option<&Path>, log: &impl Fn(String)) {
        let Some(server) = deployer
            .and_then(Path::parent)
            .map(|dir| dir.join("WeaselServer.exe"))
        else {
            return;
        };
        let Ok(meta) = fs::symlink_metadata(&server) else {
            return;
        };
        if !meta.is_file() || is_link(&meta) {
            return;
        }
        log("正在停止小狼毫后台服务…".into());
        let mut command = quiet_command(&server);
        if let Some(dir) = server.parent() {
            command.current_dir(dir);
        }
        if let Ok(mut child) = command
            .arg("/q")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        thread::sleep(Duration::from_millis(400));
    }

    fn uninstall_weasel_current(
        previous_deployer: Option<&Path>,
        log: &impl Fn(String),
    ) -> Result<()> {
        let uninstall_args = [
            "uninstall",
            "--id",
            "Rime.Weasel",
            "-e",
            "--silent",
            "--accept-source-agreements",
        ];
        if let Err(err) = run_winget(&uninstall_args, Duration::from_secs(180), log) {
            log(format!(
                "winget 卸载未完成（{err:#}），尝试调用小狼毫自带卸载程序…"
            ));
        }
        if locations().1.is_none() {
            return Ok(());
        }
        let Some(uninstaller) = previous_deployer
            .and_then(Path::parent)
            .map(|dir| dir.join("uninstall.exe"))
            .filter(|p| p.is_file())
        else {
            return Ok(());
        };
        log(format!(
            "正在静默卸载现有小狼毫（如弹出 UAC 请点击允许）：{}",
            uninstaller.display()
        ));
        run_elevated_exe(&uninstaller, "/S", Duration::from_secs(120))?;
        // NSIS uninstaller copies itself to %TEMP% and finishes asynchronously after the stub exits.
        let wait_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < wait_deadline {
            let current = locations().1;
            if current.is_none() || current.as_deref() != previous_deployer {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn switch_weasel_with(
        on_step: &impl Fn(u8, u8, &str),
        log: &impl Fn(String),
        stop_service: impl FnOnce(),
        uninstall_current: impl FnOnce() -> Result<()>,
        install_recommended: impl FnOnce() -> Result<()>,
        inspect_installed: impl Fn() -> (bool, Option<String>),
        deploy: impl FnOnce() -> Result<RimeActionResult>,
    ) -> Result<RimeActionResult> {
        const TOTAL: u8 = 4;
        on_step(1, TOTAL, "停止小狼毫后台服务");
        stop_service();

        on_step(2, TOTAL, "卸载当前小狼毫版本");
        uninstall_current()?;

        on_step(
            3,
            TOTAL,
            &format!("安装小狼毫 {RECOMMENDED_WEASEL_VERSION} 稳定版"),
        );
        install_recommended()?;
        let (installed, version) = inspect_installed();
        ensure!(
            installed,
            "未能检测到新安装的小狼毫 {RECOMMENDED_WEASEL_VERSION}，请确认已允许系统管理员授权后重试"
        );
        if let Some(warning) = weasel_version_warning(version.as_deref()) {
            anyhow::bail!("当前小狼毫版本仍未切出异常版本：{warning}");
        }

        on_step(4, TOTAL, "重新部署插件与配置");
        log("正在重新部署小狼毫采集插件与外观配置…".into());
        let result = deploy()?;
        log(format!(
            "已切回小狼毫 {} 并完成部署。若部分旧软件仍加载旧版组件，注销并重新登录 Windows 即可彻底生效。",
            version.as_deref().unwrap_or(RECOMMENDED_WEASEL_VERSION)
        ));
        Ok(result)
    }

    fn replace_weasel_single_uac(
        previous_deployer: Option<&Path>,
        log: &impl Fn(String),
    ) -> Result<()> {
        let temp_dir = InstallLogs::new()?;
        let installer = download_official_weasel_installer(&temp_dir, log)?;
        let uninstaller = previous_deployer
            .and_then(Path::parent)
            .map(|dir| dir.join("uninstall.exe"))
            .filter(|p| {
                fs::symlink_metadata(p).is_ok_and(|meta| meta.is_file() && !is_link(&meta))
            });
        let script_path = temp_dir.0.join("switch-weasel.ps1");
        let script = r#"param(
  [string]$Uninstaller,
  [string]$OldDeployer,
  [Parameter(Mandatory=$true)][string]$Installer
)
$ErrorActionPreference = 'Stop'
if ($Uninstaller -and (Test-Path -LiteralPath $Uninstaller)) {
  Start-Process -FilePath $Uninstaller -ArgumentList '/S' -Wait | Out-Null
  if ($OldDeployer) {
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    while ((Test-Path -LiteralPath $OldDeployer) -and ([DateTime]::UtcNow -lt $deadline)) {
      Start-Sleep -Milliseconds 250
    }
  }
}
$p = Start-Process -FilePath $Installer -ArgumentList '/S' -Wait -PassThru
exit $p.ExitCode
"#;
        fs::write(&script_path, script).context("无法写入小狼毫切换脚本")?;
        let mut params = format!(
            "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File {} -Installer {}",
            quote_win_arg(&script_path.to_string_lossy()),
            quote_win_arg(&installer.to_string_lossy()),
        );
        if let Some(uninst) = uninstaller.as_deref() {
            params.push_str(&format!(
                " -Uninstaller {}",
                quote_win_arg(&uninst.to_string_lossy())
            ));
        }
        if let Some(old_dep) = previous_deployer {
            params.push_str(&format!(
                " -OldDeployer {}",
                quote_win_arg(&old_dep.to_string_lossy())
            ));
        }
        log(format!(
            "正在静默卸载旧版并安装小狼毫 {RECOMMENDED_WEASEL_VERSION}…"
        ));
        run_elevated_exe_with_show(
            &system_powershell_exe(),
            &params,
            SW_HIDE.0,
            Duration::from_secs(240),
        )
    }

    fn replace_weasel_to_recommended(
        previous_deployer: Option<&Path>,
        log: &impl Fn(String),
    ) -> Result<()> {
        match replace_weasel_single_uac(previous_deployer, log) {
            Ok(()) => return Ok(()),
            Err(err) if err.to_string().contains("UAC") => return Err(err),
            Err(err) => {
                log(format!(
                    "官方安装包切换未完成（{err:#}），尝试通过 winget 回退切换…"
                ));
            }
        }
        uninstall_weasel_current(previous_deployer, log)?;
        install_weasel_version(log)
    }

    fn switch_weasel_to_recommended(
        on_step: &impl Fn(u8, u8, &str),
        log: &impl Fn(String),
        fuzzy: &RimeFuzzyConfig,
    ) -> Result<RimeActionResult> {
        let (_, previous_deployer) = locations();
        switch_weasel_with(
            on_step,
            log,
            || stop_weasel_service(previous_deployer.as_deref(), log),
            || Ok(()),
            || replace_weasel_to_recommended(previous_deployer.as_deref(), log),
            || {
                let (user_dir, deployer) = locations();
                let version = deployer
                    .as_deref()
                    .and_then(|dep| detect_weasel_version(Some(dep), &user_dir));
                (deployer.is_some(), version)
            },
            || deploy_plugin(&[], fuzzy),
        )
    }

    #[derive(Debug, Serialize)]
    pub struct WeaselRepairResult {
        pub needed: bool,
        pub repaired: bool,
        pub previous_version: Option<String>,
        pub current_version: Option<String>,
        pub redeployed: bool,
    }

    /// Silently repairs Weasel 0.18.0 -> 0.17.4 when detected; returns immediately (<5 ms,
    /// zero network / zero UAC) for all healthy or uninstalled environments.
    pub fn repair_weasel_if_needed(
        redeploy: bool,
        fuzzy: &RimeFuzzyConfig,
        log: &impl Fn(String),
    ) -> Result<WeaselRepairResult> {
        let (user_dir, previous_deployer) = locations();
        let previous_version = previous_deployer
            .as_deref()
            .and_then(|dep| detect_weasel_version(Some(dep), &user_dir));
        if weasel_version_warning(previous_version.as_deref()).is_none() {
            return Ok(WeaselRepairResult {
                needed: false,
                repaired: false,
                previous_version: previous_version.clone(),
                current_version: previous_version,
                redeployed: false,
            });
        }
        stop_weasel_service(previous_deployer.as_deref(), log);
        replace_weasel_to_recommended(previous_deployer.as_deref(), log)?;
        let (user_dir, next_deployer) = locations();
        let current_version = next_deployer
            .as_deref()
            .and_then(|dep| detect_weasel_version(Some(dep), &user_dir));
        ensure!(
            next_deployer.is_some() && weasel_version_warning(current_version.as_deref()).is_none(),
            "未能切回小狼毫 {RECOMMENDED_WEASEL_VERSION}"
        );
        let redeployed = if redeploy {
            deploy_plugin(&[], fuzzy)?.redeployed
        } else {
            false
        };
        Ok(WeaselRepairResult {
            needed: true,
            repaired: true,
            previous_version,
            current_version,
            redeployed,
        })
    }

    fn install(log: &impl Fn(String), fuzzy: &RimeFuzzyConfig) -> Result<RimeActionResult> {
        install_weasel_only(log)?;
        log("正在部署小狼毫采集插件…".into());
        deploy_plugin(&[], fuzzy)
    }

    fn install_rime_ice_files_only(user_dir: &Path, log: &impl Fn(String)) -> Result<()> {
        let override_url = match env::var("TYPERIARY_RIME_ICE_URL") {
            Ok(value) => Some(value),
            Err(env::VarError::NotPresent) => None,
            Err(err) => return Err(err).context("无法读取 TYPERIARY_RIME_ICE_URL"),
        };
        let source = resolve_rime_ice_source(override_url.as_deref())?;
        install_ice_source(source, user_dir, log)
    }

    fn install_rime_ice(
        log: &impl Fn(String),
        fuzzy: &RimeFuzzyConfig,
    ) -> Result<RimeActionResult> {
        let (user_dir, deployer) = locations();
        ensure!(deployer.is_some(), "请先安装小狼毫，再安装雾凇拼音。");
        install_rime_ice_files_only(&user_dir, log)?;
        log("正在应用拼音设置并重新部署小狼毫…".into());
        deploy_plugin(&["rime_ice".into()], fuzzy)
    }

    const DEFAULT_WANXIANG_GRAMMAR_URL: &str =
        "https://github.com/amzxyz/RIME-LMDG/releases/download/LTS/wanxiang-lts-zh-hans.gram";
    const MAX_GRAMMAR_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024;

    struct RimeAssetSpec {
        label: &'static str,
        file_name: &'static str,
        default_url: &'static str,
        max_bytes: u64,
    }

    const WANXIANG_GRAMMAR_SPEC: RimeAssetSpec = RimeAssetSpec {
        label: "万象语法模型",
        file_name: WANXIANG_GRAMMAR_FILE,
        default_url: DEFAULT_WANXIANG_GRAMMAR_URL,
        max_bytes: MAX_GRAMMAR_DOWNLOAD_BYTES,
    };

    #[derive(Debug, PartialEq, Eq)]
    enum AssetSource {
        LocalFile(PathBuf),
        HttpUrl(String),
    }

    fn resolve_asset_source(
        spec: &RimeAssetSpec,
        override_url: Option<&str>,
    ) -> Result<AssetSource> {
        let source = override_url.unwrap_or_default().trim();
        let label = spec.label;
        if source.is_empty() {
            return Ok(AssetSource::HttpUrl(spec.default_url.into()));
        }
        if let Some((scheme, _)) = source.split_once("://")
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        {
            let uri: ureq::http::Uri = source
                .parse()
                .with_context(|| format!("{label}源的 HTTP 地址无效"))?;
            let host = uri.host().with_context(|| format!("{label}源缺少主机名"))?;
            ensure!(
                !uri.authority()
                    .is_some_and(|authority| authority.as_str().contains('@')),
                "{label}源不能包含内嵌凭据"
            );
            ensure!(
                uri.scheme_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("https"))
                    || is_loopback(host),
                "非本机{label}源必须使用 HTTPS"
            );
            return Ok(AssetSource::HttpUrl(source.into()));
        }
        let path = Path::new(source).components().as_path();
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("无法访问{label}本地文件 {}", path.display()))?;
        ensure!(!is_link(&meta), "{label}本地源是链接：{}", path.display());
        ensure!(
            meta.is_file() && meta.len() > 0,
            "{label}本地源必须是非空常规文件：{}",
            path.display()
        );
        Ok(AssetSource::LocalFile(path.into()))
    }

    struct TempFileGuard(Option<PathBuf>);

    impl TempFileGuard {
        fn disarm(&mut self) {
            self.0 = None;
        }
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn copy_stream_to_asset_with_limit(
        mut reader: impl Read,
        dest: &Path,
        spec: &RimeAssetSpec,
        expected_len: Option<u64>,
        max_bytes: u64,
        log: &impl Fn(String),
    ) -> Result<()> {
        let label = spec.label;
        if let Some(expected) = expected_len {
            ensure!(
                expected <= max_bytes,
                "{label}大小超过上限（{expected} > {max_bytes} 字节）"
            );
        }
        let parent = dest
            .parent()
            .with_context(|| format!("{label}路径缺少父目录"))?;
        check_destination(parent)?;
        fs::create_dir_all(parent)?;
        check_destination(dest)?;
        let temp = parent.join(format!(
            ".{}.{}.tmp",
            spec.file_name,
            hex::encode(Vault::generate_key().as_ref())
        ));
        let mut guard = TempFileGuard(Some(temp.clone()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .with_context(|| format!("无法创建{label}临时文件"))?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut written = 0u64;
        let mut last_log = std::time::Instant::now();
        let mut last_pct = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .with_context(|| format!("读取{label}数据流失败"))?;
            if n == 0 {
                break;
            }
            written = written
                .checked_add(n as u64)
                .filter(|&total| total <= max_bytes)
                .with_context(|| format!("{label}大小超过上限（{max_bytes} 字节）"))?;
            file.write_all(&buf[..n])
                .with_context(|| format!("写入{label}失败"))?;
            let elapsed = last_log.elapsed() >= Duration::from_secs(2);
            if let Some(total) = expected_len.filter(|&len| len > 0) {
                let pct = (written.saturating_mul(100) / total).min(100);
                if (pct >= last_pct + 5 && elapsed) || (written == total && pct > last_pct) {
                    log(format!(
                        "正在下载{label}… {:.1} MB / {:.1} MB ({pct}%)",
                        written as f64 / (1024.0 * 1024.0),
                        total as f64 / (1024.0 * 1024.0)
                    ));
                    last_pct = pct;
                    last_log = std::time::Instant::now();
                }
            } else if elapsed {
                log(format!(
                    "正在下载{label}… {:.1} MB",
                    written as f64 / (1024.0 * 1024.0)
                ));
                last_log = std::time::Instant::now();
            }
        }
        ensure!(written > 0, "下载的{label}文件为空");
        if let Some(expected) = expected_len {
            ensure!(
                written == expected,
                "{label}下载不完整（收到 {written} / {expected} 字节）"
            );
        }
        file.sync_all()
            .with_context(|| format!("刷新{label}文件失败"))?;
        drop(file);
        fs::rename(&temp, dest).with_context(|| format!("替换{label}文件失败"))?;
        guard.disarm();
        Ok(())
    }

    fn install_asset_source(
        spec: &RimeAssetSpec,
        source: AssetSource,
        user_dir: &Path,
        log: &impl Fn(String),
    ) -> Result<()> {
        let label = spec.label;
        let dest = user_dir.join(spec.file_name);
        match source {
            AssetSource::LocalFile(src) => {
                if fs::canonicalize(&src).ok() == fs::canonicalize(&dest).ok() {
                    log(format!("{label}已位于 RIME 目录。"));
                    return Ok(());
                }
                log(format!("正在复制本地{label} {}…", src.display()));
                let meta = fs::metadata(&src).with_context(|| format!("无法读取本地{label}"))?;
                let file = fs::File::open(&src).with_context(|| format!("无法打开本地{label}"))?;
                copy_stream_to_asset_with_limit(
                    file,
                    &dest,
                    spec,
                    Some(meta.len()),
                    spec.max_bytes,
                    log,
                )
            }
            AssetSource::HttpUrl(url) => {
                let uri: ureq::http::Uri = url
                    .parse()
                    .with_context(|| format!("{label}下载地址无效"))?;
                ensure!(
                    matches!(uri.scheme_str(), Some("http" | "https")) && uri.host().is_some(),
                    "{label}下载地址必须使用 HTTP 或 HTTPS"
                );
                let parent = dest
                    .parent()
                    .with_context(|| format!("{label}路径缺少父目录"))?;
                check_destination(parent)?;
                fs::create_dir_all(parent)?;
                check_destination(&dest)?;
                let temp = parent.join(format!(
                    ".{}.{}.tmp",
                    spec.file_name,
                    hex::encode(Vault::generate_key().as_ref())
                ));
                let mut guard = TempFileGuard(Some(temp.clone()));
                log(format!("正在下载{label}…"));
                let last_log = Cell::new(Instant::now());
                let last_pct = Cell::new(0u64);
                let policy = RedirectPolicy::Standard {
                    require_https_non_loopback: false,
                };
                download_file_resumable(
                    &url,
                    &temp,
                    spec.max_bytes,
                    label,
                    &policy,
                    &[],
                    &RetryPolicy::for_asset(),
                    None,
                    &|prog| {
                        let elapsed = last_log.get().elapsed() >= Duration::from_secs(2);
                        if let Some(total) = prog.bytes_total.filter(|&len| len > 0) {
                            let pct = (prog.bytes_done.saturating_mul(100) / total).min(100);
                            if (pct >= last_pct.get() + 5 && elapsed)
                                || (prog.bytes_done == total && pct > last_pct.get())
                            {
                                log(format!(
                                    "正在下载{label}… {:.1} MB / {:.1} MB ({pct}%)",
                                    prog.bytes_done as f64 / (1024.0 * 1024.0),
                                    total as f64 / (1024.0 * 1024.0)
                                ));
                                last_pct.set(pct);
                                last_log.set(Instant::now());
                            }
                        } else if elapsed {
                            log(format!(
                                "正在下载{label}… {:.1} MB",
                                prog.bytes_done as f64 / (1024.0 * 1024.0)
                            ));
                            last_log.set(Instant::now());
                        }
                    },
                )?;
                fs::rename(&temp, &dest).with_context(|| format!("替换{label}文件失败"))?;
                guard.disarm();
                Ok(())
            }
        }
    }

    fn install_asset_file_only(
        spec: &RimeAssetSpec,
        env_var: &str,
        user_dir: &Path,
        log: &impl Fn(String),
    ) -> Result<()> {
        let override_url = match env::var(env_var) {
            Ok(value) => Some(value),
            Err(env::VarError::NotPresent) => None,
            Err(err) => return Err(err).with_context(|| format!("无法读取 {env_var}")),
        };
        let source = resolve_asset_source(spec, override_url.as_deref())?;
        install_asset_source(spec, source, user_dir, log)
    }

    fn install_asset(
        spec: &RimeAssetSpec,
        env_var: &str,
        log: &impl Fn(String),
        fuzzy: &RimeFuzzyConfig,
    ) -> Result<RimeActionResult> {
        let (user_dir, deployer) = locations();
        ensure!(deployer.is_some(), "请先安装小狼毫，再安装{}。", spec.label);
        install_asset_file_only(spec, env_var, &user_dir, log)?;
        log(format!("正在挂载{}并重新部署小狼毫…", spec.label));
        deploy_plugin(&[], fuzzy)
    }

    fn install_grammar_file_only(user_dir: &Path, log: &impl Fn(String)) -> Result<()> {
        install_asset_file_only(
            &WANXIANG_GRAMMAR_SPEC,
            "TYPERIARY_RIME_GRAMMAR_URL",
            user_dir,
            log,
        )
    }

    fn install_grammar(log: &impl Fn(String), fuzzy: &RimeFuzzyConfig) -> Result<RimeActionResult> {
        install_asset(
            &WANXIANG_GRAMMAR_SPEC,
            "TYPERIARY_RIME_GRAMMAR_URL",
            log,
            fuzzy,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn setup_all_with(
        include_grammar: bool,
        on_step: &impl Fn(u8, u8, &str),
        log: &impl Fn(String),
        get_locations: impl Fn() -> (PathBuf, bool),
        install_weasel: impl FnOnce() -> Result<()>,
        install_ice: impl FnOnce(&Path) -> Result<()>,
        install_gram: impl FnOnce(&Path) -> Result<()>,
        deploy: impl FnOnce() -> Result<RimeActionResult>,
    ) -> Result<(RimeActionResult, Option<String>)> {
        let total = if include_grammar { 4 } else { 3 };

        on_step(1, total, "检查并安装小狼毫");
        if !get_locations().1 {
            install_weasel()?;
        } else {
            log("已检测到小狼毫，跳过安装。".into());
        }

        let (user_dir, _) = get_locations();
        on_step(2, total, "安装雾凇拼音词库");
        if !user_dir.join("rime_ice.schema.yaml").is_file() {
            install_ice(&user_dir)?;
        } else {
            log("已检测到雾凇拼音，跳过下载。".into());
        }

        let mut warning = None;
        if include_grammar {
            on_step(3, total, "下载万象语法模型");
            if asset_file_size(&user_dir, WANXIANG_GRAMMAR_FILE) == 0 {
                if let Err(err) = install_gram(&user_dir) {
                    let msg = format!(
                        "万象语法模型下载未完成（{err:#}），已先部署雾凇拼音与采集插件，可稍后一键补装。"
                    );
                    log(msg.clone());
                    warning = Some(msg);
                }
            } else {
                log("已检测到万象语法模型，跳过下载。".into());
            }
        }

        on_step(total, total, "部署插件与最佳配置");
        log("正在应用最佳配置并部署小狼毫…".into());
        let result = deploy()?;
        Ok((result, warning))
    }

    fn setup_all(
        include_grammar: bool,
        on_step: &impl Fn(u8, u8, &str),
        log: &impl Fn(String),
        fuzzy: &RimeFuzzyConfig,
    ) -> Result<(RimeActionResult, Option<String>)> {
        setup_all_with(
            include_grammar,
            on_step,
            log,
            || {
                let (dir, deployer) = locations();
                (dir, deployer.is_some())
            },
            || install_weasel_only(log),
            |user_dir| install_rime_ice_files_only(user_dir, log),
            |user_dir| install_grammar_file_only(user_dir, log),
            || deploy_plugin(&["rime_ice".into()], fuzzy),
        )
    }

    fn install_ice_source(
        source: RimeIceSource,
        user_dir: &Path,
        log: &impl Fn(String),
    ) -> Result<()> {
        match source {
            RimeIceSource::LocalDir(dir) => {
                log(format!("使用雾凇拼音本地目录 {}", dir.display()));
                install_ice_dir(&dir, user_dir, log)
            }
            RimeIceSource::LocalZip(zip) => {
                log(format!("正在解压本地 ZIP {}", zip.display()));
                let files = InstallLogs::new()?;
                install_ice_dir(&expand_archive(&zip, &files)?, user_dir, log)
            }
            RimeIceSource::ArchiveZipUrl(url) => {
                let files = InstallLogs::new()?;
                install_ice_dir(&download_archive(&url, &files, log)?, user_dir, log)
            }
            RimeIceSource::GitRepoUrl(url) => {
                install_git_or_zip(&url, github_archive_url(&url).as_deref(), user_dir, log)
            }
        }
    }

    fn install_ice_dir(dir: &Path, user_dir: &Path, log: &impl Fn(String)) -> Result<()> {
        let root = locate_ice_root(dir)?;
        log("正在更新方案和词库…".into());
        install_ice_files(&root, user_dir)
    }

    fn install_git_or_zip(
        url: &str,
        zip_url: Option<&str>,
        user_dir: &Path,
        log: &impl Fn(String),
    ) -> Result<()> {
        let files = InstallLogs::new()?;
        let repo = files.0.join("rime-ice");
        log("正在通过 Git 下载雾凇拼音…".into());
        let Err(err) = clone_ice_repo(url, &repo, &files, log) else {
            return install_ice_dir(&repo, user_dir, log);
        };
        log(format!("Git 克隆失败：{err:#}"));
        if let Err(cleanup) = fs::remove_dir_all(&repo)
            && cleanup.kind() != io::ErrorKind::NotFound
        {
            log(format!("清理 Git 临时目录失败：{cleanup}"));
        }
        let url = zip_url.with_context(|| format!(
            "Git 克隆失败：{err:#}。无法推导此源的 ZIP 地址，请将 TYPERIARY_RIME_ICE_URL 指向 ZIP 地址、本地 ZIP 或本地目录。"
        ))?;
        log("正在回退到 ZIP 归档…".into());
        download_archive(url, &files, log)
            .and_then(|dir| install_ice_dir(&dir, user_dir, log))
            .with_context(|| format!("Git 克隆失败：{err:#}。ZIP 回退安装失败"))
    }

    fn clone_ice_repo(
        url: &str,
        repo: &Path,
        files: &InstallLogs,
        log: &impl Fn(String),
    ) -> Result<()> {
        let mut stderr = files.open("stderr")?;
        let mut command = quiet_command(Path::new("git.exe"));
        apply_windows_proxy(&mut command);
        let mut child = command
            .args(["clone", "--depth", "1", "--", url])
            .arg(repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdout(Stdio::null())
            .stderr(files.writer("stderr")?)
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    anyhow::anyhow!("未找到 git.exe，请检查 Git 是否已安装并位于 PATH 中")
                } else {
                    anyhow::Error::new(err).context("无法启动 git.exe")
                }
            })?;
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        loop {
            let status = child.try_wait();
            if let Ok(Some(status)) = status {
                stderr.drain(true, log)?;
                ensure!(status.success(), "git clone 退出状态为 {status}");
                return Ok(());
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
                stderr.drain(true, log)?;
                if let Err(err) = status {
                    return Err(err).context("无法获取 Git 下载状态");
                }
                anyhow::bail!("Git 克隆超时（180 秒）");
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn download_archive(url: &str, files: &InstallLogs, log: &impl Fn(String)) -> Result<PathBuf> {
        let uri: ureq::http::Uri = url.parse().context("ZIP 下载地址无效")?;
        ensure!(
            matches!(uri.scheme_str(), Some("http" | "https")) && uri.host().is_some(),
            "ZIP 下载地址必须使用 HTTP 或 HTTPS"
        );
        log("正在下载雾凇拼音 ZIP…".into());
        let zip = files.0.join("rime-ice.zip");
        let policy = RedirectPolicy::Standard {
            require_https_non_loopback: false,
        };
        download_file_resumable(
            url,
            &zip,
            256 * 1024 * 1024,
            "雾凇拼音 ZIP",
            &policy,
            &[],
            &RetryPolicy::for_asset(),
            None,
            &|_| {},
        )?;
        log("正在解压雾凇拼音 ZIP…".into());
        expand_archive(&zip, files)
    }

    fn expand_archive(zip: &Path, files: &InstallLogs) -> Result<PathBuf> {
        let dest = files.0.join("extracted");
        // Pass paths as data so spaces, quotes and PowerShell syntax stay literal.
        let output = quiet_command(Path::new("powershell.exe"))
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command",
                "[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::ExtractToDirectory($env:TYPERIARY_ICE_ZIP, $env:TYPERIARY_ICE_DEST)"])
            .env("TYPERIARY_ICE_ZIP", zip)
            .env("TYPERIARY_ICE_DEST", &dest)
            .output().context("无法启动 PowerShell 解压雾凇拼音 ZIP")?;
        ensure!(
            output.status.success(),
            "PowerShell 解压 ZIP 失败（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(dest)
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::RefCell;
        use tiny_http::{Response, Server};

        #[test]
        fn installs_local_zip_and_recovers_from_failed_clone_using_loopback_zip() -> Result<()> {
            let fixture = InstallLogs::new()?;
            let nested = fixture.0.join("rime-ice-main");
            fs::create_dir(&nested)?;
            for name in ["rime_ice.schema.yaml", "rime_ice.dict.yaml"] {
                fs::write(nested.join(name), "fixture")?;
            }
            let zip = fixture.0.join("本地 'ice' [1].zip");
            let status = quiet_command(Path::new("powershell.exe"))
                .args(["-NoProfile", "-NonInteractive", "-Command",
                    "Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::CreateFromDirectory($env:ICE_TEST_DIR, $env:ICE_TEST_ZIP, [System.IO.Compression.CompressionLevel]::Optimal, $true)"])
                .env("ICE_TEST_DIR", &nested).env("ICE_TEST_ZIP", &zip).status()?;
            assert!(status.success());
            let dest = fixture.0.join("local-user");
            install_ice_source(RimeIceSource::LocalZip(zip.clone()), &dest, &|_| {})?;
            assert_eq!(
                fs::read_to_string(dest.join("rime_ice.schema.yaml"))?,
                "fixture"
            );

            let missing_repo = fixture.0.join("absent.git");
            let dest = fixture.0.join("fallback-user");
            let archive = fs::read(zip)?;
            let server = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
            let url = format!(
                "http://{}/mirror.zip?version=1#download",
                server.server_addr()
            );
            let logs = RefCell::new(Vec::new());
            let done = std::sync::atomic::AtomicBool::new(false);
            let error = thread::scope(|scope| -> Result<anyhow::Error> {
                let mirror = scope.spawn(|| -> Result<()> {
                    let first = server
                        .recv_timeout(Duration::from_secs(15))?
                        .context("ZIP 回退未访问测试镜像")?;
                    assert_eq!(first.url(), "/mirror.zip?version=1");
                    first.respond(Response::from_data(archive))?;
                    let mut saw_503 = false;
                    while !done.load(std::sync::atomic::Ordering::Acquire) {
                        if let Some(request) = server.recv_timeout(Duration::from_millis(50))? {
                            assert_eq!(request.url(), "/mirror.zip?version=1");
                            request
                                .respond(Response::from_data(Vec::new()).with_status_code(503))?;
                            saw_503 = true;
                        }
                    }
                    ensure!(saw_503, "ZIP 回退未触发 503 测试请求");
                    Ok(())
                });
                let install = || {
                    install_git_or_zip(missing_repo.to_str().unwrap(), Some(&url), &dest, &|line| {
                        logs.borrow_mut().push(line)
                    })
                };
                install()?;
                let error = install().unwrap_err();
                done.store(true, std::sync::atomic::Ordering::Release);
                mirror.join().unwrap()?;
                Ok(error)
            })?;
            assert!(
                logs.borrow()
                    .iter()
                    .any(|line| line.contains("Git 克隆失败"))
            );
            assert_eq!(
                fs::read_to_string(dest.join("rime_ice.dict.yaml"))?,
                "fixture"
            );

            let message = format!("{error:#}");
            for cause in ["Git 克隆失败", "ZIP 回退安装失败", "503"] {
                assert!(message.contains(cause), "{message}");
            }
            Ok(())
        }

        #[test]
        fn asset_installers_support_local_file_and_loopback_http_with_truncation_cleanup()
        -> Result<()> {
            let dir = crate::test_support::ScratchDir::new()?;
            let user_dir = dir.path().join("user");
            fs::create_dir(&user_dir)?;
            let src_gram = dir.path().join("local.gram");
            fs::write(&src_gram, b"gram-payload-123")?;
            let logs = RefCell::new(Vec::new());
            install_asset_source(
                &WANXIANG_GRAMMAR_SPEC,
                resolve_asset_source(&WANXIANG_GRAMMAR_SPEC, Some(src_gram.to_str().unwrap()))?,
                &user_dir,
                &|line| logs.borrow_mut().push(line),
            )?;
            assert_eq!(
                fs::read(user_dir.join(WANXIANG_GRAMMAR_FILE))?,
                b"gram-payload-123"
            );

            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let server = std::thread::spawn(move || {
                for idx in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut req = [0u8; 1024];
                    let _ = stream.read(&mut req);
                    if idx == 0 {
                        let body: &[u8] = b"loopback-gram-ok";
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                    } else {
                        let header = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort";
                        let _ = stream.write_all(header.as_bytes());
                    }
                }
            });

            let gram_url = format!("http://{addr}/wanxiang-lts-zh-hans.gram");
            install_asset_source(
                &WANXIANG_GRAMMAR_SPEC,
                resolve_asset_source(&WANXIANG_GRAMMAR_SPEC, Some(&gram_url))?,
                &user_dir,
                &|line| logs.borrow_mut().push(line),
            )?;
            assert_eq!(
                fs::read(user_dir.join(WANXIANG_GRAMMAR_FILE))?,
                b"loopback-gram-ok"
            );

            let err = install_asset_source(
                &WANXIANG_GRAMMAR_SPEC,
                resolve_asset_source(&WANXIANG_GRAMMAR_SPEC, Some(&gram_url))?,
                &user_dir,
                &|line| logs.borrow_mut().push(line),
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("不完整") || msg.contains("读取万象语法模型数据流失败"),
                "{msg}"
            );
            assert_eq!(
                fs::read(user_dir.join(WANXIANG_GRAMMAR_FILE))?,
                b"loopback-gram-ok"
            );
            let leftovers: Vec<_> = fs::read_dir(&user_dir)?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty());
            server.join().unwrap();
            Ok(())
        }

        #[test]
        fn asset_url_validation_and_size_limit_reject_unsafe_inputs() -> Result<()> {
            assert_eq!(MAX_GRAMMAR_DOWNLOAD_BYTES, 1024 * 1024 * 1024);
            for invalid in [
                "https://user:pass@example.com/a.gram",
                "http://user@127.0.0.1:8080/a.gram",
                "http://example.com/a.gram",
            ] {
                assert!(
                    resolve_asset_source(&WANXIANG_GRAMMAR_SPEC, Some(invalid)).is_err(),
                    "{invalid}"
                );
            }
            for valid in [
                "http://127.0.0.1:8080/a.gram",
                "http://localhost/a.gram",
                "https://example.com/a.gram",
            ] {
                assert_eq!(
                    resolve_asset_source(&WANXIANG_GRAMMAR_SPEC, Some(valid))?,
                    AssetSource::HttpUrl(valid.into())
                );
            }

            let dir = crate::test_support::ScratchDir::new()?;
            let dest = dir.path().join(WANXIANG_GRAMMAR_FILE);
            let err_header = copy_stream_to_asset_with_limit(
                std::io::Cursor::new(b"small"),
                &dest,
                &WANXIANG_GRAMMAR_SPEC,
                Some(MAX_GRAMMAR_DOWNLOAD_BYTES + 1),
                MAX_GRAMMAR_DOWNLOAD_BYTES,
                &|_| {},
            )
            .unwrap_err();
            assert!(err_header.to_string().contains("上限"), "{err_header:#}");

            let err_stream = copy_stream_to_asset_with_limit(
                std::io::Cursor::new(vec![b'x'; 32]),
                &dest,
                &WANXIANG_GRAMMAR_SPEC,
                None,
                16,
                &|_| {},
            )
            .unwrap_err();
            assert!(err_stream.to_string().contains("上限"), "{err_stream:#}");
            assert!(!dest.exists());
            let leftovers: Vec<_> = fs::read_dir(dir.path())?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty());
            Ok(())
        }

        #[test]
        fn setup_all_skips_installed_and_degrades_gracefully_on_grammar_failure() -> Result<()> {
            let dir = crate::test_support::ScratchDir::new()?;
            let user_dir = dir.path().join("rime");
            fs::create_dir(&user_dir)?;
            fs::write(user_dir.join("rime_ice.schema.yaml"), "ice")?;

            // Case 1: include_grammar = true, grammar fails -> warning returned, deploy still runs once.
            let steps = RefCell::new(Vec::new());
            let deployed = RefCell::new(0usize);
            let (_, warning) = setup_all_with(
                true,
                &|idx, total, label| steps.borrow_mut().push((idx, total, label.to_owned())),
                &|_| {},
                || (user_dir.clone(), true),
                || anyhow::bail!("should skip weasel"),
                |_| anyhow::bail!("should skip ice"),
                |_| anyhow::bail!("simulated network timeout"),
                || {
                    *deployed.borrow_mut() += 1;
                    Ok(RimeActionResult {
                        user_dir: user_dir.clone(),
                        updated_schemas: vec!["rime_ice".into()],
                        lua_changed: true,
                        redeployed: true,
                    })
                },
            )?;
            assert_eq!(*deployed.borrow(), 1);
            assert!(warning.is_some_and(|w| w.contains("万象语法模型下载未完成")));
            assert_eq!(steps.borrow().len(), 4);
            assert_eq!(steps.borrow()[0].1, 4);

            // Case 2: include_grammar = false -> only 3 steps, no warning.
            let steps2 = RefCell::new(Vec::new());
            let (_, warning2) = setup_all_with(
                false,
                &|idx, total, label| steps2.borrow_mut().push((idx, total, label.to_owned())),
                &|_| {},
                || (user_dir.clone(), true),
                || anyhow::bail!("should skip weasel"),
                |_| anyhow::bail!("should skip ice"),
                |_| anyhow::bail!("should skip grammar"),
                || {
                    Ok(RimeActionResult {
                        user_dir: user_dir.clone(),
                        updated_schemas: vec!["rime_ice".into()],
                        lua_changed: false,
                        redeployed: true,
                    })
                },
            )?;
            assert!(warning2.is_none());
            assert_eq!(steps2.borrow().len(), 3);
            assert_eq!(steps2.borrow()[2].0, 3);
            Ok(())
        }

        #[test]
        fn switch_weasel_verifies_version_and_deploys_or_rejects_stale_0_18_0() -> Result<()> {
            let dir = crate::test_support::ScratchDir::new()?;
            let user_dir = dir.path().join("rime");
            fs::create_dir(&user_dir)?;

            // Happy path: 4 ordered steps, verifies 0.17.4, deploys once.
            let steps = RefCell::new(Vec::new());
            let deployed = RefCell::new(0usize);
            let res = switch_weasel_with(
                &|idx, total, label| steps.borrow_mut().push((idx, total, label.to_owned())),
                &|_| {},
                || {},
                || Ok(()),
                || Ok(()),
                || (true, Some("0.17.4".into())),
                || {
                    *deployed.borrow_mut() += 1;
                    Ok(RimeActionResult {
                        user_dir: user_dir.clone(),
                        updated_schemas: vec!["rime_ice".into()],
                        lua_changed: false,
                        redeployed: true,
                    })
                },
            )?;
            assert!(res.redeployed);
            assert_eq!(*deployed.borrow(), 1);
            assert_eq!(steps.borrow().len(), 4);
            assert_eq!(steps.borrow()[3].0, 4);

            // Failure path: if 0.18.0 is still installed (e.g., UAC cancelled), refuse to report success.
            let err = switch_weasel_with(
                &|_, _, _| {},
                &|_| {},
                || {},
                || Ok(()),
                || Ok(()),
                || (true, Some("0.18.0".into())),
                || anyhow::bail!("must not deploy when 0.18.0 remains"),
            )
            .unwrap_err();
            assert!(err.to_string().contains("0.18.0"), "{err:#}");

            // SHA-256 verified installer download rejects tampered stream and leaves no .tmp file.
            use sha2::{Digest, Sha256};
            use std::net::TcpListener;
            use tiny_http::{Response, Server};

            let payload = b"fake-weasel-installer-bytes".to_vec();
            let expected = hex::encode(Sha256::digest(&payload));
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let server = Server::from_listener(listener, None)
                .map_err(|err| anyhow::anyhow!("mock server: {err}"))?;
            let payload_srv = payload.clone();
            let _srv = thread::spawn(move || {
                for req in server.incoming_requests() {
                    let body = if req.url() == "/ok.exe" {
                        payload_srv.clone()
                    } else {
                        b"tampered".to_vec()
                    };
                    let _ = req.respond(Response::from_data(body));
                }
            });

            let dest_ok = dir.path().join("ok.exe");
            download_verified_weasel_installer(
                &format!("http://{addr}/ok.exe"),
                &dest_ok,
                &expected,
                1024,
                &|_| {},
            )?;
            assert_eq!(fs::read(&dest_ok)?, payload);

            let dest_bad = dir.path().join("bad.exe");
            let mismatch = download_verified_weasel_installer(
                &format!("http://{addr}/bad.exe"),
                &dest_bad,
                &expected,
                1024,
                &|_| {},
            )
            .unwrap_err();
            assert!(mismatch.to_string().contains("SHA-256"), "{mismatch:#}");
            assert!(!dest_bad.exists());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rime::{
            ASCII_SWITCH_PATCH_MARKER, CONTEXT_PATCH_MARKER, CORRECTOR_PATCH_MARKER,
            FUZZY_PATCH_MARKER, PATCH_MARKER, PREDICT_PATCH_MARKER, PUNCT_PATCH_MARKER,
        },
        test_support::ScratchDir,
    };

    #[test]
    fn resolves_ice_urls_and_derives_only_matching_github_archives() -> Result<()> {
        for value in [None, Some("  ")] {
            assert_eq!(
                resolve_rime_ice_source(value)?,
                RimeIceSource::GitRepoUrl(ICE_REPO.into())
            );
        }
        for url in [
            "https://mirror.test/ice.ZIP?token=example#file",
            "http://mirror.test/a.zip#main",
        ] {
            assert_eq!(
                resolve_rime_ice_source(Some(url))?,
                RimeIceSource::ArchiveZipUrl(url.into())
            );
        }
        for url in [
            ICE_REPO,
            "https://mirror.test/repo?name=f.zip",
            "https://example.zip",
            "git://mirror.test/ice",
            "ssh://git@mirror.test/ice.git",
            "git@mirror.test:ice.git",
            "file:///offline/ice",
        ] {
            assert_eq!(
                resolve_rime_ice_source(Some(url))?,
                RimeIceSource::GitRepoUrl(url.into())
            );
        }
        assert_eq!(
            github_archive_url(ICE_REPO).as_deref(),
            Some("https://github.com/iDvel/rime-ice/archive/refs/heads/main.zip")
        );
        for url in [
            "https://github.com/org/fork.git?ref=example#file",
            "ssh://git@github.com/org/fork.git",
            "git@github.com:org/fork.git",
        ] {
            assert_eq!(
                github_archive_url(url).as_deref(),
                Some("https://github.com/org/fork/archive/refs/heads/main.zip")
            );
        }
        for url in [
            "https://github.com.mirror.test/org/fork.git",
            "https://mirror.test/org/fork.git",
            "file:///org/fork.git",
        ] {
            assert!(github_archive_url(url).is_none());
        }
        Ok(())
    }

    #[test]
    fn resolves_local_ice_sources_and_reports_invalid_paths() -> Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path();
        assert_eq!(
            resolve_rime_ice_source(path.to_str())?,
            RimeIceSource::LocalDir(path.into())
        );
        let zip = path.join("offline.ZiP");
        fs::write(&zip, b"")?;
        assert_eq!(
            resolve_rime_ice_source(zip.to_str())?,
            RimeIceSource::LocalZip(zip)
        );
        let missing = path.join("missing.zip");
        assert!(
            resolve_rime_ice_source(missing.to_str())
                .unwrap_err()
                .to_string()
                .contains("missing.zip")
        );
        let other = path.join("ice.txt");
        fs::write(&other, b"")?;
        assert!(resolve_rime_ice_source(other.to_str()).is_err());
        Ok(())
    }

    #[test]
    fn locates_flat_or_single_nested_ice_root() -> Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path();
        let hidden = path.join(".hidden");
        let nested = path.join("rime-ice-main");
        fs::create_dir(&hidden)?;
        fs::write(hidden.join("rime_ice.schema.yaml"), "")?;
        assert!(
            locate_ice_root(path)
                .unwrap_err()
                .to_string()
                .contains("未找到")
        );
        fs::create_dir(&nested)?;
        fs::write(nested.join("rime_ice.schema.yaml"), "")?;
        assert_eq!(locate_ice_root(path)?, nested);
        let second = path.join("second");
        fs::create_dir(&second)?;
        fs::write(second.join("rime_ice.schema.yaml"), "")?;
        assert!(
            locate_ice_root(path)
                .unwrap_err()
                .to_string()
                .contains("多个")
        );
        fs::write(path.join("rime_ice.schema.yaml"), "")?;
        assert_eq!(locate_ice_root(path)?, path);
        for subdir in [hidden, nested, second] {
            fs::remove_dir_all(subdir)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_linked_ice_source_root_child_and_schema() -> Result<()> {
        let dir = ScratchDir::new()?;
        let target = ScratchDir::new()?;
        let schema = target.path().join("rime_ice.schema.yaml");
        fs::write(&schema, "")?;
        let link = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(target.path(), &link)?;
        #[cfg(windows)]
        {
            // A directory junction exercises reparse-point checks even without symlink privileges.
            let status = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command",
                    "New-Item -ItemType Junction -Path $env:ICE_TEST_LINK -Target $env:ICE_TEST_TARGET -ErrorAction Stop | Out-Null"])
                .env("ICE_TEST_LINK", &link).env("ICE_TEST_TARGET", target.path()).status()?;
            assert!(status.success());
        }
        assert!(
            resolve_rime_ice_source(link.to_str())
                .unwrap_err()
                .to_string()
                .contains("链接")
        );
        assert!(
            locate_ice_root(&link)
                .unwrap_err()
                .to_string()
                .contains("链接")
        );
        assert!(
            locate_ice_root(dir.path())
                .unwrap_err()
                .to_string()
                .contains("链接")
        );
        let linked_schema = dir.path().join("rime_ice.schema.yaml");
        #[cfg(unix)]
        {
            fs::remove_file(&link)?;
            std::os::unix::fs::symlink(&schema, &linked_schema)?;
        }
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&schema, &linked_schema) {
            Ok(()) => fs::remove_dir(&link)?,
            // Unprivileged Windows also has to reject a reparse point at the schema path.
            Err(err) if err.raw_os_error() == Some(1314) => fs::rename(&link, &linked_schema)?,
            Err(err) => return Err(err.into()),
        }
        assert!(
            locate_ice_root(dir.path())
                .unwrap_err()
                .to_string()
                .contains("链接")
        );
        #[cfg(windows)]
        if linked_schema.is_dir() {
            fs::remove_dir(&linked_schema)?;
        }
        Ok(())
    }

    #[test]
    fn manual_weasel_hint_preserves_reason_and_explains_redeployment() {
        for reason in [
            "未找到 winget.exe",
            "winget 退出码 42",
            "未找到 WeaselDeployer.exe",
        ] {
            let hint = weasel_manual_install_hint(reason);
            for detail in [
                reason,
                "https://github.com/rime/weasel/releases",
                "手动安装",
                "部署小狼毫采集插件",
                "重新部署",
            ] {
                assert!(hint.contains(detail));
            }
        }
    }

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
        let legacy_schema =
            format!("{original}  \"predictor/db\": predict-zhs.db {PREDICT_PATCH_MARKER}\r\n");
        fs::write(
            dir.path().join("default.yaml"),
            "schema_list: [{schema: rime_ice}, {schema: luna_pinyin}]\n",
        )?;
        fs::write(&schema, &legacy_schema)?;
        fs::create_dir_all(dir.path().join("lua"))?;
        fs::write(dir.path().join(LEGACY_PREDICT_GUARD_PLUGIN), "stale guard")?;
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
        assert_eq!(
            fs::read_to_string(dir.path().join(CONTEXT_PLUGIN))?,
            RIME_CONTEXT_LUA_SCRIPT
        );
        assert!(!dir.path().join(LEGACY_PREDICT_GUARD_PLUGIN).exists());
        assert_eq!(
            fs::read_to_string(dir.path().join(CANTONESE_DICT_FILE))?,
            RIME_CANTONESE_DICT
        );
        let yaml = fs::read_to_string(&schema)?;
        assert!(yaml.contains(CORRECTOR_PATCH_MARKER) && yaml.contains(PUNCT_PATCH_MARKER));
        assert!(yaml.contains(CONTEXT_PATCH_MARKER));
        assert!(!yaml.contains(PREDICT_PATCH_MARKER));
        assert!(!yaml.contains(FUZZY_PATCH_MARKER));
        let default_custom = fs::read_to_string(dir.path().join("default.custom.yaml"))?;
        assert!(default_custom.contains(ASCII_SWITCH_PATCH_MARKER));
        assert_eq!(patched_schemas(dir.path()), first.updated_schemas);
        let second = deploy_plugin_to(dir.path(), None, &[])?;
        assert!(!second.lua_changed && second.updated_schemas.is_empty());
        let removed = uninstall_plugin_from(dir.path(), None)?;
        assert_eq!(removed.updated_schemas, first.updated_schemas);
        assert!(removed.lua_changed);
        assert_eq!(fs::read_to_string(&schema)?, original);
        assert!(!dir.path().join("luna_pinyin.custom.yaml").exists());
        assert!(!dir.path().join("default.custom.yaml").exists());
        assert!(!dir.path().join(PLUGIN).exists());
        assert!(!dir.path().join(CORRECTOR_PLUGIN).exists());
        assert!(!dir.path().join(CONTEXT_PLUGIN).exists());
        assert!(!dir.path().join(LEGACY_PREDICT_GUARD_PLUGIN).exists());
        assert!(!dir.path().join(CANTONESE_DICT_FILE).exists());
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
            assert_eq!(
                yaml.contains(CONTEXT_PATCH_MARKER),
                pinyin.contains(&id),
                "{id}"
            );
        }

        let fuzzy = RimeFuzzyConfig {
            enabled: false,
            smart_corrector: false,
            direct_punct: false,
            context_rerank: false,
            ..Default::default()
        };
        let disabled = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert_eq!(disabled.updated_schemas, schemas);
        for id in schemas {
            let yaml = fs::read_to_string(schema_path(id))?;
            assert!(yaml.contains(PATCH_MARKER), "{id}");
            assert!(!yaml.contains(FUZZY_PATCH_MARKER), "{id}");
            assert!(
                !yaml.contains(CORRECTOR_PATCH_MARKER)
                    && !yaml.contains(PUNCT_PATCH_MARKER)
                    && !yaml.contains(CONTEXT_PATCH_MARKER),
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

    #[test]
    fn weasel_horizontal_grammar_cantonese_context_and_ascii_follow_config() -> Result<()> {
        let dir = ScratchDir::new()?;
        let original_default =
            "patch:\n  schema_list:\n    - schema: rime_ice\n    - schema: double_pinyin\n";
        fs::write(dir.path().join("default.custom.yaml"), original_default)?;
        let enabled = RimeFuzzyConfig::default();
        deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &enabled)?;

        let weasel = fs::read_to_string(dir.path().join("weasel.custom.yaml"))?;
        assert!(weasel.contains("style/horizontal"));
        assert!(weasel.contains("firefly_glow_light"));
        assert!(weasel.contains("\"style/inline_preedit\": true"));
        let default_yaml = fs::read_to_string(dir.path().join("default.custom.yaml"))?;
        assert!(default_yaml.contains("schema_list:"));
        assert!(default_yaml.contains("ascii_composer/switch_key/Shift_L"));
        assert!(default_yaml.contains("ascii_composer/switch_key/Shift_R"));
        assert!(default_yaml.contains("ascii_composer/switch_key/Caps_Lock"));
        assert_eq!(patched_schemas(dir.path()), ["double_pinyin", "rime_ice"]);
        let ice_without_assets = fs::read_to_string(dir.path().join("rime_ice.custom.yaml"))?;
        assert!(!ice_without_assets.contains("grammar/language"));
        assert!(ice_without_assets.contains("typeriary_cantonese"));
        assert!(ice_without_assets.contains("lua_filter@*typeriary_context"));
        assert!(dir.path().join(CANTONESE_DICT_FILE).is_file());
        assert!(dir.path().join(CONTEXT_PLUGIN).is_file());
        assert!(
            !fs::read_to_string(dir.path().join("double_pinyin.custom.yaml"))?
                .contains("typeriary_cantonese")
        );
        assert!(
            !fs::read_to_string(dir.path().join("double_pinyin.custom.yaml"))?
                .contains("lua_filter@*typeriary_context")
        );

        fs::write(dir.path().join(WANXIANG_GRAMMAR_FILE), b"fake-gram")?;
        deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &enabled)?;
        let ice_with_assets = fs::read_to_string(dir.path().join("rime_ice.custom.yaml"))?;
        assert!(ice_with_assets.contains("grammar/language"));
        assert!(ice_with_assets.contains("collocation_penalty\": -12"));
        assert!(ice_with_assets.contains("non_collocation_penalty\": -12"));
        assert!(ice_with_assets.contains("weak_collocation_penalty\": -24"));
        assert!(
            !fs::read_to_string(dir.path().join("double_pinyin.custom.yaml"))?
                .contains("grammar/language")
        );

        let stacked = RimeFuzzyConfig {
            theme_mode: RimeThemeMode::FireflyStacked,
            ..Default::default()
        };
        deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &stacked)?;
        let weasel_stacked = fs::read_to_string(dir.path().join("weasel.custom.yaml"))?;
        assert!(weasel_stacked.contains("\"style/inline_preedit\": false"));

        let disabled = RimeFuzzyConfig {
            horizontal_candidates: false,
            theme_mode: RimeThemeMode::Default,
            grammar_model: false,
            cantonese_mix: false,
            context_rerank: false,
            ascii_commit_code: false,
            auto_pair_punct: false,
            lock_half_shape: false,
            ..Default::default()
        };
        deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &disabled)?;
        assert!(!dir.path().join("weasel.custom.yaml").exists());
        assert!(!dir.path().join(CANTONESE_DICT_FILE).exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("default.custom.yaml"))?,
            original_default
        );
        let ice_disabled = fs::read_to_string(dir.path().join("rime_ice.custom.yaml"))?;
        assert!(!ice_disabled.contains("grammar/language"));
        assert!(!ice_disabled.contains("typeriary_cantonese"));
        assert!(!ice_disabled.contains("lua_filter@*typeriary_context"));
        assert!(!ice_disabled.contains("typeriary/auto_pair_punct"));
        assert!(!ice_disabled.contains("typeriary/lock_half_shape"));

        deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &enabled)?;
        assert!(dir.path().join("weasel.custom.yaml").exists());
        assert!(dir.path().join(CANTONESE_DICT_FILE).exists());
        assert!(
            fs::read_to_string(dir.path().join("default.custom.yaml"))?
                .contains(ASCII_SWITCH_PATCH_MARKER)
        );
        assert!(
            fs::read_to_string(dir.path().join("default.custom.yaml"))?
                .contains(crate::rime::HALF_SHAPE_PATCH_MARKER)
        );
        let ice_enabled = fs::read_to_string(dir.path().join("rime_ice.custom.yaml"))?;
        assert!(ice_enabled.contains("typeriary/auto_pair_punct"));
        assert!(ice_enabled.contains("typeriary/lock_half_shape"));
        uninstall_plugin_from(dir.path(), None)?;
        assert!(!dir.path().join("weasel.custom.yaml").exists());
        assert!(!dir.path().join(CANTONESE_DICT_FILE).exists());
        assert!(!dir.path().join(CONTEXT_PLUGIN).exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("default.custom.yaml"))?,
            original_default
        );
        assert!(dir.path().join(WANXIANG_GRAMMAR_FILE).exists());
        fs::remove_dir(dir.path().join("lua"))?;
        Ok(())
    }

    #[test]
    fn redeploy_timeout_expands_when_grammar_model_exists() -> Result<()> {
        let dir = ScratchDir::new()?;
        assert_eq!(redeploy_timeout(dir.path()), Duration::from_secs(60));
        fs::write(dir.path().join(WANXIANG_GRAMMAR_FILE), b"grammar")?;
        assert_eq!(redeploy_timeout(dir.path()), Duration::from_secs(120));
        Ok(())
    }

    #[test]
    fn detects_weasel_version_from_deployer_or_yaml_and_warns_only_on_0_18_0() -> Result<()> {
        let dir = ScratchDir::new()?;
        let dep_0174 = Path::new(r"C:\Program Files\Rime\weasel-0.17.4\WeaselDeployer.exe");
        let dep_0180 = Path::new(r"C:\Program Files\Rime\weasel-0.18.0\WeaselDeployer.exe");
        let dep_0181 = Path::new(r"C:\Program Files\Rime\weasel-0.18.1\WeaselDeployer.exe");
        let dep_custom = Path::new(r"C:\CustomRime\WeaselDeployer.exe");

        assert_eq!(
            detect_weasel_version(Some(dep_0174), dir.path()).as_deref(),
            Some("0.17.4")
        );
        assert_eq!(
            detect_weasel_version(Some(dep_0180), dir.path()).as_deref(),
            Some("0.18.0")
        );
        assert_eq!(detect_weasel_version(Some(dep_custom), dir.path()), None);

        // Fallback to installation.yaml / weasel.custom.yaml when directory name has no version.
        fs::write(
            dir.path().join("installation.yaml"),
            "distribution_code_name: Weasel\ndistribution_version: \"0.18.0\"\n",
        )?;
        assert_eq!(
            detect_weasel_version(Some(dep_custom), dir.path()).as_deref(),
            Some("0.18.0")
        );
        // Deployer directory remains authoritative over stale YAML metadata.
        assert_eq!(
            detect_weasel_version(Some(dep_0174), dir.path()).as_deref(),
            Some("0.17.4")
        );

        assert!(weasel_version_warning(None).is_none());
        assert!(weasel_version_warning(Some("0.17.4")).is_none());
        assert!(weasel_version_warning(Some("0.18.1")).is_none());
        assert!(
            weasel_version_warning(Some("0.18.0"))
                .is_some_and(|msg| msg.contains("0.18.0") && msg.contains("0.17.4"))
        );
        assert!(
            weasel_version_warning(Some("0.18.0.0")).is_some_and(|msg| msg.contains("0.18.0.0"))
        );
        assert_eq!(
            parse_weasel_version_from_deployer(dep_0181).as_deref(),
            Some("0.18.1")
        );
        Ok(())
    }

    #[test]
    fn uppercase_english_digit_selection_patch_applies_per_schema_and_detects_upgrade_sync()
    -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("rime_ice.schema.yaml"),
            "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA`\n",
        )?;
        fs::write(
            dir.path().join("double_pinyin_flypy.schema.yaml"),
            "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA`\n",
        )?;
        fs::write(
            dir.path().join("melt_eng.schema.yaml"),
            "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA\n",
        )?;
        fs::write(
            dir.path().join("radical_pinyin.schema.yaml"),
            "speller:\n  alphabet: \"abcdefghijklmnopqrstuvwxyz;\"\n",
        )?;
        fs::write(
            dir.path().join("t9.schema.yaml"),
            "speller:\n  alphabet: zyxwvutsrqponmlkjihgfedcbaZYXWVUTSRQPONMLKJIHGFEDCBA9876543210=\n",
        )?;
        fs::write(
            dir.path().join("default.yaml"),
            "schema_list: [{schema: rime_ice}, {schema: luna_pinyin}]\n",
        )?;

        let fuzzy = RimeFuzzyConfig::default();
        // Before plugin deployment, plugin_needs_sync_in must stay false so opt-out users are untouched.
        assert!(!plugin_needs_sync_in(dir.path(), &fuzzy));

        deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert!(!plugin_needs_sync_in(dir.path(), &fuzzy));

        for should_clear in ["rime_ice", "double_pinyin_flypy", "melt_eng"] {
            let yaml = fs::read_to_string(dir.path().join(format!("{should_clear}.custom.yaml")))?;
            assert!(
                yaml.contains("\"recognizer/patterns/uppercase\": \"\" # typeriary-uppercase"),
                "{should_clear} should clear uppercase recognizer: {yaml}"
            );
        }
        for keep_default in ["luna_pinyin", "radical_pinyin", "t9"] {
            let yaml = fs::read_to_string(dir.path().join(format!("{keep_default}.custom.yaml")))?;
            assert!(
                !yaml.contains("recognizer/patterns/uppercase"),
                "{keep_default} must not clear uppercase recognizer: {yaml}"
            );
        }

        // Simulate an upgraded client whose existing rime_ice.custom.yaml lacks # typeriary-uppercase.
        let ice_custom = dir.path().join("rime_ice.custom.yaml");
        let legacy = fs::read_to_string(&ice_custom)?
            .lines()
            .filter(|l| !l.contains("# typeriary-uppercase"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&ice_custom, legacy)?;
        assert!(plugin_needs_sync_in(dir.path(), &fuzzy));

        let synced = deploy_plugin_with_fuzzy_to(dir.path(), None, &[], &fuzzy)?;
        assert_eq!(synced.updated_schemas, ["rime_ice"]);
        assert!(!plugin_needs_sync_in(dir.path(), &fuzzy));

        uninstall_plugin_from(dir.path(), None)?;
        for id in [
            "rime_ice",
            "double_pinyin_flypy",
            "melt_eng",
            "luna_pinyin",
            "radical_pinyin",
            "t9",
        ] {
            assert!(
                !dir.path().join(format!("{id}.custom.yaml")).exists(),
                "{id}"
            );
        }
        Ok(())
    }

    #[test]
    fn classifies_weasel_ipc_split_brain_from_disk_and_mapped_modules() {
        // Minimal synthetic PE32+ header with SizeOfImage = 1_114_112 at opt + 56.
        let mut pe = vec![0u8; 256];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        let opt = 0x80 + 24;
        pe[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        pe[opt + 56..opt + 60].copy_from_slice(&1_114_112u32.to_le_bytes());
        assert_eq!(pe_size_of_image_from_header(&pe), Some(1_114_112));
        assert_eq!(pe_size_of_image_from_header(b"not-a-pe"), None);

        // 1. Healthy matching disk lengths and matching mapped module.
        assert_eq!(
            classify_weasel_ipc_state(
                Some(1_090_048),
                Some(1_090_048),
                Some(909_312),
                Some(909_312),
                Some(1_114_112),
                &[
                    (
                        r"\Device\HarddiskVolume3\Windows\System32\weasel.dll".into(),
                        1_114_112,
                    ),
                    (
                        r"\Device\HarddiskVolume3\Program Files\Rime\weasel-0.17.4\WeaselServer.exe"
                            .into(),
                        2_300_000,
                    ),
                ],
            ),
            WeaselIpcHealth::Healthy
        );

        // 2. Disk System32\weasel.dll size differs from <WeaselRoot>\weaselx64.dll.
        assert_eq!(
            classify_weasel_ipc_state(
                Some(1_090_048),
                Some(1_150_000),
                Some(909_312),
                Some(909_312),
                Some(1_114_112),
                &[],
            ),
            WeaselIpcHealth::DiskDllMismatch
        );

        // 3. Running app still maps renamed `weasel.dll.old.0` from before version switch.
        assert_eq!(
            classify_weasel_ipc_state(
                Some(1_090_048),
                Some(1_090_048),
                Some(909_312),
                Some(909_312),
                Some(1_114_112),
                &[(
                    r"\Device\HarddiskVolume3\Windows\System32\weasel.dll.old.0".into(),
                    1_114_112,
                )],
            ),
            WeaselIpcHealth::PendingSignOut
        );

        // 4. Running x64 app maps a different SizeOfImage than <WeaselRoot>\weaselx64.dll.
        assert_eq!(
            classify_weasel_ipc_state(
                Some(1_090_048),
                Some(1_090_048),
                Some(909_312),
                Some(909_312),
                Some(1_114_112),
                &[(
                    r"\Device\HarddiskVolume3\Windows\System32\weasel.dll".into(),
                    1_245_184,
                )],
            ),
            WeaselIpcHealth::PendingSignOut
        );

        // 5. 32-bit SysWOW64\weasel.dll has a different SizeOfImage than x64 — must not false-positive.
        assert_eq!(
            classify_weasel_ipc_state(
                Some(1_090_048),
                Some(1_090_048),
                Some(909_312),
                Some(909_312),
                Some(1_114_112),
                &[(
                    r"\Device\HarddiskVolume3\Windows\SysWOW64\weasel.dll".into(),
                    950_272,
                )],
            ),
            WeaselIpcHealth::Healthy
        );
    }
}
