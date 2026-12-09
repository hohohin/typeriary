use std::{
    env, fs,
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{gateway::PromptOverrides, vault::Vault};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    #[default]
    LocalOllama,
    CustomApi,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    RimeHybrid,
    LegacyUiaOcr,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RimeFuzzyConfig {
    pub enabled: bool,
    pub zh_ch_sh: bool,
    pub n_l: bool,
    pub r_l: bool,
    pub f_h: bool,
    pub an_ang: bool,
    pub en_eng: bool,
    pub in_ing: bool,
    pub typo_correction: bool,
    pub smart_corrector: bool,
    pub direct_punct: bool,
}

impl Default for RimeFuzzyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            zh_ch_sh: true,
            n_l: false,
            r_l: false,
            f_h: false,
            an_ang: true,
            en_eng: true,
            in_ing: true,
            typo_correction: false,
            smart_corrector: true,
            direct_punct: true,
        }
    }
}

#[derive(Default, Deserialize)]
pub struct RimeFuzzyUpdate {
    pub enabled: Option<bool>,
    pub zh_ch_sh: Option<bool>,
    pub n_l: Option<bool>,
    pub r_l: Option<bool>,
    pub f_h: Option<bool>,
    pub an_ang: Option<bool>,
    pub en_eng: Option<bool>,
    pub in_ing: Option<bool>,
    pub typo_correction: Option<bool>,
    pub smart_corrector: Option<bool>,
    pub direct_punct: Option<bool>,
}

impl RimeFuzzyConfig {
    fn updated(self, update: RimeFuzzyUpdate) -> Self {
        Self {
            enabled: update.enabled.unwrap_or(self.enabled),
            zh_ch_sh: update.zh_ch_sh.unwrap_or(self.zh_ch_sh),
            n_l: update.n_l.unwrap_or(self.n_l),
            r_l: update.r_l.unwrap_or(self.r_l),
            f_h: update.f_h.unwrap_or(self.f_h),
            an_ang: update.an_ang.unwrap_or(self.an_ang),
            en_eng: update.en_eng.unwrap_or(self.en_eng),
            in_ing: update.in_ing.unwrap_or(self.in_ing),
            typo_correction: update.typo_correction.unwrap_or(self.typo_correction),
            smart_corrector: update.smart_corrector.unwrap_or(self.smart_corrector),
            direct_punct: update.direct_punct.unwrap_or(self.direct_punct),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslateEnterMode {
    #[default]
    Original,
    Translation,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslateTarget {
    #[default]
    AutoZhEn,
    English,
    Chinese,
    Japanese,
    Korean,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslateProviderMode {
    #[default]
    FollowMain,
    LocalOllama,
    CustomApi,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TranslateConfig {
    pub enabled: bool,
    pub enter_mode: TranslateEnterMode,
    pub target: TranslateTarget,
    pub provider_mode: TranslateProviderMode,
    pub local_model: String,
    pub api_endpoint: String,
    pub api_model: String,
    #[cfg_attr(windows, serde(default, with = "protected_api_key"))]
    pub api_key: Option<String>,
    pub debounce_ms: u64,
    #[serde(default)]
    pub pinned_position: Option<(i32, i32)>,
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            enter_mode: TranslateEnterMode::Original,
            target: TranslateTarget::AutoZhEn,
            provider_mode: TranslateProviderMode::FollowMain,
            local_model: String::new(),
            api_endpoint: String::new(),
            api_model: String::new(),
            api_key: None,
            debounce_ms: 200,
            pinned_position: None,
        }
    }
}

#[derive(Serialize)]
pub struct PublicTranslateConfig {
    pub enabled: bool,
    pub enter_mode: TranslateEnterMode,
    pub target: TranslateTarget,
    pub provider_mode: TranslateProviderMode,
    pub local_model: String,
    pub api_endpoint: String,
    pub api_model: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub debounce_ms: u64,
    #[serde(default)]
    pub pinned_position: Option<(i32, i32)>,
}

#[derive(Default, Deserialize)]
pub struct TranslateUpdate {
    pub enabled: Option<bool>,
    pub enter_mode: Option<TranslateEnterMode>,
    pub target: Option<TranslateTarget>,
    pub provider_mode: Option<TranslateProviderMode>,
    pub local_model: Option<String>,
    pub api_endpoint: Option<String>,
    pub api_model: Option<String>,
    pub api_key: Option<String>,
    pub clear_api_key: Option<bool>,
    pub debounce_ms: Option<u64>,
    pub pinned_position: Option<(i32, i32)>,
    pub clear_pinned_position: Option<bool>,
}

impl TranslateConfig {
    fn updated(&self, update: TranslateUpdate) -> Self {
        Self {
            enabled: update.enabled.unwrap_or(self.enabled),
            enter_mode: update.enter_mode.unwrap_or(self.enter_mode),
            target: update.target.unwrap_or(self.target),
            provider_mode: update.provider_mode.unwrap_or(self.provider_mode),
            local_model: update
                .local_model
                .unwrap_or_else(|| self.local_model.clone()),
            api_endpoint: update
                .api_endpoint
                .unwrap_or_else(|| self.api_endpoint.clone()),
            api_model: update.api_model.unwrap_or_else(|| self.api_model.clone()),
            api_key: updated_key(&self.api_key, update.api_key, update.clear_api_key),
            debounce_ms: update.debounce_ms.unwrap_or(self.debounce_ms),
            pinned_position: if update.clear_pinned_position == Some(true) {
                None
            } else {
                update.pinned_position.or(self.pinned_position)
            },
        }
    }

    fn public(&self) -> PublicTranslateConfig {
        PublicTranslateConfig {
            enabled: self.enabled,
            enter_mode: self.enter_mode,
            target: self.target,
            provider_mode: self.provider_mode,
            local_model: self.local_model.clone(),
            api_endpoint: self.api_endpoint.clone(),
            api_model: self.api_model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            debounce_ms: self.debounce_ms,
            pinned_position: self.pinned_position,
        }
    }
}

fn updated_key(
    current: &Option<String>,
    key: Option<String>,
    clear: Option<bool>,
) -> Option<String> {
    key.or_else(|| {
        if clear == Some(true) {
            None
        } else {
            current.clone()
        }
    })
}

fn valid_api_key(key: Option<&str>) -> bool {
    key.is_none_or(|key| {
        let key = key.strip_prefix("Bearer ").unwrap_or(key);
        !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic())
    })
}

fn api_key_hint(key: Option<&str>) -> Option<String> {
    key.map(|key| {
        let key = key.strip_prefix("Bearer ").unwrap_or(key);
        if key.len() >= 12 && key.is_ascii() {
            format!(
                "{}...{}",
                if key.starts_with("sk-") { "sk-" } else { "" },
                &key[key.len() - 4..]
            )
        } else {
            "[credential hidden]".to_owned()
        }
    })
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct GuiConfig {
    pub mode: BackendMode,
    #[serde(default)]
    pub capture_mode: CaptureMode,
    #[serde(default)]
    pub rime_fuzzy: RimeFuzzyConfig,
    pub translate: TranslateConfig,
    pub local_model: String,
    pub ollama_base_url: String,
    pub api_endpoint: String,
    pub api_model: String,
    #[cfg_attr(windows, serde(default, with = "protected_api_key"))]
    pub api_key: Option<String>,
    pub timeout_secs: u64,
    pub wechat_hud: bool,
    pub disable_wechat: bool,
    pub register_peers: bool,
    #[serde(default)]
    pub prompts: PromptOverrides,
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            mode: BackendMode::LocalOllama,
            capture_mode: CaptureMode::default(),
            rime_fuzzy: RimeFuzzyConfig::default(),
            translate: TranslateConfig::default(),
            local_model: "qwen3.5:9b".into(),
            ollama_base_url: "http://127.0.0.1:11434".into(),
            api_endpoint: String::new(),
            api_model: String::new(),
            api_key: None,
            timeout_secs: 180,
            wechat_hud: false,
            disable_wechat: false,
            register_peers: true,
            prompts: PromptOverrides::default(),
        }
    }
}

#[derive(Serialize)]
pub struct PublicConfig {
    pub mode: BackendMode,
    #[serde(default)]
    pub capture_mode: CaptureMode,
    #[serde(default)]
    pub rime_fuzzy: RimeFuzzyConfig,
    pub translate: PublicTranslateConfig,
    pub local_model: String,
    pub ollama_base_url: String,
    pub api_endpoint: String,
    pub api_model: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub timeout_secs: u64,
    pub wechat_hud: bool,
    pub disable_wechat: bool,
    pub register_peers: bool,
    #[serde(default)]
    pub prompts: PromptOverrides,
}

#[derive(Default, Deserialize)]
pub struct ConfigUpdate {
    pub mode: Option<BackendMode>,
    #[serde(default)]
    pub capture_mode: Option<CaptureMode>,
    #[serde(default)]
    pub rime_fuzzy: Option<RimeFuzzyUpdate>,
    pub translate: Option<TranslateUpdate>,
    pub local_model: Option<String>,
    pub ollama_base_url: Option<String>,
    pub api_endpoint: Option<String>,
    pub api_model: Option<String>,
    pub api_key: Option<String>,
    pub clear_api_key: Option<bool>,
    pub timeout_secs: Option<u64>,
    pub wechat_hud: Option<bool>,
    pub disable_wechat: Option<bool>,
    pub register_peers: Option<bool>,
    pub prompts: Option<PromptOverrides>,
}

impl GuiConfig {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let content = match fs::read(data_dir.join("config.json")) {
            Ok(content) => Zeroizing::new(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("read GUI configuration"),
        };
        // A JSON parsing error may quote a malformed value that contains the credential.
        let config: Self = serde_json::from_slice(&content)
            .map_err(|_| anyhow!("invalid GUI configuration JSON"))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        self.validate()?;
        let content = Zeroizing::new(serde_json::to_vec_pretty(self)?);
        atomic_write(&data_dir.join("config.json"), &content, true)
            .context("save GUI configuration")
    }

    pub fn updated(&self, update: ConfigUpdate) -> Result<Self> {
        fn update_prompt(current: &mut Option<String>, update: Option<String>) {
            if let Some(text) = update {
                let text = text.trim();
                *current = (!text.is_empty()).then(|| text.to_owned());
            }
        }

        let mut prompts = self.prompts.clone();
        if let Some(update) = update.prompts {
            update_prompt(&mut prompts.daily, update.daily);
            update_prompt(&mut prompts.weekly, update.weekly);
            update_prompt(&mut prompts.handoff, update.handoff);
        }
        let config = Self {
            mode: update.mode.unwrap_or(self.mode),
            capture_mode: update.capture_mode.unwrap_or(self.capture_mode),
            rime_fuzzy: self
                .rime_fuzzy
                .updated(update.rime_fuzzy.unwrap_or_default()),
            translate: self.translate.updated(update.translate.unwrap_or_default()),
            local_model: update
                .local_model
                .unwrap_or_else(|| self.local_model.clone()),
            ollama_base_url: update
                .ollama_base_url
                .unwrap_or_else(|| self.ollama_base_url.clone()),
            api_endpoint: update
                .api_endpoint
                .unwrap_or_else(|| self.api_endpoint.clone()),
            api_model: update.api_model.unwrap_or_else(|| self.api_model.clone()),
            api_key: updated_key(&self.api_key, update.api_key, update.clear_api_key),
            timeout_secs: update.timeout_secs.unwrap_or(self.timeout_secs),
            wechat_hud: update.wechat_hud.unwrap_or(self.wechat_hud),
            disable_wechat: update.disable_wechat.unwrap_or(self.disable_wechat),
            register_peers: update.register_peers.unwrap_or(self.register_peers),
            prompts,
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.timeout_secs > 0
                && Instant::now()
                    .checked_add(Duration::from_secs(self.timeout_secs))
                    .is_some(),
            "timeout_secs must be a positive, representable duration"
        );
        ensure!(
            !self.local_model.trim().is_empty(),
            "local model is required"
        );
        ensure!(valid_api_key(self.api_key.as_deref()), "invalid API key");
        ensure!(
            valid_api_key(self.translate.api_key.as_deref()),
            "invalid translation API key"
        );
        ensure!(
            (100..=3000).contains(&self.translate.debounce_ms),
            "translation debounce_ms must be between 100 and 3000"
        );
        Ok(())
    }

    pub fn public(&self) -> PublicConfig {
        PublicConfig {
            mode: self.mode,
            capture_mode: self.capture_mode,
            rime_fuzzy: self.rime_fuzzy,
            translate: self.translate.public(),
            local_model: self.local_model.clone(),
            ollama_base_url: self.ollama_base_url.clone(),
            api_endpoint: self.api_endpoint.clone(),
            api_model: self.api_model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            timeout_secs: self.timeout_secs,
            wechat_hud: self.wechat_hud,
            disable_wechat: self.disable_wechat,
            register_peers: self.register_peers,
            prompts: self.prompts.clone(),
        }
    }
}

pub fn load_or_create_vault_key(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    match env::var("TYPERIARY_VAULT_KEY") {
        Ok(encoded) => decode_key(Zeroizing::new(encoded).as_bytes(), "TYPERIARY_VAULT_KEY"),
        Err(env::VarError::NotPresent) => load_or_create_key_file(data_dir),
        Err(env::VarError::NotUnicode(_)) => {
            Err(anyhow!("TYPERIARY_VAULT_KEY must contain 64 hex digits"))
        }
    }
}

fn decode_key(encoded: &[u8], source: &str) -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0; 32]);
    hex::decode_to_slice(encoded, key.as_mut())
        .map_err(|_| anyhow!("{source} must contain 64 hex digits"))?;
    Ok(key)
}

fn load_or_create_key_file(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let path = data_dir.join("vault.key");
    match fs::read(&path) {
        Ok(encoded) => return decode_key(&Zeroizing::new(encoded), "vault.key"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read vault.key"),
    }
    let key = Vault::generate_key();
    let encoded = Zeroizing::new(hex::encode(key.as_ref()));
    match atomic_write(&path, encoded.as_bytes(), false) {
        Ok(()) => Ok(key),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let encoded =
                Zeroizing::new(fs::read(&path).context("read concurrently created vault.key")?);
            decode_key(&encoded, "vault.key")
        }
        Err(error) => Err(error).context("save vault.key"),
    }
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .expect("config and vault key always have a parent");
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp",
        hex::encode(Vault::generate_key().as_ref())
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| {
        if replace {
            fs::rename(&temp, path)
        } else {
            // Publish the complete key without replacing a key another process already chose.
            publish_new_file(&temp, path)
        }
    });
    if !replace || result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(not(windows))]
fn publish_new_file(temp: &Path, path: &Path) -> io::Result<()> {
    fs::hard_link(temp, path)
}

#[cfg(windows)]
fn publish_new_file(temp: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW},
        core::PCWSTR,
    };

    let from: Vec<_> = temp.as_os_str().encode_wide().chain([0]).collect();
    let to: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // With no replace flag, an existing destination wins even across processes.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|error| io::Error::from_raw_os_error(i32::from(error.code().0 as u16)))
}

#[cfg(windows)]
mod protected_api_key {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
            },
        },
        core::PCWSTR,
    };
    use zeroize::Zeroize;

    const PREFIX: &str = "dpapi:";

    pub fn serialize<S: Serializer>(
        key: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let Some(key) = key else {
            return serializer.serialize_none();
        };
        let protected = transform(key.as_bytes(), true)
            .map_err(|_| serde::ser::Error::custom("Windows could not protect the API key"))?;
        Some(format!("{PREFIX}{}", hex::encode(protected))).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        let key = Option::<String>::deserialize(deserializer)?;
        let Some(encoded) = key.as_deref().and_then(|key| key.strip_prefix(PREFIX)) else {
            return Ok(key);
        };
        let encrypted = hex::decode(encoded).map_err(serde::de::Error::custom)?;
        let plain = transform(&encrypted, false)
            .map_err(|_| serde::de::Error::custom("Windows could not unlock the API key"))?;
        String::from_utf8(plain)
            .map(Some)
            .map_err(serde::de::Error::custom)
    }

    fn transform(bytes: &[u8], encrypt: bool) -> anyhow::Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: bytes.len().try_into()?,
            pbData: bytes.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        // DPAPI reads the input and allocates the output, which is freed with LocalFree.
        unsafe {
            if encrypt {
                CryptProtectData(
                    &input,
                    PCWSTR::null(),
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )?;
            } else {
                CryptUnprotectData(
                    &input,
                    None,
                    None,
                    None,
                    None,
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )?;
            }
            let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let result = buffer.to_vec();
            buffer.zeroize();
            let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ScratchDir;

    #[test]
    fn legacy_config_defaults_translate_and_dedicated_key_round_trips() -> Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"local_model":"old-model"}"#)?;
        let initial = GuiConfig::load(dir.path())?;
        assert_eq!(
            serde_json::to_value(initial.public().translate)?,
            serde_json::json!({
                "enabled": false, "enter_mode": "original", "target": "auto_zh_en",
                "provider_mode": "follow_main", "local_model": "", "api_endpoint": "",
                "api_model": "", "has_api_key": false, "api_key_hint": null, "debounce_ms": 200,
                "pinned_position": null
            })
        );
        let key = "sk-translate-fixture-4567";
        let config = initial.updated(ConfigUpdate {
            api_key: Some("main-fixture".into()),
            translate: Some(TranslateUpdate {
                enabled: Some(true),
                api_key: Some(key.into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        config.save(dir.path())?;
        #[cfg(windows)]
        {
            let disk = fs::read_to_string(&path)?;
            assert!(!disk.contains(key));
            assert!(
                serde_json::from_str::<serde_json::Value>(&disk)?["translate"]["api_key"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("dpapi:"))
            );
        }
        let loaded = GuiConfig::load(dir.path())?;
        assert_eq!(loaded.translate.api_key.as_deref(), Some(key));
        let public = serde_json::to_value(loaded.public())?;
        assert!(public["translate"].get("api_key").is_none());
        assert_eq!(public["translate"]["api_key_hint"], "sk-...4567");
        let cleared = loaded.updated(ConfigUpdate {
            translate: Some(TranslateUpdate {
                clear_api_key: Some(true),
                enter_mode: Some(TranslateEnterMode::Translation),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        cleared.save(dir.path())?;
        let cleared = GuiConfig::load(dir.path())?;
        assert_eq!(cleared.api_key.as_deref(), Some("main-fixture"));
        assert!(cleared.translate.enabled);
        assert_eq!(
            cleared.translate.enter_mode,
            TranslateEnterMode::Translation
        );
        assert!(!cleared.public().translate.has_api_key);
        assert_eq!(cleared.public().translate.api_key_hint, None);
        Ok(())
    }

    #[test]
    fn pinned_position_round_trips_and_explicit_clear_wins() -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("config.json"),
            r#"{"translate":{"enabled":true}}"#,
        )?;
        let legacy = GuiConfig::load(dir.path())?;
        assert_eq!(legacy.translate.pinned_position, None);
        let pinned = legacy.updated(serde_json::from_str(
            r#"{"translate":{"pinned_position":[-640,80]}}"#,
        )?)?;
        pinned.save(dir.path())?;
        let loaded = GuiConfig::load(dir.path())?;
        assert_eq!(loaded.public().translate.pinned_position, Some((-640, 80)));
        let updated = loaded.updated(serde_json::from_str(
            r#"{"translate":{"debounce_ms":300,"clear_pinned_position":false}}"#,
        )?)?;
        assert_eq!(updated.translate.pinned_position, Some((-640, 80)));
        updated
            .updated(serde_json::from_str(
                r#"{"translate":{"pinned_position":[0,0],"clear_pinned_position":true}}"#,
            )?)?
            .save(dir.path())?;
        assert_eq!(GuiConfig::load(dir.path())?.translate.pinned_position, None);
        Ok(())
    }

    #[test]
    fn translation_rejects_invalid_debounce_and_key() {
        let config = GuiConfig::default();
        for (ms, valid) in [(99, false), (100, true), (3000, true), (3001, false)] {
            assert_eq!(
                config
                    .updated(ConfigUpdate {
                        translate: Some(TranslateUpdate {
                            debounce_ms: Some(ms),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .is_ok(),
                valid
            );
        }
        assert!(
            config
                .updated(ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        api_key: Some("Bearer invalid key".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn legacy_configuration_gets_conservative_rime_defaults() -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("config.json"),
            r#"{"local_model":"old-model"}"#,
        )?;
        let config = GuiConfig::load(dir.path())?;
        assert_eq!(
            serde_json::to_value(config.rime_fuzzy)?,
            serde_json::json!({
                "enabled": false, "zh_ch_sh": true, "n_l": false, "r_l": false,
                "f_h": false, "an_ang": true, "en_eng": true, "in_ing": true,
                "typo_correction": false, "smart_corrector": true, "direct_punct": true
            })
        );
        let saved: RimeFuzzyConfig = serde_json::from_str(r#"{"enabled":true,"n_l":true}"#)?;
        assert_eq!(
            saved,
            RimeFuzzyConfig {
                enabled: true,
                n_l: true,
                ..config.rime_fuzzy
            }
        );
        Ok(())
    }

    #[test]
    fn partial_rime_fuzzy_updates_retain_existing_options() -> Result<()> {
        let config = GuiConfig {
            rime_fuzzy: RimeFuzzyConfig {
                enabled: false,
                f_h: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let updated = config.updated(serde_json::from_str(
            r#"{"rime_fuzzy":{"enabled":true,"smart_corrector":false}}"#,
        )?)?;
        assert_eq!(
            updated.public().rime_fuzzy,
            RimeFuzzyConfig {
                enabled: true,
                smart_corrector: false,
                ..config.rime_fuzzy
            }
        );
        let punct = updated.updated(serde_json::from_str(
            r#"{"rime_fuzzy":{"direct_punct":false}}"#,
        )?)?;
        assert_eq!(
            punct.rime_fuzzy,
            RimeFuzzyConfig {
                direct_punct: false,
                ..updated.rime_fuzzy
            }
        );
        Ok(())
    }

    #[test]
    fn prompt_overrides_round_trip_and_can_be_updated_individually() -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("config.json"),
            r#"{"local_model":"old-model"}"#,
        )?;
        let legacy = GuiConfig::load(dir.path())?;
        assert_eq!(legacy.prompts, PromptOverrides::default());

        let initial = legacy.updated(serde_json::from_value(serde_json::json!({
            "prompts": {"daily": "  Highlight decisions.\n", "weekly": "Summarize progress.",
                        "handoff": "List open questions."}
        }))?)?;
        initial.save(dir.path())?;
        let loaded = GuiConfig::load(dir.path())?;
        assert_eq!(loaded.prompts, initial.prompts);
        assert_eq!(
            loaded.prompts.daily.as_deref(),
            Some("Highlight decisions.")
        );

        let updated = loaded.updated(serde_json::from_value(serde_json::json!({
            "prompts": {"daily": null, "weekly": "  List blockers.  "}
        }))?)?;
        assert_eq!(updated.prompts.daily, loaded.prompts.daily);
        assert_eq!(updated.prompts.weekly.as_deref(), Some("List blockers."));
        assert_eq!(updated.prompts.handoff, loaded.prompts.handoff);

        let reset = updated.updated(serde_json::from_value(serde_json::json!({
            "prompts": {"weekly": " \n "}
        }))?)?;
        reset.save(dir.path())?;
        let reset = GuiConfig::load(dir.path())?;
        assert_eq!(reset.prompts.daily, updated.prompts.daily);
        assert_eq!(reset.prompts.weekly, None);
        assert_eq!(reset.prompts.handoff, updated.prompts.handoff);
        assert_eq!(
            serde_json::to_value(reset.public())?["prompts"]["weekly"],
            serde_json::Value::Null
        );
        Ok(())
    }

    #[test]
    fn configuration_round_trips_and_updates_the_key_privately() -> Result<()> {
        let dir = ScratchDir::new()?;
        let key = "sk-fixture-1234";
        let config = GuiConfig::load(dir.path())?.updated(ConfigUpdate {
            api_key: Some(key.into()),
            mode: Some(BackendMode::CustomApi),
            ..Default::default()
        })?;
        config.save(dir.path())?;
        #[cfg(windows)]
        assert!(!fs::read_to_string(dir.path().join("config.json"))?.contains(key));
        let config = GuiConfig::load(dir.path())?.updated(ConfigUpdate {
            timeout_secs: Some(10),
            ..Default::default()
        })?;
        assert!(config.mode == BackendMode::CustomApi);
        assert_eq!(config.timeout_secs, 10);
        assert_eq!(config.api_key.as_deref(), Some(key));
        let public = serde_json::to_value(config.public())?;
        assert_eq!(public["api_key_hint"], "sk-...1234");
        assert!(public.get("api_key").is_none());
        assert!(!public.to_string().contains(key));
        let cleared = config.updated(ConfigUpdate {
            clear_api_key: Some(true),
            ..Default::default()
        })?;
        cleared.save(dir.path())?;
        assert!(!GuiConfig::load(dir.path())?.public().has_api_key);
        assert!(
            cleared
                .updated(ConfigUpdate {
                    timeout_secs: Some(0),
                    ..Default::default()
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn concurrent_vault_key_creation_reuses_one_key() -> Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path();
        let (key, other) = std::thread::scope(|scope| {
            let other = scope.spawn(|| load_or_create_key_file(path));
            (load_or_create_key_file(path), other.join().unwrap())
        });
        let key = key?;
        assert_eq!(*key, *other?);
        assert_eq!(*key, *load_or_create_key_file(path)?);
        assert_eq!(fs::read(path.join("vault.key"))?.len(), 64);
        Ok(())
    }
}
