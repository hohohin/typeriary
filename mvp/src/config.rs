use std::{
    env, fs,
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{
    gateway::{InferenceBackend, OllamaBackend, PromptOverrides},
    password::{DEFAULT_PBKDF2_ITERATIONS, hash_password, verify_password},
    vault::Vault,
};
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
pub enum RimeThemeMode {
    Default,
    #[default]
    FireflyInline,
    FireflyStacked,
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
    pub horizontal_candidates: bool,
    pub theme_mode: RimeThemeMode,
    pub grammar_model: bool,
    pub cantonese_mix: bool,
    pub context_rerank: bool,
    pub ascii_commit_code: bool,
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
            horizontal_candidates: true,
            theme_mode: RimeThemeMode::default(),
            grammar_model: true,
            cantonese_mix: true,
            context_rerank: true,
            ascii_commit_code: true,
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
    pub horizontal_candidates: Option<bool>,
    pub theme_mode: Option<RimeThemeMode>,
    pub grammar_model: Option<bool>,
    pub cantonese_mix: Option<bool>,
    pub context_rerank: Option<bool>,
    pub ascii_commit_code: Option<bool>,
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
            horizontal_candidates: update
                .horizontal_candidates
                .unwrap_or(self.horizontal_candidates),
            theme_mode: update.theme_mode.unwrap_or(self.theme_mode),
            grammar_model: update.grammar_model.unwrap_or(self.grammar_model),
            cantonese_mix: update.cantonese_mix.unwrap_or(self.cantonese_mix),
            context_rerank: update.context_rerank.unwrap_or(self.context_rerank),
            ascii_commit_code: update.ascii_commit_code.unwrap_or(self.ascii_commit_code),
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
    #[serde(default)]
    pub think: bool,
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
    #[serde(default = "default_think_delay_ms")]
    pub think_delay_ms: u64,
    #[serde(default)]
    pub pinned_position: Option<(i32, i32)>,
}

fn default_think_delay_ms() -> u64 {
    600
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            think: false,
            enter_mode: TranslateEnterMode::Original,
            target: TranslateTarget::AutoZhEn,
            provider_mode: TranslateProviderMode::FollowMain,
            local_model: String::new(),
            api_endpoint: String::new(),
            api_model: String::new(),
            api_key: None,
            debounce_ms: 200,
            think_delay_ms: default_think_delay_ms(),
            pinned_position: None,
        }
    }
}

#[derive(Serialize)]
pub struct PublicTranslateConfig {
    #[serde(default)]
    pub think: bool,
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
    pub think_delay_ms: u64,
    #[serde(default)]
    pub pinned_position: Option<(i32, i32)>,
}

#[derive(Default, Deserialize)]
pub struct TranslateUpdate {
    #[serde(default)]
    pub think: Option<bool>,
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
    pub think_delay_ms: Option<u64>,
    pub pinned_position: Option<(i32, i32)>,
    pub clear_pinned_position: Option<bool>,
}

impl TranslateConfig {
    fn updated(&self, update: TranslateUpdate) -> Self {
        Self {
            enabled: update.enabled.unwrap_or(self.enabled),
            think: update.think.unwrap_or(self.think),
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
            think_delay_ms: update.think_delay_ms.unwrap_or(self.think_delay_ms),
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
            think: self.think,
            enter_mode: self.enter_mode,
            target: self.target,
            provider_mode: self.provider_mode,
            local_model: self.local_model.clone(),
            api_endpoint: self.api_endpoint.clone(),
            api_model: self.api_model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            debounce_ms: self.debounce_ms,
            think_delay_ms: self.think_delay_ms,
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

fn default_pbkdf2_iterations() -> u32 {
    DEFAULT_PBKDF2_ITERATIONS
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct PrivacyLockConfig {
    pub enabled: bool,
    pub salt_hex: Option<String>,
    pub hash_hex: Option<String>,
    #[serde(default = "default_pbkdf2_iterations")]
    pub iterations: u32,
}

impl PrivacyLockConfig {
    pub fn enable(password: &str) -> Result<Self> {
        ensure!(
            (4..=128).contains(&password.chars().count())
                && password.chars().any(|c| !c.is_control()),
            "密码须为 4 至 128 个字符，且至少包含一个非控制字符"
        );
        let (salt, hash) = hash_password(password, DEFAULT_PBKDF2_ITERATIONS)?;
        Ok(Self {
            enabled: true,
            salt_hex: Some(salt),
            hash_hex: Some(hash),
            iterations: DEFAULT_PBKDF2_ITERATIONS,
        })
    }

    pub fn verify(&self, password: &str) -> bool {
        self.enabled
            && self
                .salt_hex
                .as_ref()
                .zip(self.hash_hex.as_ref())
                .is_some_and(|(salt, hash)| verify_password(password, salt, hash, self.iterations))
    }

    pub fn disabled() -> Self {
        Self {
            iterations: DEFAULT_PBKDF2_ITERATIONS,
            ..Self::default()
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct GuiConfig {
    #[serde(default)]
    pub privacy_lock: PrivacyLockConfig,
    #[serde(default)]
    pub analysis_think: bool,
    #[serde(default)]
    pub blocked_processes: Vec<String>,
    #[serde(default)]
    pub retention_days: Option<u32>,
    #[serde(default)]
    pub adapters_path: Option<String>,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default = "enabled_by_default")]
    pub minimize_to_tray: bool,
    #[serde(default = "enabled_by_default")]
    pub recall_hud_enabled: bool,
    #[serde(default = "default_recall_hotkey")]
    pub recall_hud_hotkey: String,
    #[serde(default = "default_ui_theme")]
    pub ui_theme: String,
    #[serde(default)]
    pub ui_color_mode: crate::theme::UiColorMode,
    pub mode: BackendMode,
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
    pub disable_wechat: bool,
    pub register_peers: bool,
    #[serde(default)]
    pub prompts: PromptOverrides,
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            privacy_lock: PrivacyLockConfig::disabled(),
            analysis_think: false,
            blocked_processes: Vec::new(),
            retention_days: None,
            adapters_path: None,
            autostart: false,
            minimize_to_tray: true,
            recall_hud_enabled: true,
            recall_hud_hotkey: default_recall_hotkey(),
            ui_theme: default_ui_theme(),
            ui_color_mode: crate::theme::UiColorMode::default(),
            mode: BackendMode::LocalOllama,
            rime_fuzzy: RimeFuzzyConfig::default(),
            translate: TranslateConfig::default(),
            local_model: "qwen3.5:9b".into(),
            ollama_base_url: "http://127.0.0.1:11434".into(),
            api_endpoint: String::new(),
            api_model: String::new(),
            api_key: None,
            timeout_secs: 180,
            disable_wechat: false,
            register_peers: true,
            prompts: PromptOverrides::default(),
        }
    }
}

#[derive(Serialize)]
pub struct PublicConfig {
    pub privacy_lock_enabled: bool,
    #[serde(default)]
    pub analysis_think: bool,
    #[serde(default)]
    pub blocked_processes: Vec<String>,
    #[serde(default)]
    pub retention_days: Option<u32>,
    #[serde(default)]
    pub adapters_path: Option<String>,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default = "enabled_by_default")]
    pub minimize_to_tray: bool,
    #[serde(default = "enabled_by_default")]
    pub recall_hud_enabled: bool,
    #[serde(default = "default_recall_hotkey")]
    pub recall_hud_hotkey: String,
    pub ui_theme: String,
    pub ui_color_mode: crate::theme::UiColorMode,
    pub mode: BackendMode,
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
    pub disable_wechat: bool,
    pub register_peers: bool,
    #[serde(default)]
    pub prompts: PromptOverrides,
}

#[derive(Default, Deserialize)]
pub struct ConfigUpdate {
    #[serde(default)]
    pub analysis_think: Option<bool>,
    #[serde(default)]
    pub blocked_processes: Option<Vec<String>>,
    #[serde(default)]
    pub retention_days: Option<u32>,
    #[serde(default)]
    pub adapters_path: Option<String>,
    #[serde(default)]
    pub autostart: Option<bool>,
    #[serde(default)]
    pub minimize_to_tray: Option<bool>,
    #[serde(default)]
    pub recall_hud_enabled: Option<bool>,
    #[serde(default)]
    pub recall_hud_hotkey: Option<String>,
    #[serde(default)]
    pub ui_theme: Option<String>,
    #[serde(default)]
    pub ui_color_mode: Option<crate::theme::UiColorMode>,
    #[serde(default)]
    pub clear_retention_days: Option<bool>,
    #[serde(default)]
    pub clear_adapters_path: Option<bool>,
    pub mode: Option<BackendMode>,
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
    pub disable_wechat: Option<bool>,
    pub register_peers: Option<bool>,
    pub prompts: Option<PromptOverrides>,
}

fn enabled_by_default() -> bool {
    true
}
fn default_recall_hotkey() -> String {
    "Alt+Shift+Space".into()
}
fn default_ui_theme() -> String {
    crate::theme::DEFAULT_UI_THEME.into()
}

impl GuiConfig {
    pub fn analysis_backend(&self) -> Result<Box<dyn InferenceBackend>> {
        match self.mode {
            BackendMode::LocalOllama => {
                crate::ollama::parse_base_url(&self.ollama_base_url)
                    .map_err(|_| anyhow!("invalid Ollama base URL"))?;
                Ok(Box::new(
                    OllamaBackend::new(
                        &self.ollama_base_url,
                        &self.local_model,
                        Duration::from_secs(self.timeout_secs),
                    )?
                    .with_think(self.analysis_think)
                    .with_prompts(self.prompts.clone()),
                ))
            }
            BackendMode::CustomApi => crate::compile::custom_api_backend(self),
        }
    }

    pub fn load(data_dir: &Path) -> Result<Self> {
        let content = match fs::read(data_dir.join("config.json")) {
            Ok(content) => Zeroizing::new(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("read GUI configuration"),
        };
        // A JSON parsing error may quote a malformed value that contains the credential.
        let mut config: Self = serde_json::from_slice(&content)
            .map_err(|_| anyhow!("invalid GUI configuration JSON"))?;
        if config.ui_theme.trim().is_empty() {
            config.ui_theme = default_ui_theme();
        }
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
            privacy_lock: self.privacy_lock.clone(),
            analysis_think: update.analysis_think.unwrap_or(self.analysis_think),
            blocked_processes: update.blocked_processes.map_or_else(
                || self.blocked_processes.clone(),
                |names| {
                    names
                        .iter()
                        .map(|name| name.trim())
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                        .collect()
                },
            ),
            retention_days: if update.clear_retention_days == Some(true) {
                None
            } else {
                update.retention_days.or(self.retention_days)
            },
            adapters_path: if update.clear_adapters_path == Some(true) {
                None
            } else if let Some(path) = update.adapters_path {
                let path = path.trim();
                (!path.is_empty()).then(|| path.to_owned())
            } else {
                self.adapters_path.clone()
            },
            autostart: update.autostart.unwrap_or(self.autostart),
            minimize_to_tray: update.minimize_to_tray.unwrap_or(self.minimize_to_tray),
            recall_hud_enabled: update.recall_hud_enabled.unwrap_or(self.recall_hud_enabled),
            recall_hud_hotkey: update
                .recall_hud_hotkey
                .unwrap_or_else(|| self.recall_hud_hotkey.clone()),
            ui_theme: update
                .ui_theme
                .map(|theme| theme.trim().to_owned())
                .unwrap_or_else(|| self.ui_theme.clone()),
            ui_color_mode: update.ui_color_mode.unwrap_or(self.ui_color_mode),
            mode: update.mode.unwrap_or(self.mode),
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
            disable_wechat: update.disable_wechat.unwrap_or(self.disable_wechat),
            register_peers: update.register_peers.unwrap_or(self.register_peers),
            prompts,
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let lock = &self.privacy_lock;
        if lock.enabled {
            ensure!(
                lock.iterations >= 10_000
                    && lock
                        .salt_hex
                        .as_ref()
                        .and_then(|s| hex::decode(s).ok())
                        .is_some_and(|s| (16..=64).contains(&s.len()))
                    && lock
                        .hash_hex
                        .as_ref()
                        .and_then(|h| hex::decode(h).ok())
                        .is_some_and(|h| h.len() == 32),
                "invalid memory privacy lock configuration"
            );
        }
        ensure!(
            self.retention_days
                .is_none_or(|days| (1..=3650).contains(&days)),
            "retention_days must be between 1 and 3650"
        );
        validate_recall_hud_hotkey(&self.recall_hud_hotkey)?;
        ensure!(
            crate::theme::is_valid_theme_id(&self.ui_theme),
            "invalid ui_theme identifier"
        );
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
        ensure!(
            !self.ollama_base_url.trim().is_empty(),
            "ollama_base_url must be nonempty"
        );
        validate_http_url(&self.ollama_base_url, "ollama_base_url")?;
        if !self.api_endpoint.trim().is_empty() {
            validate_http_url(&self.api_endpoint, "api_endpoint")?;
        }
        if !self.translate.api_endpoint.trim().is_empty() {
            validate_http_url(&self.translate.api_endpoint, "translate.api_endpoint")?;
        }
        ensure!(valid_api_key(self.api_key.as_deref()), "invalid API key");
        ensure!(
            valid_api_key(self.translate.api_key.as_deref()),
            "invalid translation API key"
        );
        ensure!(
            (100..=3000).contains(&self.translate.debounce_ms),
            "translation debounce_ms must be between 100 and 3000"
        );
        ensure!(
            (200..=5000).contains(&self.translate.think_delay_ms),
            "translation think_delay_ms must be between 200 and 5000"
        );
        Ok(())
    }

    pub fn public(&self) -> PublicConfig {
        PublicConfig {
            privacy_lock_enabled: self.privacy_lock.enabled,
            analysis_think: self.analysis_think,
            blocked_processes: self.blocked_processes.clone(),
            retention_days: self.retention_days,
            adapters_path: self.adapters_path.clone(),
            autostart: self.autostart,
            minimize_to_tray: self.minimize_to_tray,
            recall_hud_enabled: self.recall_hud_enabled,
            recall_hud_hotkey: self.recall_hud_hotkey.clone(),
            ui_theme: self.ui_theme.clone(),
            ui_color_mode: self.ui_color_mode,
            mode: self.mode,
            rime_fuzzy: self.rime_fuzzy,
            translate: self.translate.public(),
            local_model: self.local_model.clone(),
            ollama_base_url: self.ollama_base_url.clone(),
            api_endpoint: self.api_endpoint.clone(),
            api_model: self.api_model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            timeout_secs: self.timeout_secs,
            disable_wechat: self.disable_wechat,
            register_peers: self.register_peers,
            prompts: self.prompts.clone(),
        }
    }
}

fn validate_http_url(value: &str, label: &str) -> Result<()> {
    let uri: ureq::http::Uri = value
        .parse()
        .map_err(|_| anyhow!("{label} must be a valid HTTP(S) URL"))?;
    ensure!(
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            && uri.host().is_some_and(|host| !host.is_empty())
            && uri.query().is_none()
            && !value.contains('#'),
        "{label} must be an HTTP(S) URL without credentials, a query or a fragment"
    );
    Ok(())
}

fn validate_recall_hud_hotkey(chord: &str) -> Result<()> {
    ensure!(
        !chord.trim().is_empty(),
        "recall_hud_hotkey must be nonempty"
    );
    let mut modifiers = 0u8;
    let mut has_key = false;
    for part in chord.split('+').map(|part| part.trim().to_ascii_uppercase()) {
        let modifier = match part.as_str() {
            "ALT" => 1,
            "CTRL" | "CONTROL" => 2,
            "SHIFT" => 4,
            "WIN" => 8,
            _ => {
                let valid_key = match part.as_bytes() {
                    [ch] if ch.is_ascii_alphanumeric() => true,
                    b"SPACE" => true,
                    [b'F', rest @ ..] if !rest.is_empty() => part[1..]
                        .parse::<u32>()
                        .is_ok_and(|number| (1..=24).contains(&number)),
                    _ => false,
                };
                ensure!(
                    !has_key && valid_key,
                    "invalid recall_hud_hotkey: {chord:?}"
                );
                has_key = true;
                continue;
            }
        };
        ensure!(
            modifiers & modifier == 0,
            "duplicate modifier in recall_hud_hotkey: {chord:?}"
        );
        modifiers |= modifier;
    }
    ensure!(
        has_key && modifiers != 0,
        "recall_hud_hotkey requires a modifier and one key"
    );
    Ok(())
}

pub fn load_or_create_vault_key(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    env_vault_key()?.map_or_else(|| load_or_create_key_file(data_dir), Ok)
}

fn env_vault_key() -> Result<Option<Zeroizing<[u8; 32]>>> {
    match env::var("TYPERIARY_VAULT_KEY") {
        Ok(encoded) => {
            decode_key(Zeroizing::new(encoded).as_bytes(), "TYPERIARY_VAULT_KEY").map(Some)
        }
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(anyhow!("TYPERIARY_VAULT_KEY must contain 64 hex digits"))
        }
    }
}

pub(crate) fn existing_vault_key(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    env_vault_key()?.map_or_else(
        || decode_key_file(Zeroizing::new(fs::read(data_dir.join("vault.key"))?)),
        Ok,
    )
}

pub fn vault_key_storage_status(data_dir: &Path) -> &'static str {
    if env::var_os("TYPERIARY_VAULT_KEY").is_some() {
        return "env";
    }
    match fs::read(data_dir.join("vault.key")).map(Zeroizing::new) {
        Ok(bytes) if bytes.trim_ascii_start().starts_with(b"dpapi:") => "dpapi_file",
        Err(error) if error.kind() == io::ErrorKind::NotFound => "missing",
        _ => "plaintext_file",
    }
}

pub fn open_vault(data_dir: &Path) -> Result<Vault> {
    fs::create_dir_all(data_dir)?;
    let key = load_or_create_vault_key(data_dir)?;
    Vault::open(data_dir.join("vault.sqlite3"), &key).context("open local vault")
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
        Ok(encoded) => return decode_key_file(Zeroizing::new(encoded)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read vault.key"),
    }
    let key = Vault::generate_key();
    let encoded = Zeroizing::new(hex::encode(key.as_ref()));
    #[cfg(windows)]
    let encoded = Zeroizing::new(format!(
        "dpapi:{}",
        hex::encode(
            protected_api_key::transform(encoded.as_bytes(), true).context("protect vault.key")?
        )
    ));
    match atomic_write(&path, encoded.as_bytes(), false) {
        Ok(()) => Ok(key),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let encoded =
                Zeroizing::new(fs::read(&path).context("read concurrently created vault.key")?);
            decode_key_file(encoded)
        }
        Err(error) => Err(error).context("save vault.key"),
    }
}

fn decode_key_file(bytes: Zeroizing<Vec<u8>>) -> Result<Zeroizing<[u8; 32]>> {
    let encoded = bytes.trim_ascii();
    #[cfg(windows)]
    if let Some(blob) = encoded.strip_prefix(b"dpapi:") {
        let encrypted = hex::decode(blob).map_err(|_| anyhow!("invalid protected vault.key"))?;
        let plain = Zeroizing::new(
            protected_api_key::transform(&encrypted, false).context("unlock vault.key")?,
        );
        if plain.len() == 32 {
            let mut key = Zeroizing::new([0; 32]);
            key.copy_from_slice(&plain);
            return Ok(key);
        }
        return decode_key(plain.trim_ascii(), "vault.key");
    }
    decode_key(encoded, "vault.key")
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

    pub(super) fn transform(bytes: &[u8], encrypt: bool) -> anyhow::Result<Vec<u8>> {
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
    fn thinking_flags_default_independently_and_survive_partial_updates() -> Result<()> {
        let old: GuiConfig = serde_json::from_str(r#"{"translate":{"enabled":true}}"#)?;
        assert!(!old.analysis_think && !old.translate.think);
        let dir = ScratchDir::new()?;
        let mut config = old;
        for (patch, analysis, translation) in [
            (serde_json::json!({"analysis_think":true}), true, false),
            (serde_json::json!({"translate":{"think":true}}), true, true),
            (
                serde_json::json!({"translate":{"enabled":false}}),
                true,
                true,
            ),
            (serde_json::json!({"analysis_think":false}), false, true),
            (
                serde_json::json!({"translate":{"think":false}}),
                false,
                false,
            ),
        ] {
            config
                .updated(serde_json::from_value(patch)?)?
                .save(dir.path())?;
            config = GuiConfig::load(dir.path())?;
            assert_eq!(
                (config.analysis_think, config.translate.think),
                (analysis, translation)
            );
            let public = config.public();
            assert_eq!(
                (public.analysis_think, public.translate.think),
                (analysis, translation)
            );
        }
        Ok(())
    }

    #[test]
    fn think_delay_defaults_validates_and_survives_partial_updates() -> Result<()> {
        let legacy: GuiConfig = serde_json::from_str(r#"{"translate":{"enabled":true}}"#)?;
        assert_eq!(GuiConfig::default().translate.think_delay_ms, 600);
        assert_eq!(legacy.translate.think_delay_ms, 600);
        let dir = ScratchDir::new()?;
        for ms in [199, 200, 600, 5000, 5001] {
            let patch = serde_json::json!({"translate":{"think_delay_ms":ms}});
            let result = legacy.updated(serde_json::from_value(patch)?);
            if (200..=5000).contains(&ms) {
                let config =
                    result?.updated(serde_json::from_str(r#"{"translate":{"think":true}}"#)?)?;
                config.save(dir.path())?;
                let saved = GuiConfig::load(dir.path())?;
                assert!(saved.translate.enabled && saved.translate.think);
                assert_eq!(saved.public().translate.think_delay_ms, ms);
            } else {
                assert_eq!(
                    result.err().unwrap().to_string(),
                    "translation think_delay_ms must be between 200 and 5000"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_config_defaults_translate_and_dedicated_key_round_trips() -> Result<()> {
        let dir = ScratchDir::new()?;
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"local_model":"old-model"}"#)?;
        let initial = GuiConfig::load(dir.path())?;
        assert_eq!(
            serde_json::to_value(initial.public().translate)?,
            serde_json::json!({
                "enabled": false, "think": false, "enter_mode": "original", "target": "auto_zh_en",
                "provider_mode": "follow_main", "local_model": "", "api_endpoint": "",
                "api_model": "", "has_api_key": false, "api_key_hint": null, "debounce_ms": 200,
                "think_delay_ms": 600, "pinned_position": null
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
            r#"{"local_model":"old-model","rime_fuzzy":{"word_prediction":true}}"#,
        )?;
        let config = GuiConfig::load(dir.path())?;
        assert_eq!(
            serde_json::to_value(config.rime_fuzzy)?,
            serde_json::json!({
                "enabled": false, "zh_ch_sh": true, "n_l": false, "r_l": false,
                "f_h": false, "an_ang": true, "en_eng": true, "in_ing": true,
                "typo_correction": false, "smart_corrector": true, "direct_punct": true,
                "horizontal_candidates": true, "theme_mode": "firefly_inline",
                "grammar_model": true, "cantonese_mix": true, "context_rerank": true,
                "ascii_commit_code": true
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
            r#"{"rime_fuzzy":{"direct_punct":false,"horizontal_candidates":false,"theme_mode":"firefly_stacked","grammar_model":false,"cantonese_mix":false,"context_rerank":false,"ascii_commit_code":false}}"#,
        )?)?;
        assert_eq!(
            punct.rime_fuzzy,
            RimeFuzzyConfig {
                direct_punct: false,
                horizontal_candidates: false,
                theme_mode: RimeThemeMode::FireflyStacked,
                grammar_model: false,
                cantonese_mix: false,
                context_rerank: false,
                ascii_commit_code: false,
                ..updated.rime_fuzzy
            }
        );
        let default_theme = punct.updated(serde_json::from_str(
            r#"{"rime_fuzzy":{"theme_mode":"default"}}"#,
        )?)?;
        assert_eq!(
            default_theme.rime_fuzzy,
            RimeFuzzyConfig {
                theme_mode: RimeThemeMode::Default,
                ..punct.rime_fuzzy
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
        assert!(*key == *other?);
        assert!(*key == *load_or_create_key_file(path)?);
        let file = fs::read(path.join("vault.key"))?;
        #[cfg(windows)]
        assert!(file.starts_with(b"dpapi:"));
        #[cfg(not(windows))]
        assert_eq!(file.len(), 64);
        Ok(())
    }

    #[test]
    fn desktop_defaults_and_exact_config_updates() -> Result<()> {
        let dir = ScratchDir::new()?;
        fs::write(
            dir.path().join("config.json"),
            r#"{"capture_mode":"legacy_uia_ocr","wechat_hud":true}"#,
        )?;
        let config = GuiConfig::load(dir.path())?;
        let public = config.public();
        let public_json = serde_json::to_value(&public)?;
        assert!(public_json.get("capture_mode").is_none());
        assert!(public_json.get("wechat_hud").is_none());
        assert!(
            public.blocked_processes.is_empty()
                && public.adapters_path.is_none()
                && public.retention_days.is_none()
        );
        assert!(!public.autostart && public.minimize_to_tray && public.recall_hud_enabled);
        assert_eq!(public.recall_hud_hotkey, "Alt+Shift+Space");
        assert_eq!(public.ui_theme, crate::theme::DEFAULT_UI_THEME);
        assert_eq!(public.ui_color_mode, crate::theme::UiColorMode::System);
        let updated = config.updated(serde_json::from_value(serde_json::json!({
            "blocked_processes":["  blocked.exe "," "], "adapters_path":"  custom.json  ",
            "retention_days":31, "autostart":true, "minimize_to_tray":false, "recall_hud_enabled":false, "recall_hud_hotkey":"Ctrl+F12"
        }))?)?;
        updated.save(dir.path())?;
        let config = GuiConfig::load(dir.path())?;
        assert_eq!(config.blocked_processes, ["blocked.exe"]);
        assert_eq!(config.adapters_path.as_deref(), Some("custom.json"));
        assert_eq!(config.retention_days, Some(31));
        assert!(config.autostart && !config.minimize_to_tray && !config.recall_hud_enabled);
        assert_eq!(config.recall_hud_hotkey, "Ctrl+F12");
        assert!(
            config
                .updated(serde_json::from_str(r#"{"adapters_path":"  "}"#)?)?
                .adapters_path
                .is_none()
        );
        let cleared = config.updated(serde_json::from_str(r#"{"retention_days":1,"clear_retention_days":true,"adapters_path":"other","clear_adapters_path":true,"blocked_processes":[]}"#)?)?;
        assert!(
            cleared.blocked_processes.is_empty()
                && cleared.adapters_path.is_none()
                && cleared.retention_days.is_none()
        );
        let theme_updated = config.updated(serde_json::from_str(
            r#"{"ui_theme":"firefly_aster","ui_color_mode":"dark"}"#,
        )?)?;
        assert_eq!(theme_updated.ui_theme, "firefly_aster");
        assert_eq!(theme_updated.ui_color_mode, crate::theme::UiColorMode::Dark);
        assert!(
            config
                .updated(ConfigUpdate {
                    ui_theme: Some("../bad".into()),
                    ..Default::default()
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn enabled_privacy_lock_requires_valid_derivation_parameters() -> Result<()> {
        let mut config = GuiConfig::default();
        config.privacy_lock = serde_json::from_value(serde_json::json!({
            "enabled": true, "salt_hex": "01".repeat(16), "hash_hex": "02".repeat(32)
        }))?;
        assert_eq!(config.privacy_lock.iterations, DEFAULT_PBKDF2_ITERATIONS);
        config.validate()?;
        for salt in ["01".repeat(15), "01".repeat(65), "xx".repeat(16)] {
            config.privacy_lock.salt_hex = Some(salt);
            assert!(config.validate().is_err());
        }
        config.privacy_lock.salt_hex = Some("01".repeat(64));
        config.validate()?;
        config.privacy_lock.iterations = 9999;
        assert!(config.validate().is_err());
        config.privacy_lock.iterations = 10000;
        for hash in [None, Some("02".repeat(31)), Some("xx".repeat(32))] {
            config.privacy_lock.hash_hex = hash;
            assert!(config.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn validates_retention_and_hud_hotkey() -> Result<()> {
        for (days, valid) in [(0, false), (1, true), (3650, true), (3651, false)] {
            assert_eq!(
                GuiConfig::default()
                    .updated(ConfigUpdate {
                        retention_days: Some(days),
                        ..Default::default()
                    })
                    .is_ok(),
                valid
            );
        }
        assert!(
            GuiConfig::default()
                .updated(ConfigUpdate {
                    recall_hud_hotkey: Some(" \t ".into()),
                    ..Default::default()
                })
                .is_err()
        );
        for valid in ["Alt+Shift+Space", "Ctrl+F12", "Win+K", "Ctrl+F24", "Control+1"] {
            assert!(
                GuiConfig::default()
                    .updated(ConfigUpdate {
                        recall_hud_hotkey: Some(valid.into()),
                        ..Default::default()
                    })
                    .is_ok(),
                "{valid} should be valid"
            );
        }
        for invalid in ["Space", "Ctrl+Ctrl+A", "Ctrl+Control+A", "Ctrl+", "Ctrl+F25", "Alt+Unknown"] {
            assert!(
                GuiConfig::default()
                    .updated(ConfigUpdate {
                        recall_hud_hotkey: Some(invalid.into()),
                        ..Default::default()
                    })
                    .is_err(),
                "{invalid} should be rejected"
            );
        }
        Ok(())
    }

    #[test]
    fn validates_endpoint_and_ollama_urls() {
        let base = GuiConfig::default();
        for invalid in [
            "",
            "   ",
            "ftp://127.0.0.1:11434",
            "http://user:pass@127.0.0.1:11434",
            "http://127.0.0.1:11434?x=1",
            "http://127.0.0.1:11434#frag",
            "not-a-url",
        ] {
            assert!(
                base.updated(ConfigUpdate {
                    ollama_base_url: Some(invalid.into()),
                    ..Default::default()
                })
                .is_err(),
                "ollama_base_url {invalid:?} should be rejected"
            );
        }
        for invalid in [
            "ftp://api.example.com/v1",
            "https://user:secret@api.example.com/v1",
            "https://api.example.com/v1?q=1",
            "https://api.example.com/v1#frag",
            "not-a-url",
        ] {
            assert!(
                base.updated(ConfigUpdate {
                    api_endpoint: Some(invalid.into()),
                    ..Default::default()
                })
                .is_err(),
                "api_endpoint {invalid:?} should be rejected"
            );
            assert!(
                base.updated(ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        api_endpoint: Some(invalid.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_err(),
                "translate.api_endpoint {invalid:?} should be rejected"
            );
        }
        for valid in ["", "http://127.0.0.1:8080/v1", "https://api.example.com/v1"] {
            assert!(
                base.updated(ConfigUpdate {
                    api_endpoint: Some(valid.into()),
                    translate: Some(TranslateUpdate {
                        api_endpoint: Some(valid.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_ok(),
                "{valid:?} should be valid"
            );
        }
    }

    #[test]
    fn key_file_formats_and_status() -> Result<()> {
        // Exercise process-wide environment precedence without changing the parallel test runner.
        const CHILD: &str = "TYPERIARY_TEST_KEY_STATUS";
        if env::var_os(CHILD).is_none() {
            for with_env in [false, true] {
                let mut cmd = std::process::Command::new(env::current_exe()?);
                cmd.args(["--exact", "config::tests::key_file_formats_and_status"])
                    .env(CHILD, "1")
                    .env_remove("TYPERIARY_VAULT_KEY");
                if with_env {
                    cmd.env("TYPERIARY_VAULT_KEY", "0d".repeat(32));
                }
                ensure!(
                    cmd.output()?.status.success(),
                    "key status subprocess failed"
                );
            }
            return Ok(());
        }
        let dir = ScratchDir::new()?;
        let path = dir.path().join("vault.key");
        if env::var_os("TYPERIARY_VAULT_KEY").is_some() {
            fs::write(&path, "invalid file")?;
            assert_eq!(vault_key_storage_status(dir.path()), "env");
            assert!(*load_or_create_vault_key(dir.path())? == [13; 32]);
            return Ok(());
        }
        assert_eq!(vault_key_storage_status(dir.path()), "missing");
        fs::write(&path, format!(" \n{}\r\n", "0c".repeat(32)))?;
        assert_eq!(vault_key_storage_status(dir.path()), "plaintext_file");
        assert!(*load_or_create_vault_key(dir.path())? == [12; 32]);
        fs::write(&path, "dpapi:bad")?;
        assert_eq!(vault_key_storage_status(dir.path()), "dpapi_file");
        assert!(load_or_create_vault_key(dir.path()).is_err());
        #[cfg(windows)]
        {
            for plain in [vec![8; 32], "08".repeat(32).into_bytes()] {
                fs::write(
                    &path,
                    format!(
                        "dpapi:{}",
                        hex::encode(protected_api_key::transform(&plain, true)?)
                    ),
                )?;
                assert!(*load_or_create_vault_key(dir.path())? == [8; 32]);
            }
        }
        Ok(())
    }
}
