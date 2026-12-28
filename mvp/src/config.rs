use std::{
    collections::BTreeMap,
    fmt, fs, io,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use typeriary_poc_privacy_gateway::{
    gateway::PromptOverrides,
    password::{DEFAULT_PBKDF2_ITERATIONS, hash_password, verify_password},
};
use zeroize::Zeroizing;

#[cfg(windows)]
use crate::keystore::protected_api_key;
pub(crate) use crate::keystore::{atomic_write, existing_vault_key};
pub use crate::keystore::{load_or_create_vault_key, open_vault, vault_key_storage_status};
use crate::net_util::{
    acquire_named_mutex, normalize_origin, parse_base_url, scoped_object_name, signal_named_event,
};

pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const VALID_IDLE_MINUTES: &[u32] = &[5, 10, 30, 60];
pub const DEFAULT_BUILTIN_IDLE_MINUTES: Option<u32> = Some(10);
pub const DEFAULT_BUILTIN_CTX_SIZE: u32 = 32_768;
pub const MIN_BUILTIN_CTX_SIZE: u32 = 2_048;
pub const MAX_BUILTIN_CTX_SIZE: u32 = 262_144;
pub const DEFAULT_DAILY_REVIEW_TIME: &str = "21:00";
pub const CLOUD_TRANSLATE_MIN_IDLE_MS: u64 = 1000;
pub const DEFAULT_CLOUD_TRANSLATE_DEBOUNCE_MS: u64 = 1000;
pub const MAX_CLOUD_TRANSLATE_DEBOUNCE_MS: u64 = 5000;

/// Top-level config fields restricted to the memory/review domain while the privacy lock is active.
pub const LOCKED_MEMORY_CONFIG_DENYLIST: &[&str] = &[
    "prompts",
    "daily_review",
    "analysis_think",
    "register_peers",
    "retention_days",
    "clear_retention_days",
];

/// Deprecated independent translation API fields rejected on update (RFC §2, §9.2 -> HTTP 400).
pub const REMOVED_TRANSLATE_API_FIELDS: &[&str] = &[
    "provider_mode",
    "local_model",
    "api_endpoint",
    "api_model",
    "api_key",
    "clear_api_key",
];

pub fn is_locked_config_key_allowed(key: &str) -> bool {
    !LOCKED_MEMORY_CONFIG_DENYLIST.contains(&key)
}

/// Validates that a JSON config update patch only touches fields permitted under privacy lock.
pub fn check_locked_update_allowed(patch: &Value) -> Result<()> {
    let Some(obj) = patch.as_object() else {
        bail!("configuration update must be a JSON object");
    };
    if let Some(bad) = obj.keys().find(|key| !is_locked_config_key_allowed(key)) {
        bail!("privacy lock active: config field '{bad}' cannot be modified while locked");
    }
    Ok(())
}

/// Rejects removed independent translation API fields without echoing credential values.
pub fn reject_legacy_translate_api_fields(patch: &Value) -> Result<()> {
    if let Some(translate) = patch.get("translate").and_then(Value::as_object) {
        for field in REMOVED_TRANSLATE_API_FIELDS {
            if translate.contains_key(*field) {
                bail!(
                    "translate.{field} has been removed: translation uses only a verified local model"
                );
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    #[default]
    BuiltinLocal,
    ExternalLocal,
    RemoteApi,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum BuiltinPreset {
    #[default]
    #[serde(rename = "qwen3.5-9b")]
    Qwen35_9B,
    #[serde(rename = "qwen3.5-4b")]
    Qwen35_4B,
}

impl BuiltinPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qwen35_9B => "qwen3.5-9b",
            Self::Qwen35_4B => "qwen3.5-4b",
        }
    }

    pub fn from_legacy_tag(tag: &str) -> Option<Self> {
        let normalized = tag.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "qwen3.5:9b" | "qwen3.5-9b" | "qwen3.5:9b-q4_k_m" | "qwen3.5-9b-q4_k_m" => {
                Some(Self::Qwen35_9B)
            }
            "qwen3.5:4b" | "qwen3.5-4b" | "qwen3.5:4b-q4_k_m" | "qwen3.5-4b-q4_k_m" => {
                Some(Self::Qwen35_4B)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct BuiltinLlmConfig {
    pub preset: BuiltinPreset,
    pub llm_root: Option<String>,
    /// `Some(5 | 10 | 30 | 60)` minutes, or `None` for never unload.
    pub idle_minutes: Option<u32>,
    pub ctx_size: u32,
}

impl Default for BuiltinLlmConfig {
    fn default() -> Self {
        Self {
            preset: BuiltinPreset::default(),
            llm_root: None,
            idle_minutes: DEFAULT_BUILTIN_IDLE_MINUTES,
            ctx_size: DEFAULT_BUILTIN_CTX_SIZE,
        }
    }
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct BuiltinLlmUpdate {
    pub preset: Option<BuiltinPreset>,
    pub llm_root: Option<String>,
    pub clear_llm_root: Option<bool>,
    /// Double-option allows distinguishing omitted vs explicit `null` (never unload).
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub idle_minutes: Option<Option<u32>>,
    pub ctx_size: Option<u32>,
}

fn deserialize_double_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

impl BuiltinLlmConfig {
    fn updated(&self, update: BuiltinLlmUpdate) -> Self {
        Self {
            preset: update.preset.unwrap_or(self.preset),
            llm_root: if update.clear_llm_root == Some(true) {
                None
            } else if let Some(root) = update.llm_root {
                let root = root.trim();
                (!root.is_empty()).then(|| root.to_owned())
            } else {
                self.llm_root.clone()
            },
            idle_minutes: update.idle_minutes.unwrap_or(self.idle_minutes),
            ctx_size: update.ctx_size.unwrap_or(self.ctx_size),
        }
    }
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ExternalLocalConfig {
    pub base_url: String,
    pub model: String,
    #[cfg_attr(windows, serde(default, with = "protected_api_key"))]
    pub api_key: Option<String>,
    pub api_key_origin: Option<String>,
    pub local_confirmed_identity: Option<String>,
    pub trusted_unknown_log_policy_identity: Option<String>,
    pub strata_unload_authorized_identity: Option<String>,
}

impl fmt::Debug for ExternalLocalConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalLocalConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .field("api_key_origin", &self.api_key_origin)
            .field("local_confirmed_identity", &self.local_confirmed_identity)
            .field(
                "trusted_unknown_log_policy_identity",
                &self.trusted_unknown_log_policy_identity,
            )
            .field(
                "strata_unload_authorized_identity",
                &self.strata_unload_authorized_identity,
            )
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicExternalLocalConfig {
    pub base_url: String,
    pub model: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub api_key_origin: Option<String>,
    pub local_confirmed_identity: Option<String>,
    pub trusted_unknown_log_policy_identity: Option<String>,
    pub strata_unload_authorized_identity: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct ExternalLocalUpdate {
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub clear_api_key: Option<bool>,
    pub local_confirmed_identity: Option<String>,
    pub clear_local_confirmed_identity: Option<bool>,
    pub trusted_unknown_log_policy_identity: Option<String>,
    pub clear_trusted_unknown_log_policy_identity: Option<bool>,
    pub strata_unload_authorized_identity: Option<String>,
    pub clear_strata_unload_authorized_identity: Option<bool>,
}

impl ExternalLocalConfig {
    fn origin(&self) -> Option<String> {
        let trimmed = self.base_url.trim();
        (!trimmed.is_empty())
            .then(|| normalize_origin(trimmed).ok())
            .flatten()
    }

    /// Clears DPAPI key if `api_key_origin` does not match the current `base_url` origin.
    fn enforce_origin_binding(&mut self) {
        if self.api_key.is_none() {
            self.api_key_origin = None;
            return;
        }
        let current_origin = self.origin();
        match (current_origin.as_deref(), self.api_key_origin.as_deref()) {
            (Some(cur), Some(bound)) if cur == bound => {}
            _ => {
                self.api_key = None;
                self.api_key_origin = None;
            }
        }
    }

    fn updated(&self, update: ExternalLocalUpdate) -> Self {
        let old_origin = self.origin();
        let base_url = update
            .base_url
            .map(|u| u.trim().to_owned())
            .unwrap_or_else(|| self.base_url.clone());
        let new_origin = (!base_url.trim().is_empty())
            .then(|| normalize_origin(base_url.trim()).ok())
            .flatten();
        let origin_changed = new_origin != old_origin;

        let (api_key, api_key_origin) = if let Some(new_key) = update.api_key {
            let trimmed_origin = new_origin.clone();
            (Some(new_key), trimmed_origin)
        } else if update.clear_api_key == Some(true) || origin_changed {
            (None, None)
        } else {
            (self.api_key.clone(), self.api_key_origin.clone())
        };

        let clear_trust = origin_changed;
        let local_confirmed_identity = if update.clear_local_confirmed_identity == Some(true) {
            None
        } else if let Some(id) = update.local_confirmed_identity {
            nonempty_opt(id)
        } else if clear_trust {
            None
        } else {
            self.local_confirmed_identity.clone()
        };
        let trusted_unknown_log_policy_identity =
            if update.clear_trusted_unknown_log_policy_identity == Some(true) {
                None
            } else if let Some(id) = update.trusted_unknown_log_policy_identity {
                nonempty_opt(id)
            } else if clear_trust {
                None
            } else {
                self.trusted_unknown_log_policy_identity.clone()
            };
        let strata_unload_authorized_identity =
            if update.clear_strata_unload_authorized_identity == Some(true) {
                None
            } else if let Some(id) = update.strata_unload_authorized_identity {
                nonempty_opt(id)
            } else if clear_trust {
                None
            } else {
                self.strata_unload_authorized_identity.clone()
            };

        let mut next = Self {
            base_url,
            model: update
                .model
                .map(|m| m.trim().to_owned())
                .unwrap_or_else(|| self.model.clone()),
            api_key,
            api_key_origin,
            local_confirmed_identity,
            trusted_unknown_log_policy_identity,
            strata_unload_authorized_identity,
        };
        next.enforce_origin_binding();
        next
    }

    fn public(&self) -> PublicExternalLocalConfig {
        PublicExternalLocalConfig {
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            api_key_origin: self.api_key_origin.clone(),
            local_confirmed_identity: self.local_confirmed_identity.clone(),
            trusted_unknown_log_policy_identity: self.trusted_unknown_log_policy_identity.clone(),
            strata_unload_authorized_identity: self.strata_unload_authorized_identity.clone(),
        }
    }
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RemoteApiConfig {
    pub endpoint: String,
    pub model: String,
    #[cfg_attr(windows, serde(default, with = "protected_api_key"))]
    pub api_key: Option<String>,
    pub api_key_origin: Option<String>,
}

impl fmt::Debug for RemoteApiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteApiConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .field("api_key_origin", &self.api_key_origin)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicRemoteApiConfig {
    pub endpoint: String,
    pub model: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub api_key_origin: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct RemoteApiUpdate {
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub clear_api_key: Option<bool>,
}

impl RemoteApiConfig {
    fn origin(&self) -> Option<String> {
        let trimmed = self.endpoint.trim();
        (!trimmed.is_empty())
            .then(|| normalize_origin(trimmed).ok())
            .flatten()
    }

    fn enforce_origin_binding(&mut self) {
        if self.api_key.is_none() {
            self.api_key_origin = None;
            return;
        }
        let current_origin = self.origin();
        match (current_origin.as_deref(), self.api_key_origin.as_deref()) {
            (Some(cur), Some(bound)) if cur == bound => {}
            _ => {
                self.api_key = None;
                self.api_key_origin = None;
            }
        }
    }

    fn updated(&self, update: RemoteApiUpdate) -> Self {
        let old_origin = self.origin();
        let endpoint = update
            .endpoint
            .map(|e| e.trim().to_owned())
            .unwrap_or_else(|| self.endpoint.clone());
        let new_origin = (!endpoint.trim().is_empty())
            .then(|| normalize_origin(endpoint.trim()).ok())
            .flatten();
        let origin_changed = new_origin != old_origin;

        let (api_key, api_key_origin) = if let Some(new_key) = update.api_key {
            (Some(new_key), new_origin)
        } else if update.clear_api_key == Some(true) || origin_changed {
            (None, None)
        } else {
            (self.api_key.clone(), self.api_key_origin.clone())
        };

        let mut next = Self {
            endpoint,
            model: update
                .model
                .map(|m| m.trim().to_owned())
                .unwrap_or_else(|| self.model.clone()),
            api_key,
            api_key_origin,
        };
        next.enforce_origin_binding();
        next
    }

    fn public(&self) -> PublicRemoteApiConfig {
        PublicRemoteApiConfig {
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            api_key_origin: self.api_key_origin.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LastLocalTarget {
    Builtin {
        preset: BuiltinPreset,
    },
    External {
        base_url: String,
        model: String,
        service_identity: String,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DailyReviewTarget {
    #[default]
    FollowMain,
    Builtin {
        preset: BuiltinPreset,
    },
    ExternalLocal,
    RemoteApi,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct DailyReviewConfig {
    pub enabled: bool,
    pub local_time: String,
    pub target: DailyReviewTarget,
}

impl Default for DailyReviewConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            local_time: DEFAULT_DAILY_REVIEW_TIME.into(),
            target: DailyReviewTarget::FollowMain,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DailyReviewUpdate {
    pub enabled: Option<bool>,
    pub local_time: Option<String>,
    pub target: Option<DailyReviewTarget>,
}

impl DailyReviewConfig {
    fn updated(&self, update: DailyReviewUpdate) -> Self {
        Self {
            enabled: update.enabled.unwrap_or(self.enabled),
            local_time: update
                .local_time
                .map(|t| t.trim().to_owned())
                .unwrap_or_else(|| self.local_time.clone()),
            target: update.target.unwrap_or(self.target),
        }
    }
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
    pub auto_pair_punct: bool,
    pub lock_half_shape: bool,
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
            auto_pair_punct: true,
            lock_half_shape: true,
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
    pub auto_pair_punct: Option<bool>,
    pub lock_half_shape: Option<bool>,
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
            auto_pair_punct: update.auto_pair_punct.unwrap_or(self.auto_pair_punct),
            lock_half_shape: update.lock_half_shape.unwrap_or(self.lock_half_shape),
        }
    }
}

pub const DEFAULT_VOICE_HOLD_MS: u64 = 350;
pub const MIN_VOICE_HOLD_MS: u64 = 0;
pub const MAX_VOICE_HOLD_MS: u64 = 5000;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct VoiceInputConfig {
    pub enabled: bool,
    pub hold_ms: u64,
}

impl Default for VoiceInputConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hold_ms: DEFAULT_VOICE_HOLD_MS,
        }
    }
}

#[derive(Default, Deserialize)]
pub struct VoiceInputUpdate {
    pub enabled: Option<bool>,
    pub hold_ms: Option<u64>,
}

impl VoiceInputConfig {
    fn updated(self, update: VoiceInputUpdate) -> Self {
        Self {
            enabled: update.enabled.unwrap_or(self.enabled),
            hold_ms: update.hold_ms.unwrap_or(self.hold_ms),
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
pub enum TranslateBackendMode {
    #[default]
    Local,
    Cloud,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslateCloudProvider {
    #[default]
    Doubao,
    Deepseek,
    Glm,
    Custom,
}

impl TranslateCloudProvider {
    pub const BUILTINS: [Self; 3] = [Self::Doubao, Self::Deepseek, Self::Glm];
    pub const ALL: [Self; 4] = [Self::Doubao, Self::Deepseek, Self::Glm, Self::Custom];

    pub fn id(self) -> &'static str {
        match self {
            Self::Doubao => "doubao",
            Self::Deepseek => "deepseek",
            Self::Glm => "glm",
            Self::Custom => "custom",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Doubao => "火山豆包",
            Self::Deepseek => "DeepSeek",
            Self::Glm => "智谱 GLM",
            Self::Custom => "自定义",
        }
    }

    pub fn pill_label(self) -> &'static str {
        match self {
            Self::Custom => "+ 自定义",
            other => other.display_name(),
        }
    }

    pub fn is_custom(self) -> bool {
        matches!(self, Self::Custom)
    }

    pub fn base_url(self) -> &'static str {
        match self {
            Self::Doubao => "https://ark.cn-beijing.volces.com/api/v3",
            Self::Deepseek => "https://api.deepseek.com/v1",
            Self::Glm => "https://open.bigmodel.cn/api/paas/v4",
            Self::Custom => "",
        }
    }

    pub fn official_origin(self) -> Option<&'static str> {
        match self {
            Self::Doubao => Some("https://ark.cn-beijing.volces.com:443"),
            Self::Deepseek => Some("https://api.deepseek.com:443"),
            Self::Glm => Some("https://open.bigmodel.cn:443"),
            Self::Custom => None,
        }
    }

    pub fn fixed_model(self) -> Option<&'static str> {
        match self {
            Self::Doubao => Some("doubao-seed-2-1-lite-260915"),
            Self::Deepseek => Some("deepseek-chat"),
            Self::Glm => Some("glm-4.5-flash"),
            Self::Custom => None,
        }
    }

    pub fn sends_thinking_disabled(self) -> bool {
        matches!(self, Self::Doubao | Self::Glm)
    }

    pub fn matches_origin(self, origin: Option<&str>) -> bool {
        self.official_origin().is_some() && origin == self.official_origin()
    }
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TranslateCloudProviderSlot {
    /// Retained for backward compatibility when reading older config.json files;
    /// built-in providers always use `TranslateCloudProvider::fixed_model()`.
    #[serde(default, skip_serializing)]
    pub model: String,
    #[cfg_attr(windows, serde(default, with = "protected_api_key"))]
    pub api_key: Option<String>,
}

impl fmt::Debug for TranslateCloudProviderSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TranslateCloudProviderSlot")
            .field("has_api_key", &self.api_key.is_some())
            .finish()
    }
}

impl TranslateCloudProviderSlot {
    pub fn effective_model(&self, provider: TranslateCloudProvider) -> &str {
        provider.fixed_model().unwrap_or("")
    }

    fn public(
        &self,
        provider: TranslateCloudProvider,
        remote_api: &RemoteApiConfig,
    ) -> PublicTranslateCloudProviderSlot {
        let fixed = provider.fixed_model().unwrap_or("").to_owned();
        PublicTranslateCloudProviderSlot {
            model: fixed.clone(),
            effective_model: fixed,
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            can_reuse_review_key: remote_api.api_key.is_some()
                && provider.matches_origin(remote_api.api_key_origin.as_deref()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicTranslateCloudProviderSlot {
    pub model: String,
    pub effective_model: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub can_reuse_review_key: bool,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TranslateCloudCustomSlot {
    pub endpoint: String,
    pub model: String,
    #[cfg_attr(windows, serde(default, with = "protected_api_key"))]
    pub api_key: Option<String>,
    pub api_key_origin: Option<String>,
}

impl fmt::Debug for TranslateCloudCustomSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TranslateCloudCustomSlot")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .field("api_key_origin", &self.api_key_origin)
            .finish()
    }
}

impl TranslateCloudCustomSlot {
    pub fn origin(&self) -> Option<String> {
        let trimmed = self.endpoint.trim();
        (!trimmed.is_empty())
            .then(|| normalize_origin(trimmed).ok())
            .flatten()
    }

    /// Clears DPAPI key if `api_key_origin` does not match the current `endpoint` origin.
    pub fn enforce_origin_binding(&mut self) {
        if self.api_key.is_none() {
            self.api_key_origin = None;
            return;
        }
        let current_origin = self.origin();
        match (current_origin.as_deref(), self.api_key_origin.as_deref()) {
            (Some(cur), Some(bound)) if cur == bound => {}
            _ => {
                self.api_key = None;
                self.api_key_origin = None;
            }
        }
    }

    fn public(&self, remote_api: &RemoteApiConfig) -> PublicTranslateCloudCustomSlot {
        let cur_origin = self.origin();
        let can_reuse = remote_api.api_key.is_some()
            && cur_origin.is_some()
            && cur_origin == remote_api.api_key_origin;
        PublicTranslateCloudCustomSlot {
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            has_api_key: self.api_key.is_some(),
            api_key_hint: api_key_hint(self.api_key.as_deref()),
            api_key_origin: self.api_key_origin.clone(),
            can_reuse_review_key: can_reuse,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicTranslateCloudCustomSlot {
    pub endpoint: String,
    pub model: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub api_key_origin: Option<String>,
    pub can_reuse_review_key: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TranslateCloudConfig {
    pub provider: TranslateCloudProvider,
    pub doubao: TranslateCloudProviderSlot,
    pub deepseek: TranslateCloudProviderSlot,
    pub glm: TranslateCloudProviderSlot,
    pub custom: TranslateCloudCustomSlot,
}

impl TranslateCloudConfig {
    pub fn builtin_slot(
        &self,
        provider: TranslateCloudProvider,
    ) -> Option<&TranslateCloudProviderSlot> {
        match provider {
            TranslateCloudProvider::Doubao => Some(&self.doubao),
            TranslateCloudProvider::Deepseek => Some(&self.deepseek),
            TranslateCloudProvider::Glm => Some(&self.glm),
            TranslateCloudProvider::Custom => None,
        }
    }

    pub fn builtin_slot_mut(
        &mut self,
        provider: TranslateCloudProvider,
    ) -> Option<&mut TranslateCloudProviderSlot> {
        match provider {
            TranslateCloudProvider::Doubao => Some(&mut self.doubao),
            TranslateCloudProvider::Deepseek => Some(&mut self.deepseek),
            TranslateCloudProvider::Glm => Some(&mut self.glm),
            TranslateCloudProvider::Custom => None,
        }
    }

    pub fn active_endpoint(&self) -> &str {
        if self.provider.is_custom() {
            self.custom.endpoint.trim()
        } else {
            self.provider.base_url()
        }
    }

    pub fn active_model(&self) -> &str {
        if let Some(fixed) = self.provider.fixed_model() {
            fixed
        } else {
            self.custom.model.trim()
        }
    }

    pub fn all_api_keys(&self) -> impl Iterator<Item = &str> {
        [
            self.doubao.api_key.as_deref(),
            self.deepseek.api_key.as_deref(),
            self.glm.api_key.as_deref(),
            self.custom.api_key.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    fn public(&self, remote_api: &RemoteApiConfig) -> PublicTranslateCloudConfig {
        PublicTranslateCloudConfig {
            provider: self.provider,
            doubao: self
                .doubao
                .public(TranslateCloudProvider::Doubao, remote_api),
            deepseek: self
                .deepseek
                .public(TranslateCloudProvider::Deepseek, remote_api),
            glm: self.glm.public(TranslateCloudProvider::Glm, remote_api),
            custom: self.custom.public(remote_api),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicTranslateCloudConfig {
    pub provider: TranslateCloudProvider,
    pub doubao: PublicTranslateCloudProviderSlot,
    pub deepseek: PublicTranslateCloudProviderSlot,
    pub glm: PublicTranslateCloudProviderSlot,
    pub custom: PublicTranslateCloudCustomSlot,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TranslateCloudUpdate {
    pub provider: Option<TranslateCloudProvider>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub clear_api_key: Option<bool>,
    pub reuse_review_api_key: Option<bool>,
}

/// Cleaned translation preferences (legacy v1 flat API fields remain rejected;
/// cloud translation uses only the built-in official HTTPS providers in `cloud`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TranslateConfig {
    #[serde(default)]
    pub backend: TranslateBackendMode,
    #[serde(default)]
    pub think: bool,
    pub enabled: bool,
    pub enter_mode: TranslateEnterMode,
    pub target: TranslateTarget,
    pub debounce_ms: u64,
    #[serde(default = "default_cloud_translate_debounce_ms")]
    pub cloud_debounce_ms: u64,
    #[serde(default = "default_think_delay_ms")]
    pub think_delay_ms: u64,
    #[serde(default)]
    pub pinned_position: Option<(i32, i32)>,
    #[serde(default)]
    pub cloud: TranslateCloudConfig,
}

fn default_think_delay_ms() -> u64 {
    600
}

fn default_cloud_translate_debounce_ms() -> u64 {
    DEFAULT_CLOUD_TRANSLATE_DEBOUNCE_MS
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            backend: TranslateBackendMode::default(),
            enabled: false,
            think: false,
            enter_mode: TranslateEnterMode::Original,
            target: TranslateTarget::AutoZhEn,
            debounce_ms: 200,
            cloud_debounce_ms: default_cloud_translate_debounce_ms(),
            think_delay_ms: default_think_delay_ms(),
            pinned_position: None,
            cloud: TranslateCloudConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicTranslateConfig {
    pub backend: TranslateBackendMode,
    #[serde(default)]
    pub think: bool,
    pub enabled: bool,
    pub enter_mode: TranslateEnterMode,
    pub target: TranslateTarget,
    pub debounce_ms: u64,
    pub cloud_debounce_ms: u64,
    pub think_delay_ms: u64,
    #[serde(default)]
    pub pinned_position: Option<(i32, i32)>,
    pub cloud: PublicTranslateCloudConfig,
}

#[derive(Clone, Default, Deserialize)]
pub struct TranslateUpdate {
    pub backend: Option<TranslateBackendMode>,
    #[serde(default)]
    pub think: Option<bool>,
    pub enabled: Option<bool>,
    pub enter_mode: Option<TranslateEnterMode>,
    pub target: Option<TranslateTarget>,
    pub debounce_ms: Option<u64>,
    pub cloud_debounce_ms: Option<u64>,
    pub think_delay_ms: Option<u64>,
    pub pinned_position: Option<(i32, i32)>,
    pub clear_pinned_position: Option<bool>,
    #[serde(default)]
    pub cloud: Option<TranslateCloudUpdate>,
}

impl TranslateConfig {
    pub fn is_cloud(&self) -> bool {
        self.backend == TranslateBackendMode::Cloud
    }

    pub fn effective_debounce_ms(&self) -> u64 {
        if self.is_cloud() {
            self.cloud_debounce_ms.max(CLOUD_TRANSLATE_MIN_IDLE_MS)
        } else {
            self.debounce_ms
        }
    }

    fn updated(&self, update: TranslateUpdate, remote_api: &RemoteApiConfig) -> Result<Self> {
        let mut cloud = self.cloud.clone();
        if let Some(cloud_upd) = update.cloud {
            let target_provider = cloud_upd.provider.unwrap_or(cloud.provider);
            if let Some(provider) = cloud_upd.provider {
                cloud.provider = provider;
            }
            if target_provider.is_custom() {
                let old_origin = cloud.custom.origin();
                if let Some(endpoint) = cloud_upd.endpoint {
                    cloud.custom.endpoint = endpoint.trim().to_owned();
                }
                let new_origin = cloud.custom.origin();
                let origin_changed = new_origin != old_origin;
                if let Some(model) = cloud_upd.model {
                    cloud.custom.model = model.trim().to_owned();
                }
                if let Some(key) = cloud_upd.api_key {
                    let trimmed = key.trim();
                    ensure!(!trimmed.is_empty(), "请填写自定义节点的 API 密钥");
                    cloud.custom.api_key = Some(trimmed.to_owned());
                    cloud.custom.api_key_origin = new_origin;
                } else if cloud_upd.reuse_review_api_key == Some(true) {
                    match (
                        remote_api.api_key.as_ref(),
                        remote_api.api_key_origin.as_deref(),
                        new_origin.as_deref(),
                    ) {
                        (Some(key), Some(bound), Some(cur)) if bound == cur => {
                            cloud.custom.api_key = Some(key.clone());
                            cloud.custom.api_key_origin = new_origin;
                        }
                        _ => {
                            bail!("模型配置中未保存当前自定义节点来源的有效 API 密钥");
                        }
                    }
                } else if cloud_upd.clear_api_key == Some(true) || origin_changed {
                    cloud.custom.api_key = None;
                    cloud.custom.api_key_origin = None;
                }
                cloud.custom.enforce_origin_binding();
            } else {
                ensure!(
                    cloud_upd.endpoint.is_none(),
                    "内置链路使用固定官方地址，如需自定义地址请切换至「+ 自定义」"
                );
                if let Some(model) = cloud_upd.model.as_deref() {
                    let trimmed = model.trim();
                    ensure!(
                        trimmed.is_empty() || Some(trimmed) == target_provider.fixed_model(),
                        "内置链路使用固定模型，如需自定义模型请切换至「+ 自定义」"
                    );
                }
                let slot = cloud
                    .builtin_slot_mut(target_provider)
                    .expect("non-custom provider has builtin slot");
                if let Some(key) = cloud_upd.api_key {
                    let trimmed = key.trim();
                    ensure!(
                        !trimmed.is_empty(),
                        "请填写「{}」的 API 密钥",
                        target_provider.display_name()
                    );
                    slot.api_key = Some(trimmed.to_owned());
                } else if cloud_upd.reuse_review_api_key == Some(true) {
                    match (
                        remote_api.api_key.as_ref(),
                        remote_api.api_key_origin.as_deref(),
                    ) {
                        (Some(key), origin) if target_provider.matches_origin(origin) => {
                            slot.api_key = Some(key.clone());
                        }
                        _ => {
                            bail!(
                                "模型配置中未保存「{}」的有效 API 密钥",
                                target_provider.display_name()
                            );
                        }
                    }
                } else if cloud_upd.clear_api_key == Some(true) {
                    slot.api_key = None;
                }
            }
        }
        Ok(Self {
            backend: update.backend.unwrap_or(self.backend),
            enabled: update.enabled.unwrap_or(self.enabled),
            think: update.think.unwrap_or(self.think),
            enter_mode: update.enter_mode.unwrap_or(self.enter_mode),
            target: update.target.unwrap_or(self.target),
            debounce_ms: update.debounce_ms.unwrap_or(self.debounce_ms),
            cloud_debounce_ms: update.cloud_debounce_ms.unwrap_or(self.cloud_debounce_ms),
            think_delay_ms: update.think_delay_ms.unwrap_or(self.think_delay_ms),
            pinned_position: if update.clear_pinned_position == Some(true) {
                None
            } else {
                update.pinned_position.or(self.pinned_position)
            },
            cloud,
        })
    }

    fn public(&self, remote_api: &RemoteApiConfig) -> PublicTranslateConfig {
        PublicTranslateConfig {
            backend: self.backend,
            enabled: self.enabled,
            think: self.think,
            enter_mode: self.enter_mode,
            target: self.target,
            debounce_ms: self.debounce_ms,
            cloud_debounce_ms: self.cloud_debounce_ms,
            think_delay_ms: self.think_delay_ms,
            pinned_position: self.pinned_position,
            cloud: self.cloud.public(remote_api),
        }
    }
}

fn nonempty_opt(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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

fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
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

/// Auto-update preferences persisted in `config.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateConfig {
    pub auto_check: bool,
    pub auto_download: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: true,
        }
    }
}

impl UpdateConfig {
    fn updated(self, patch: UpdateConfigUpdate) -> Self {
        Self {
            auto_check: patch.auto_check.unwrap_or(self.auto_check),
            auto_download: patch.auto_download.unwrap_or(self.auto_download),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfigUpdate {
    pub auto_check: Option<bool>,
    pub auto_download: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct GuiConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub config_revision: u64,
    #[serde(default)]
    pub routing_revision: u64,
    /// Per-field modification revision stamps for optimistic concurrent merge vs 409 conflict.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    field_revisions: BTreeMap<String, u64>,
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
    #[serde(default)]
    pub onboarding_dismissed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<WindowBounds>,
    pub mode: BackendMode,
    #[serde(default)]
    pub builtin: BuiltinLlmConfig,
    #[serde(default)]
    pub external_local: ExternalLocalConfig,
    #[serde(default)]
    pub remote_api: RemoteApiConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_local_target: Option<LastLocalTarget>,
    #[serde(default)]
    pub daily_review: DailyReviewConfig,
    #[serde(default)]
    pub rime_fuzzy: RimeFuzzyConfig,
    #[serde(default)]
    pub voice_input: VoiceInputConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    pub translate: TranslateConfig,
    pub timeout_secs: u64,
    pub disable_wechat: bool,
    pub register_peers: bool,
    #[serde(default)]
    pub prompts: PromptOverrides,
}

impl Default for GuiConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            config_revision: 0,
            routing_revision: 0,
            field_revisions: BTreeMap::new(),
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
            onboarding_dismissed: false,
            window_bounds: None,
            mode: BackendMode::BuiltinLocal,
            builtin: BuiltinLlmConfig::default(),
            external_local: ExternalLocalConfig::default(),
            remote_api: RemoteApiConfig::default(),
            last_local_target: None,
            daily_review: DailyReviewConfig::default(),
            rime_fuzzy: RimeFuzzyConfig::default(),
            voice_input: VoiceInputConfig::default(),
            update: UpdateConfig::default(),
            translate: TranslateConfig::default(),
            timeout_secs: 180,
            disable_wechat: false,
            register_peers: true,
            prompts: PromptOverrides::default(),
        }
    }
}

#[derive(Serialize)]
pub struct PublicConfig {
    pub schema_version: u32,
    pub config_revision: u64,
    pub routing_revision: u64,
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
    #[serde(default)]
    pub onboarding_dismissed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<WindowBounds>,
    pub mode: BackendMode,
    pub builtin: BuiltinLlmConfig,
    pub external_local: PublicExternalLocalConfig,
    pub remote_api: PublicRemoteApiConfig,
    pub last_local_target: Option<LastLocalTarget>,
    pub daily_review: DailyReviewConfig,
    #[serde(default)]
    pub rime_fuzzy: RimeFuzzyConfig,
    #[serde(default)]
    pub voice_input: VoiceInputConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    pub translate: PublicTranslateConfig,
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
    pub onboarding_dismissed: Option<bool>,
    #[serde(default)]
    pub window_bounds: Option<WindowBounds>,
    #[serde(default)]
    pub clear_retention_days: Option<bool>,
    #[serde(default)]
    pub clear_adapters_path: Option<bool>,
    pub mode: Option<BackendMode>,
    #[serde(default)]
    pub builtin: Option<BuiltinLlmUpdate>,
    #[serde(default)]
    pub external_local: Option<ExternalLocalUpdate>,
    #[serde(default)]
    pub remote_api: Option<RemoteApiUpdate>,
    #[serde(default)]
    pub last_local_target: Option<LastLocalTarget>,
    #[serde(default)]
    pub clear_last_local_target: Option<bool>,
    #[serde(default)]
    pub daily_review: Option<DailyReviewUpdate>,
    #[serde(default)]
    pub rime_fuzzy: Option<RimeFuzzyUpdate>,
    #[serde(default)]
    pub voice_input: Option<VoiceInputUpdate>,
    #[serde(default)]
    pub update: Option<UpdateConfigUpdate>,
    pub translate: Option<TranslateUpdate>,
    pub timeout_secs: Option<u64>,
    pub disable_wechat: Option<bool>,
    pub register_peers: Option<bool>,
    pub prompts: Option<PromptOverrides>,
}

impl ConfigUpdate {
    /// Parses a JSON patch strictly, rejecting removed independent translate API fields (RFC §9.2).
    pub fn from_json_value(patch: Value) -> Result<Self> {
        reject_legacy_translate_api_fields(&patch)?;
        // Also reject unknown legacy top-level mode values cleanly.
        if let Some(mode) = patch.get("mode").and_then(Value::as_str)
            && !matches!(mode, "builtin_local" | "external_local" | "remote_api")
        {
            bail!("unsupported backend mode '{mode}'");
        }
        serde_json::from_value(patch).map_err(|_| anyhow!("invalid configuration update JSON"))
    }
}

/// Outcome of a serialized cross-process config update (RFC §8.5).
#[derive(Clone, Debug)]
pub enum ConfigSaveOutcome {
    Saved {
        config: Box<GuiConfig>,
        routing_changed: bool,
        merged_unrelated: bool,
    },
    /// Returned when `expected_revision` is stale and at least one field touched by `apply`
    /// changed after `expected_revision` (maps to HTTP 409 Conflict).
    Conflict {
        current_revision: u64,
        current_routing_revision: u64,
        conflicting_fields: Vec<String>,
    },
}

/// Detects genuine v0.10.x (schema v1) configuration files that need safe startup migration.
fn is_legacy_v1_config(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj
        .get("schema_version")
        .and_then(Value::as_u64)
        .is_some_and(|v| v >= u64::from(CONFIG_SCHEMA_VERSION))
    {
        return false;
    }
    let has_legacy_mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .is_some_and(|m| matches!(m, "local_ollama" | "custom_api"));
    let has_legacy_translate = obj
        .get("translate")
        .and_then(Value::as_object)
        .is_some_and(|t| {
            REMOVED_TRANSLATE_API_FIELDS
                .iter()
                .any(|k| t.contains_key(*k))
        });
    let has_legacy_top_level = [
        "local_model",
        "ollama_base_url",
        "api_endpoint",
        "api_model",
        "api_key",
    ]
    .iter()
    .any(|k| obj.contains_key(*k));
    has_legacy_mode || has_legacy_translate || has_legacy_top_level
}

/// Safely upgrades a v0.10.x `config.json` value to schema v2:
/// - Unconditionally strips all removed `translate.*` remote API fields (zero draft leakage).
/// - Maps legacy `local_model` tags to `builtin.preset`.
/// - Migrates legacy review-only HTTPS `api_endpoint`/`api_model`/`api_key` into `remote_api`
///   with a properly bound `api_key_origin`.
/// - Maps `local_ollama` -> `builtin_local` and `custom_api` -> `remote_api` (or `builtin_local`
///   when no valid HTTPS endpoint exists). Unknown mode strings are left intact so validation rejects them.
fn migrate_v1_config_value(mut value: Value) -> Value {
    let Some(obj) = value.as_object_mut() else {
        return value;
    };

    // Step A: strip removed translation API fields, preserving local UX settings.
    if let Some(translate) = obj.get_mut("translate").and_then(Value::as_object_mut) {
        for field in REMOVED_TRANSLATE_API_FIELDS {
            translate.remove(*field);
        }
    }

    // Step B: extract and remove legacy top-level keys.
    let legacy_local_model = obj.remove("local_model");
    obj.remove("ollama_base_url");
    let legacy_api_endpoint = obj.remove("api_endpoint");
    let legacy_api_model = obj.remove("api_model");
    let legacy_api_key = obj.remove("api_key");

    // Step C: migrate legacy local_model tag to builtin.preset if valid and unset.
    if let Some(tag) = legacy_local_model.as_ref().and_then(Value::as_str)
        && let Some(preset) = BuiltinPreset::from_legacy_tag(tag)
    {
        let builtin = obj
            .entry("builtin")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(builtin_obj) = builtin.as_object_mut()
            && !builtin_obj.contains_key("preset")
        {
            builtin_obj.insert("preset".into(), Value::String(preset.as_str().into()));
        }
    }

    // Step D: migrate legacy review-only HTTPS endpoint into remote_api with origin binding.
    if let Some(endpoint_raw) = legacy_api_endpoint.as_ref().and_then(Value::as_str) {
        let trimmed = endpoint_raw.trim();
        if !trimmed.is_empty()
            && let Ok(uri) = parse_base_url(trimmed)
            && uri
                .scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https"))
        {
            let remote = obj
                .entry("remote_api")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(remote_obj) = remote.as_object_mut() {
                let endpoint_unset = remote_obj
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty());
                if endpoint_unset {
                    remote_obj.insert("endpoint".into(), Value::String(trimmed.to_owned()));
                    if let Some(model) = legacy_api_model
                        .as_ref()
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && remote_obj
                            .get("model")
                            .and_then(Value::as_str)
                            .is_none_or(|s| s.trim().is_empty())
                    {
                        remote_obj.insert("model".into(), Value::String(model.to_owned()));
                    }
                    if let Some(key) = legacy_api_key
                        .as_ref()
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        && remote_obj
                            .get("api_key")
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty)
                        && let Ok(origin) = normalize_origin(trimmed)
                    {
                        remote_obj.insert("api_key".into(), Value::String(key.to_owned()));
                        remote_obj.insert("api_key_origin".into(), Value::String(origin));
                    }
                }
            }
        }
    }

    // Step E: map legacy backend mode values.
    let has_valid_remote_endpoint = obj
        .get("remote_api")
        .and_then(Value::as_object)
        .and_then(|r| r.get("endpoint"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| parse_base_url(s).ok())
        .is_some_and(|uri| {
            uri.scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https"))
        });

    if let Some(mode) = obj.get("mode").and_then(Value::as_str) {
        match mode {
            "local_ollama" => {
                obj.insert("mode".into(), Value::String("builtin_local".into()));
            }
            "custom_api" => {
                let next_mode = if has_valid_remote_endpoint {
                    "remote_api"
                } else {
                    "builtin_local"
                };
                obj.insert("mode".into(), Value::String(next_mode.into()));
            }
            _ => {}
        }
    }

    // Step F: stamp schema_version = 2.
    obj.insert("schema_version".into(), Value::from(CONFIG_SCHEMA_VERSION));
    value
}

impl GuiConfig {
    /// Parses configuration bytes using strict v2 schema validation (RFC §8.1).
    pub fn load_from_bytes(content: &[u8]) -> Result<Self> {
        // Parse as generic JSON first so error messages never leak secret values.
        let value: Value = serde_json::from_slice(content)
            .map_err(|_| anyhow!("invalid GUI configuration JSON"))?;
        Self::load_from_value(value)
    }

    fn load_from_disk_bytes(content: &[u8]) -> Result<(Self, bool)> {
        let value: Value = serde_json::from_slice(content)
            .map_err(|_| anyhow!("invalid GUI configuration JSON"))?;
        if is_legacy_v1_config(&value) {
            let migrated = migrate_v1_config_value(value);
            return Ok((Self::load_from_value(migrated)?, true));
        }
        Ok((Self::load_from_value(value)?, false))
    }

    pub fn load_from_value(value: Value) -> Result<Self> {
        reject_legacy_translate_api_fields(&value)?;
        if let Some(mode) = value.get("mode").and_then(Value::as_str)
            && !matches!(mode, "builtin_local" | "external_local" | "remote_api")
        {
            bail!("unknown backend mode in configuration: '{mode}'");
        }
        let mut config = serde_json::from_value::<Self>(value)
            .map_err(|_| anyhow!("invalid GUI configuration JSON"))?;
        if config.ui_theme.trim().is_empty() {
            config.ui_theme = default_ui_theme();
        }
        config.external_local.enforce_origin_binding();
        config.remote_api.enforce_origin_binding();
        config.translate.cloud.custom.enforce_origin_binding();
        config.validate()?;
        Ok(config)
    }

    pub fn load(data_dir: &Path) -> Result<Self> {
        let content = match fs::read(data_dir.join("config.json")) {
            Ok(content) => Zeroizing::new(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("read GUI configuration"),
        };
        Ok(Self::load_from_disk_bytes(&content)?.0)
    }

    /// Loads `config.json`, and if it is a legacy v0.10.x (schema v1) file, silently upgrades
    /// and atomically persists the clean v2 file under the cross-process config mutex.
    pub fn load_and_migrate(data_dir: &Path) -> Result<Self> {
        let content = match fs::read(data_dir.join("config.json")) {
            Ok(content) => Zeroizing::new(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("read GUI configuration"),
        };
        let (cfg, migrated) = Self::load_from_disk_bytes(&content)?;
        if !migrated {
            return Ok(cfg);
        }
        let mutex_name = scoped_object_name("config-mutex", data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;
        let latest = match fs::read(data_dir.join("config.json")) {
            Ok(content) => Zeroizing::new(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("read GUI configuration"),
        };
        let (latest_cfg, still_migrated) = Self::load_from_disk_bytes(&latest)?;
        if still_migrated {
            latest_cfg.save(data_dir)?;
        }
        Ok(latest_cfg)
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        self.validate()?;
        let content = Zeroizing::new(serde_json::to_vec_pretty(self)?);
        atomic_write(&data_dir.join("config.json"), &content, true)
            .context("save GUI configuration")
    }

    /// Returns the `config_revision` at which `field` was last changed.
    pub fn field_revision(&self, field: &str) -> u64 {
        self.field_revisions.get(field).copied().unwrap_or(0)
    }

    /// Serialized cross-process configuration update (RFC §8.5):
    /// 1. Acquires `(SID, normalized data_dir)` named Windows mutex.
    /// 2. Reloads latest `config.json` from disk.
    /// 3. Runs `check_permission(&latest)?` inside the lock (e.g. privacy lock 423 check).
    /// 4. Applies `apply(&latest)?` and validates the candidate.
    /// 5. Diffs touched fields; if `expected_revision` is stale:
    ///    - returns `Conflict` (409) if any touched field changed since `expected_revision`,
    ///    - otherwise merges cleanly on unrelated fields.
    /// 6. Bumps `config_revision` on change, bumps `routing_revision` ONLY on routing/credential/auth changes.
    /// 7. Atomically writes `config.json` and signals the named Windows change event.
    pub fn update_serialized(
        data_dir: &Path,
        expected_revision: Option<u64>,
        check_permission: impl FnOnce(&GuiConfig) -> Result<()>,
        apply: impl FnOnce(&GuiConfig) -> Result<GuiConfig>,
    ) -> Result<ConfigSaveOutcome> {
        fs::create_dir_all(data_dir).context("create data directory for config update")?;
        let mutex_name = scoped_object_name("config-mutex", data_dir)?;
        let _guard = acquire_named_mutex(&mutex_name, 10_000)?;

        let latest = Self::load(data_dir)?;
        check_permission(&latest)?;

        let mut next = apply(&latest)?;
        next.external_local.enforce_origin_binding();
        next.remote_api.enforce_origin_binding();
        next.translate.cloud.custom.enforce_origin_binding();
        next.schema_version = CONFIG_SCHEMA_VERSION;
        next.validate()?;

        let (touched_fields, routing_changed) = diff_config_fields(&latest, &next);

        let mut merged_unrelated = false;
        if let Some(expected) = expected_revision {
            if expected > latest.config_revision {
                return Ok(ConfigSaveOutcome::Conflict {
                    current_revision: latest.config_revision,
                    current_routing_revision: latest.routing_revision,
                    conflicting_fields: touched_fields,
                });
            }
            if expected < latest.config_revision {
                let conflicts: Vec<String> = touched_fields
                    .iter()
                    .filter(|field| latest.field_revision(field) > expected)
                    .cloned()
                    .collect();
                if !conflicts.is_empty() {
                    return Ok(ConfigSaveOutcome::Conflict {
                        current_revision: latest.config_revision,
                        current_routing_revision: latest.routing_revision,
                        conflicting_fields: conflicts,
                    });
                }
                merged_unrelated = true;
            }
        }

        if touched_fields.is_empty() {
            next.config_revision = latest.config_revision;
            next.routing_revision = latest.routing_revision;
            next.field_revisions = latest.field_revisions;
            return Ok(ConfigSaveOutcome::Saved {
                config: Box::new(next),
                routing_changed: false,
                merged_unrelated,
            });
        }

        let new_rev = latest.config_revision.saturating_add(1);
        let new_routing_rev = if routing_changed {
            latest.routing_revision.saturating_add(1)
        } else {
            latest.routing_revision
        };
        let mut field_revisions = latest.field_revisions.clone();
        for field in &touched_fields {
            field_revisions.insert(field.clone(), new_rev);
        }

        next.config_revision = new_rev;
        next.routing_revision = new_routing_rev;
        next.field_revisions = field_revisions;
        next.save(data_dir)?;

        if let Ok(event_name) = scoped_object_name("config-changed", data_dir) {
            signal_named_event(&event_name);
        }

        Ok(ConfigSaveOutcome::Saved {
            config: Box::new(next),
            routing_changed,
            merged_unrelated,
        })
    }

    pub fn config_changed_event_name(data_dir: &Path) -> Result<String> {
        scoped_object_name("config-changed", data_dir)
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
        let next_remote_api = self
            .remote_api
            .updated(update.remote_api.unwrap_or_default());
        let next_translate = self
            .translate
            .updated(update.translate.unwrap_or_default(), &next_remote_api)?;
        let config = Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            config_revision: self.config_revision,
            routing_revision: self.routing_revision,
            field_revisions: self.field_revisions.clone(),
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
            onboarding_dismissed: update
                .onboarding_dismissed
                .unwrap_or(self.onboarding_dismissed),
            window_bounds: update.window_bounds.or(self.window_bounds),
            mode: update.mode.unwrap_or(self.mode),
            builtin: self.builtin.updated(update.builtin.unwrap_or_default()),
            external_local: self
                .external_local
                .updated(update.external_local.unwrap_or_default()),
            remote_api: next_remote_api,
            last_local_target: if update.clear_last_local_target == Some(true) {
                None
            } else {
                update
                    .last_local_target
                    .or_else(|| self.last_local_target.clone())
            },
            daily_review: self
                .daily_review
                .updated(update.daily_review.unwrap_or_default()),
            rime_fuzzy: self
                .rime_fuzzy
                .updated(update.rime_fuzzy.unwrap_or_default()),
            voice_input: self
                .voice_input
                .updated(update.voice_input.unwrap_or_default()),
            update: self
                .update
                .clone()
                .updated(update.update.unwrap_or_default()),
            translate: next_translate,
            timeout_secs: update.timeout_secs.unwrap_or(self.timeout_secs),
            disable_wechat: update.disable_wechat.unwrap_or(self.disable_wechat),
            register_peers: update.register_peers.unwrap_or(self.register_peers),
            prompts,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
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
        if let Some(minutes) = self.builtin.idle_minutes {
            ensure!(
                VALID_IDLE_MINUTES.contains(&minutes),
                "builtin.idle_minutes must be one of 5, 10, 30, 60, or null"
            );
        }
        ensure!(
            (MIN_BUILTIN_CTX_SIZE..=MAX_BUILTIN_CTX_SIZE).contains(&self.builtin.ctx_size),
            "builtin.ctx_size must be between {MIN_BUILTIN_CTX_SIZE} and {MAX_BUILTIN_CTX_SIZE}"
        );
        if !self.external_local.base_url.trim().is_empty() {
            parse_base_url(&self.external_local.base_url)
                .map_err(|_| anyhow!("external_local.base_url must be a valid HTTP(S) URL without credentials, query, or fragment"))?;
        }
        if !self.remote_api.endpoint.trim().is_empty() {
            let uri = parse_base_url(&self.remote_api.endpoint)
                .map_err(|_| anyhow!("remote_api.endpoint must be a valid HTTPS URL without credentials, query, or fragment"))?;
            ensure!(
                uri.scheme_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("https")),
                "remote_api.endpoint must use https://"
            );
        }
        ensure!(
            valid_api_key(self.external_local.api_key.as_deref()),
            "invalid external local API key"
        );
        ensure!(
            valid_api_key(self.remote_api.api_key.as_deref()),
            "invalid remote API key"
        );
        if !self.translate.cloud.custom.endpoint.trim().is_empty() {
            parse_base_url(&self.translate.cloud.custom.endpoint).map_err(|_| {
                anyhow!("translate.cloud.custom.endpoint must be a valid HTTP(S) URL without credentials, query, or fragment")
            })?;
        }
        for provider in TranslateCloudProvider::BUILTINS {
            ensure!(
                valid_api_key(
                    self.translate
                        .cloud
                        .builtin_slot(provider)
                        .and_then(|s| s.api_key.as_deref())
                ),
                "invalid cloud translation API key for {}",
                provider.display_name()
            );
        }
        ensure!(
            valid_api_key(self.translate.cloud.custom.api_key.as_deref()),
            "invalid cloud translation API key for 自定义"
        );
        validate_daily_review_time(&self.daily_review.local_time)?;
        ensure!(
            (100..=3000).contains(&self.translate.debounce_ms),
            "translation debounce_ms must be between 100 and 3000"
        );
        ensure!(
            (CLOUD_TRANSLATE_MIN_IDLE_MS..=MAX_CLOUD_TRANSLATE_DEBOUNCE_MS)
                .contains(&self.translate.cloud_debounce_ms),
            "translation cloud_debounce_ms must be between {CLOUD_TRANSLATE_MIN_IDLE_MS} and {MAX_CLOUD_TRANSLATE_DEBOUNCE_MS}"
        );
        ensure!(
            (200..=5000).contains(&self.translate.think_delay_ms),
            "translation think_delay_ms must be between 200 and 5000"
        );
        ensure!(
            self.voice_input.hold_ms <= MAX_VOICE_HOLD_MS,
            "voice_input.hold_ms must be between {MIN_VOICE_HOLD_MS} and {MAX_VOICE_HOLD_MS}"
        );
        Ok(())
    }

    pub fn public(&self) -> PublicConfig {
        PublicConfig {
            schema_version: self.schema_version,
            config_revision: self.config_revision,
            routing_revision: self.routing_revision,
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
            onboarding_dismissed: self.onboarding_dismissed,
            window_bounds: self.window_bounds,
            mode: self.mode,
            builtin: self.builtin.clone(),
            external_local: self.external_local.public(),
            remote_api: self.remote_api.public(),
            last_local_target: self.last_local_target.clone(),
            daily_review: self.daily_review.clone(),
            rime_fuzzy: self.rime_fuzzy,
            voice_input: self.voice_input,
            update: self.update.clone(),
            translate: self.translate.public(&self.remote_api),
            timeout_secs: self.timeout_secs,
            disable_wechat: self.disable_wechat,
            register_peers: self.register_peers,
            prompts: self.prompts.clone(),
        }
    }
}

/// Computes which granular fields changed between `before` and `after`,
/// and whether any routing/credential/authorization field changed (`routing_changed`).
fn diff_config_fields(before: &GuiConfig, after: &GuiConfig) -> (Vec<String>, bool) {
    let mut touched = Vec::new();
    let mut routing_changed = false;

    macro_rules! check {
        ($name:literal, $a:expr, $b:expr, routing = $r:expr) => {
            if $a != $b {
                touched.push($name.to_owned());
                if $r {
                    routing_changed = true;
                }
            }
        };
    }

    check!(
        "privacy_lock",
        &before.privacy_lock,
        &after.privacy_lock,
        routing = false
    );
    check!(
        "analysis_think",
        before.analysis_think,
        after.analysis_think,
        routing = false
    );
    check!(
        "blocked_processes",
        &before.blocked_processes,
        &after.blocked_processes,
        routing = false
    );
    check!(
        "retention_days",
        before.retention_days,
        after.retention_days,
        routing = false
    );
    check!(
        "adapters_path",
        &before.adapters_path,
        &after.adapters_path,
        routing = false
    );
    check!(
        "autostart",
        before.autostart,
        after.autostart,
        routing = false
    );
    check!(
        "minimize_to_tray",
        before.minimize_to_tray,
        after.minimize_to_tray,
        routing = false
    );
    check!(
        "recall_hud_enabled",
        before.recall_hud_enabled,
        after.recall_hud_enabled,
        routing = false
    );
    check!(
        "recall_hud_hotkey",
        &before.recall_hud_hotkey,
        &after.recall_hud_hotkey,
        routing = false
    );
    check!(
        "ui_theme",
        &before.ui_theme,
        &after.ui_theme,
        routing = false
    );
    check!(
        "ui_color_mode",
        before.ui_color_mode,
        after.ui_color_mode,
        routing = false
    );
    check!(
        "onboarding_dismissed",
        before.onboarding_dismissed,
        after.onboarding_dismissed,
        routing = false
    );
    check!(
        "window_bounds",
        before.window_bounds,
        after.window_bounds,
        routing = false
    );

    // Routing, credential, and authorization fields bump routing_revision.
    check!("mode", before.mode, after.mode, routing = true);
    check!(
        "builtin.preset",
        before.builtin.preset,
        after.builtin.preset,
        routing = true
    );
    check!(
        "builtin.llm_root",
        &before.builtin.llm_root,
        &after.builtin.llm_root,
        routing = false
    );
    check!(
        "builtin.idle_minutes",
        before.builtin.idle_minutes,
        after.builtin.idle_minutes,
        routing = false
    );
    check!(
        "builtin.ctx_size",
        before.builtin.ctx_size,
        after.builtin.ctx_size,
        routing = true
    );

    check!(
        "external_local.base_url",
        &before.external_local.base_url,
        &after.external_local.base_url,
        routing = true
    );
    check!(
        "external_local.model",
        &before.external_local.model,
        &after.external_local.model,
        routing = true
    );
    check!(
        "external_local.api_key",
        &before.external_local.api_key,
        &after.external_local.api_key,
        routing = true
    );
    check!(
        "external_local.api_key_origin",
        &before.external_local.api_key_origin,
        &after.external_local.api_key_origin,
        routing = true
    );
    check!(
        "external_local.local_confirmed_identity",
        &before.external_local.local_confirmed_identity,
        &after.external_local.local_confirmed_identity,
        routing = true
    );
    check!(
        "external_local.trusted_unknown_log_policy_identity",
        &before.external_local.trusted_unknown_log_policy_identity,
        &after.external_local.trusted_unknown_log_policy_identity,
        routing = true
    );
    check!(
        "external_local.strata_unload_authorized_identity",
        &before.external_local.strata_unload_authorized_identity,
        &after.external_local.strata_unload_authorized_identity,
        routing = true
    );

    check!(
        "remote_api.endpoint",
        &before.remote_api.endpoint,
        &after.remote_api.endpoint,
        routing = true
    );
    check!(
        "remote_api.model",
        &before.remote_api.model,
        &after.remote_api.model,
        routing = true
    );
    check!(
        "remote_api.api_key",
        &before.remote_api.api_key,
        &after.remote_api.api_key,
        routing = true
    );
    check!(
        "remote_api.api_key_origin",
        &before.remote_api.api_key_origin,
        &after.remote_api.api_key_origin,
        routing = true
    );

    check!(
        "last_local_target",
        &before.last_local_target,
        &after.last_local_target,
        routing = true
    );
    check!(
        "daily_review",
        &before.daily_review,
        &after.daily_review,
        routing = false
    );

    check!(
        "rime_fuzzy",
        &before.rime_fuzzy,
        &after.rime_fuzzy,
        routing = false
    );
    check!(
        "voice_input",
        &before.voice_input,
        &after.voice_input,
        routing = false
    );
    check!("update", &before.update, &after.update, routing = false);
    check!(
        "translate.backend",
        before.translate.backend,
        after.translate.backend,
        routing = true
    );
    check!(
        "translate.enabled",
        before.translate.enabled,
        after.translate.enabled,
        routing = false
    );
    check!(
        "translate.think",
        before.translate.think,
        after.translate.think,
        routing = false
    );
    check!(
        "translate.enter_mode",
        before.translate.enter_mode,
        after.translate.enter_mode,
        routing = false
    );
    check!(
        "translate.target",
        before.translate.target,
        after.translate.target,
        routing = false
    );
    check!(
        "translate.debounce_ms",
        before.translate.debounce_ms,
        after.translate.debounce_ms,
        routing = false
    );
    check!(
        "translate.cloud_debounce_ms",
        before.translate.cloud_debounce_ms,
        after.translate.cloud_debounce_ms,
        routing = false
    );
    check!(
        "translate.think_delay_ms",
        before.translate.think_delay_ms,
        after.translate.think_delay_ms,
        routing = false
    );
    check!(
        "translate.pinned_position",
        before.translate.pinned_position,
        after.translate.pinned_position,
        routing = false
    );
    check!(
        "translate.cloud.provider",
        before.translate.cloud.provider,
        after.translate.cloud.provider,
        routing = true
    );
    check!(
        "translate.cloud.doubao.model",
        &before.translate.cloud.doubao.model,
        &after.translate.cloud.doubao.model,
        routing = true
    );
    check!(
        "translate.cloud.doubao.api_key",
        &before.translate.cloud.doubao.api_key,
        &after.translate.cloud.doubao.api_key,
        routing = true
    );
    check!(
        "translate.cloud.deepseek.model",
        &before.translate.cloud.deepseek.model,
        &after.translate.cloud.deepseek.model,
        routing = true
    );
    check!(
        "translate.cloud.deepseek.api_key",
        &before.translate.cloud.deepseek.api_key,
        &after.translate.cloud.deepseek.api_key,
        routing = true
    );
    check!(
        "translate.cloud.glm.model",
        &before.translate.cloud.glm.model,
        &after.translate.cloud.glm.model,
        routing = true
    );
    check!(
        "translate.cloud.glm.api_key",
        &before.translate.cloud.glm.api_key,
        &after.translate.cloud.glm.api_key,
        routing = true
    );
    check!(
        "translate.cloud.custom.endpoint",
        &before.translate.cloud.custom.endpoint,
        &after.translate.cloud.custom.endpoint,
        routing = true
    );
    check!(
        "translate.cloud.custom.model",
        &before.translate.cloud.custom.model,
        &after.translate.cloud.custom.model,
        routing = true
    );
    check!(
        "translate.cloud.custom.api_key",
        &before.translate.cloud.custom.api_key,
        &after.translate.cloud.custom.api_key,
        routing = true
    );
    check!(
        "translate.cloud.custom.api_key_origin",
        &before.translate.cloud.custom.api_key_origin,
        &after.translate.cloud.custom.api_key_origin,
        routing = true
    );
    check!(
        "timeout_secs",
        before.timeout_secs,
        after.timeout_secs,
        routing = false
    );
    check!(
        "disable_wechat",
        before.disable_wechat,
        after.disable_wechat,
        routing = false
    );
    check!(
        "register_peers",
        before.register_peers,
        after.register_peers,
        routing = false
    );
    check!("prompts", &before.prompts, &after.prompts, routing = false);

    (touched, routing_changed)
}

fn validate_daily_review_time(time: &str) -> Result<()> {
    let bytes = time.as_bytes();
    ensure!(
        bytes.len() == 5 && bytes[2] == b':',
        "daily_review.local_time must be in HH:MM format"
    );
    let hour: u32 = time[..2]
        .parse()
        .map_err(|_| anyhow!("daily_review.local_time must be in HH:MM format"))?;
    let minute: u32 = time[3..]
        .parse()
        .map_err(|_| anyhow!("daily_review.local_time must be in HH:MM format"))?;
    ensure!(
        hour <= 23 && minute <= 59,
        "daily_review.local_time must be between 00:00 and 23:59"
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
    for part in chord
        .split('+')
        .map(|part| part.trim().to_ascii_uppercase())
    {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keystore::load_or_create_key_file;
    use crate::test_support::ScratchDir;

    #[test]
    fn rejects_unknown_modes_and_legacy_translate_api_fields_on_load() {
        for bad_mode in ["future_magic_mode", "custom_api", "legacy_local"] {
            let err = GuiConfig::load_from_value(serde_json::json!({
                "mode": bad_mode,
                "api_key": "sk-super-secret"
            }))
            .unwrap_err();
            assert!(err.to_string().contains(bad_mode));
            assert!(!err.to_string().contains("sk-super-secret"));
        }

        for field in REMOVED_TRANSLATE_API_FIELDS {
            let err = GuiConfig::load_from_value(serde_json::json!({
                "mode": "builtin_local",
                "translate": {
                    (*field): "sk-secret-value"
                }
            }))
            .unwrap_err();
            assert!(err.to_string().contains(field));
            assert!(!err.to_string().contains("sk-secret-value"));
        }
    }

    #[test]
    fn accepts_strict_v2_modes() -> Result<()> {
        for (mode, expected) in [
            ("builtin_local", BackendMode::BuiltinLocal),
            ("external_local", BackendMode::ExternalLocal),
            ("remote_api", BackendMode::RemoteApi),
        ] {
            let cfg = GuiConfig::load_from_value(serde_json::json!({
                "schema_version": CONFIG_SCHEMA_VERSION,
                "mode": mode
            }))?;
            assert_eq!(cfg.mode, expected);
            assert_eq!(cfg.schema_version, CONFIG_SCHEMA_VERSION);
        }
        Ok(())
    }

    #[test]
    fn rejects_legacy_translate_api_fields_on_update() {
        for field in REMOVED_TRANSLATE_API_FIELDS {
            let patch = serde_json::json!({
                "translate": {
                    (*field): "sk-secret-value"
                }
            });
            let err = ConfigUpdate::from_json_value(patch).err().unwrap();
            assert!(err.to_string().contains(field));
            assert!(!err.to_string().contains("sk-secret-value"));
        }
    }

    #[test]
    fn origin_bound_keys_clear_when_origin_changes() -> Result<()> {
        let cfg = GuiConfig::default().updated(ConfigUpdate {
            external_local: Some(ExternalLocalUpdate {
                base_url: Some("http://127.0.0.1:8080/v1".into()),
                model: Some("m1".into()),
                api_key: Some("sk-ext-123456".into()),
                local_confirmed_identity: Some("id-a".into()),
                strata_unload_authorized_identity: Some("id-a".into()),
                ..Default::default()
            }),
            remote_api: Some(RemoteApiUpdate {
                endpoint: Some("https://api.openai.com/v1".into()),
                model: Some("r1".into()),
                api_key: Some("sk-rem-654321".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(cfg.external_local.api_key.as_deref(), Some("sk-ext-123456"));
        assert_eq!(cfg.remote_api.api_key.as_deref(), Some("sk-rem-654321"));

        // Same origin path change keeps key & identity.
        let same_origin = cfg.updated(ConfigUpdate {
            external_local: Some(ExternalLocalUpdate {
                base_url: Some("http://127.0.0.1:8080/other/v1".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(
            same_origin.external_local.api_key.as_deref(),
            Some("sk-ext-123456")
        );

        // Changing external port clears key + trust + unload auth, leaves remote untouched.
        let changed_ext = cfg.updated(ConfigUpdate {
            external_local: Some(ExternalLocalUpdate {
                base_url: Some("http://127.0.0.1:9090/v1".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert!(changed_ext.external_local.api_key.is_none());
        assert!(changed_ext.external_local.api_key_origin.is_none());
        assert!(
            changed_ext
                .external_local
                .local_confirmed_identity
                .is_none()
        );
        assert!(
            changed_ext
                .external_local
                .strata_unload_authorized_identity
                .is_none()
        );
        assert_eq!(
            changed_ext.remote_api.api_key.as_deref(),
            Some("sk-rem-654321")
        );

        // Changing remote host clears remote key, leaves external untouched.
        let changed_rem = cfg.updated(ConfigUpdate {
            remote_api: Some(RemoteApiUpdate {
                endpoint: Some("https://evil.example.com/v1".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert!(changed_rem.remote_api.api_key.is_none());
        assert!(changed_rem.remote_api.api_key_origin.is_none());
        assert_eq!(
            changed_rem.external_local.api_key.as_deref(),
            Some("sk-ext-123456")
        );
        Ok(())
    }

    #[test]
    fn concurrent_revision_merge_vs_conflict_and_routing_revision() -> Result<()> {
        let dir = ScratchDir::new()?;
        let initial = GuiConfig::default();
        initial.save(dir.path())?;

        // Window bounds update bumps config_revision but NOT routing_revision.
        let out1 = GuiConfig::update_serialized(
            dir.path(),
            Some(0),
            |_| Ok(()),
            |cfg| {
                cfg.updated(ConfigUpdate {
                    window_bounds: Some(WindowBounds {
                        x: 10,
                        y: 20,
                        width: 1200,
                        height: 800,
                        maximized: false,
                    }),
                    ..Default::default()
                })
            },
        )?;
        let (rev1, routing1) = match out1 {
            ConfigSaveOutcome::Saved {
                config,
                routing_changed,
                merged_unrelated,
            } => {
                assert!(!routing_changed);
                assert!(!merged_unrelated);
                assert_eq!(config.config_revision, 1);
                assert_eq!(config.routing_revision, 0);
                (config.config_revision, config.routing_revision)
            }
            ConfigSaveOutcome::Conflict { .. } => panic!("unexpected conflict"),
        };
        assert_eq!((rev1, routing1), (1, 0));

        // Stale revision (0) touching UNRELATED field (`builtin.preset`) merges cleanly and bumps routing_revision!
        let out2 = GuiConfig::update_serialized(
            dir.path(),
            Some(0),
            |_| Ok(()),
            |cfg| {
                cfg.updated(ConfigUpdate {
                    builtin: Some(BuiltinLlmUpdate {
                        preset: Some(BuiltinPreset::Qwen35_4B),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            },
        )?;
        match out2 {
            ConfigSaveOutcome::Saved {
                config,
                routing_changed,
                merged_unrelated,
            } => {
                assert!(routing_changed);
                assert!(merged_unrelated);
                assert_eq!(config.config_revision, 2);
                assert_eq!(config.routing_revision, 1);
                assert_eq!(config.builtin.preset, BuiltinPreset::Qwen35_4B);
                // window_bounds from rev 1 must be preserved!
                assert_eq!(config.window_bounds.unwrap().width, 1200);
            }
            ConfigSaveOutcome::Conflict { .. } => panic!("unrelated merge should succeed"),
        }

        // Stale revision (1) touching SAME field (`builtin.preset`) returns Conflict (409)!
        let out3 = GuiConfig::update_serialized(
            dir.path(),
            Some(1),
            |_| Ok(()),
            |cfg| {
                cfg.updated(ConfigUpdate {
                    builtin: Some(BuiltinLlmUpdate {
                        preset: Some(BuiltinPreset::Qwen35_9B),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            },
        )?;
        match out3 {
            ConfigSaveOutcome::Conflict {
                current_revision,
                current_routing_revision,
                conflicting_fields,
            } => {
                assert_eq!(current_revision, 2);
                assert_eq!(current_routing_revision, 1);
                assert!(conflicting_fields.contains(&"builtin.preset".to_owned()));
            }
            ConfigSaveOutcome::Saved { .. } => panic!("same-field stale update must conflict"),
        }

        // Permission check failure prevents write.
        let err = GuiConfig::update_serialized(
            dir.path(),
            Some(2),
            |_| bail!("locked"),
            |cfg| {
                cfg.updated(ConfigUpdate {
                    ui_theme: Some("firefly_aster".into()),
                    ..Default::default()
                })
            },
        );
        assert!(err.is_err());
        assert_eq!(GuiConfig::load(dir.path())?.config_revision, 2);
        Ok(())
    }

    #[test]
    fn idle_minutes_and_daily_review_validation() -> Result<()> {
        let base = GuiConfig::default();
        assert_eq!(base.builtin.idle_minutes, Some(10));
        assert_eq!(base.builtin.ctx_size, 32_768);
        assert!(!base.daily_review.enabled);
        assert_eq!(base.daily_review.local_time, "21:00");

        for valid in [Some(5), Some(10), Some(30), Some(60), None] {
            let patch = serde_json::json!({ "builtin": { "idle_minutes": valid } });
            let update = ConfigUpdate::from_json_value(patch)?;
            let next = base.updated(update)?;
            assert_eq!(next.builtin.idle_minutes, valid);
        }
        for invalid in [0, 1, 15, 120] {
            let patch = serde_json::json!({ "builtin": { "idle_minutes": invalid } });
            let update = ConfigUpdate::from_json_value(patch)?;
            assert!(base.updated(update).is_err());
        }
        assert!(
            base.updated(ConfigUpdate {
                daily_review: Some(DailyReviewUpdate {
                    local_time: Some("24:00".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            base.updated(ConfigUpdate {
                daily_review: Some(DailyReviewUpdate {
                    enabled: Some(true),
                    local_time: Some("08:30".into()),
                    target: Some(DailyReviewTarget::Builtin {
                        preset: BuiltinPreset::Qwen35_4B
                    }),
                }),
                ..Default::default()
            })
            .is_ok()
        );
        Ok(())
    }

    #[test]
    fn locked_config_scope_enforcement() {
        for key in [
            "prompts",
            "daily_review",
            "analysis_think",
            "register_peers",
            "retention_days",
            "clear_retention_days",
        ] {
            assert!(
                check_locked_update_allowed(&serde_json::json!({ key: null })).is_err(),
                "memory config key '{key}' must be blocked while locked"
            );
        }
        assert!(
            check_locked_update_allowed(&serde_json::json!({
                "ui_theme": "firefly_aster",
                "ui_color_mode": "dark",
                "onboarding_dismissed": true,
                "window_bounds": { "x": 0, "y": 0, "width": 800, "height": 600 },
                "mode": "remote_api",
                "builtin": { "preset": "qwen3.5-9b" },
                "external_local": { "base_url": "http://127.0.0.1:8080" },
                "remote_api": { "model": "gpt-4.1-mini" },
                "translate": { "enabled": true },
                "rime_fuzzy": { "horizontal": true },
                "voice_input": { "enabled": true },
                "disable_wechat": false,
                "blocked_processes": ["keepass.exe"],
                "adapters_path": "",
                "autostart": false,
                "minimize_to_tray": true,
                "recall_hud_enabled": true,
                "recall_hud_hotkey": "Alt+Shift+Space"
            }))
            .is_ok()
        );
    }

    #[test]
    fn dpapi_round_trip_and_public_redaction() -> Result<()> {
        let dir = ScratchDir::new()?;
        let key = "sk-remote-secret-9876";
        let cfg = GuiConfig::default().updated(ConfigUpdate {
            mode: Some(BackendMode::RemoteApi),
            remote_api: Some(RemoteApiUpdate {
                endpoint: Some("https://api.example.com/v1".into()),
                model: Some("model-x".into()),
                api_key: Some(key.into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        cfg.save(dir.path())?;
        #[cfg(windows)]
        {
            let disk = fs::read_to_string(dir.path().join("config.json"))?;
            assert!(!disk.contains(key));
            assert!(disk.contains("dpapi:"));
        }
        let reloaded = GuiConfig::load(dir.path())?;
        assert_eq!(reloaded.remote_api.api_key.as_deref(), Some(key));
        let public = serde_json::to_value(reloaded.public())?;
        assert!(!public.to_string().contains(key));
        assert_eq!(public["remote_api"]["api_key_hint"], "sk-...9876");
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
    fn migrates_v0_10_local_ollama_config_silently_and_strips_translate_api_fields() -> Result<()> {
        let dir = ScratchDir::new()?;
        let legacy = serde_json::json!({
            "mode": "local_ollama",
            "local_model": "qwen3.5:4b",
            "ollama_base_url": "http://127.0.0.1:11434",
            "blocked_processes": ["keepass.exe"],
            "ui_theme": "firefly_aster",
            "rime_fuzzy": {
                "enabled": true,
                "n_l": true
            },
            "voice_input": {
                "enabled": true,
                "hold_ms": 200
            },
            "privacy_lock": {
                "enabled": true,
                "salt_hex": "00".repeat(16),
                "hash_hex": "11".repeat(32),
                "iterations": 100000
            },
            "translate": {
                "enabled": true,
                "think": true,
                "provider_mode": "custom_api",
                "local_model": "qwen3.5:9b",
                "api_endpoint": "https://legacy-translate.example/v1",
                "api_model": "gpt-4o-mini",
                "api_key": "sk-translate-must-be-dropped",
                "clear_api_key": false,
                "debounce_ms": 400
            }
        });
        let raw_legacy = serde_json::to_string_pretty(&legacy)?;
        fs::write(dir.path().join("config.json"), &raw_legacy)?;

        // Read-only load must succeed WITHOUT modifying disk file.
        let loaded = GuiConfig::load(dir.path())?;
        assert_eq!(loaded.mode, BackendMode::BuiltinLocal);
        assert_eq!(loaded.builtin.preset, BuiltinPreset::Qwen35_4B);
        assert_eq!(loaded.blocked_processes, ["keepass.exe"]);
        assert_eq!(loaded.ui_theme, "firefly_aster");
        assert!(loaded.rime_fuzzy.enabled && loaded.rime_fuzzy.n_l);
        assert_eq!(loaded.voice_input.hold_ms, 200);
        assert!(loaded.privacy_lock.enabled);
        assert!(loaded.translate.enabled && loaded.translate.think);
        assert_eq!(loaded.translate.debounce_ms, 400);
        assert_eq!(
            fs::read_to_string(dir.path().join("config.json"))?,
            raw_legacy
        );

        // Startup migration persists clean v2 JSON with zero removed translate fields.
        let migrated = GuiConfig::load_and_migrate(dir.path())?;
        assert_eq!(migrated.schema_version, CONFIG_SCHEMA_VERSION);
        let disk = fs::read_to_string(dir.path().join("config.json"))?;
        assert!(!disk.contains("provider_mode"));
        assert!(!disk.contains("ollama_base_url"));
        assert!(!disk.contains("sk-translate-must-be-dropped"));
        let disk_val: Value = serde_json::from_str(&disk)?;
        assert_eq!(disk_val["schema_version"], CONFIG_SCHEMA_VERSION);
        assert_eq!(disk_val["mode"], "builtin_local");
        assert_eq!(disk_val["builtin"]["preset"], "qwen3.5-4b");
        assert!(disk_val.get("local_model").is_none());
        for removed in REMOVED_TRANSLATE_API_FIELDS {
            assert!(disk_val["translate"].get(*removed).is_none(), "{removed}");
        }
        Ok(())
    }

    #[test]
    fn migrates_v0_10_custom_api_config_to_remote_api_preserving_origin_bound_key() -> Result<()> {
        let dir = ScratchDir::new()?;
        let review_key = "sk-review-only-123456";
        let translate_key = "sk-translate-removed-9999";
        let legacy = serde_json::json!({
            "mode": "custom_api",
            "api_endpoint": "https://api.example.com/v1",
            "api_model": "gpt-4o",
            "api_key": review_key,
            "translate": {
                "enabled": false,
                "provider_mode": "custom_api",
                "api_key": translate_key
            }
        });
        fs::write(dir.path().join("config.json"), legacy.to_string())?;

        let migrated = GuiConfig::load_and_migrate(dir.path())?;
        assert_eq!(migrated.mode, BackendMode::RemoteApi);
        assert_eq!(migrated.remote_api.endpoint, "https://api.example.com/v1");
        assert_eq!(migrated.remote_api.model, "gpt-4o");
        assert_eq!(migrated.remote_api.api_key.as_deref(), Some(review_key));
        assert_eq!(
            migrated.remote_api.api_key_origin.as_deref(),
            Some("https://api.example.com:443")
        );

        let disk = fs::read_to_string(dir.path().join("config.json"))?;
        assert!(!disk.contains(translate_key));
        assert!(!disk.contains("provider_mode"));
        #[cfg(windows)]
        {
            assert!(!disk.contains(review_key));
            assert!(disk.contains("dpapi:"));
        }
        Ok(())
    }

    #[test]
    fn legacy_custom_api_with_http_endpoint_falls_back_to_builtin_local_safely() -> Result<()> {
        let dir = ScratchDir::new()?;
        let legacy = serde_json::json!({
            "mode": "custom_api",
            "api_endpoint": "http://10.0.0.5/v1",
            "api_model": "internal",
            "api_key": "sk-insecure-http-key",
            "translate": {
                "provider_mode": "custom_api"
            }
        });
        fs::write(dir.path().join("config.json"), legacy.to_string())?;

        let migrated = GuiConfig::load_and_migrate(dir.path())?;
        assert_eq!(migrated.mode, BackendMode::BuiltinLocal);
        assert!(migrated.remote_api.endpoint.is_empty());
        assert!(migrated.remote_api.api_key.is_none());
        let disk = fs::read_to_string(dir.path().join("config.json"))?;
        assert!(!disk.contains("sk-insecure-http-key"));
        assert!(!disk.contains("10.0.0.5"));
        Ok(())
    }

    #[test]
    fn v2_config_with_removed_translate_fields_is_still_rejected() -> Result<()> {
        let dir = ScratchDir::new()?;
        let invalid_v2 = serde_json::json!({
            "schema_version": CONFIG_SCHEMA_VERSION,
            "mode": "builtin_local",
            "translate": {
                "provider_mode": "custom_api"
            }
        });
        fs::write(dir.path().join("config.json"), invalid_v2.to_string())?;
        assert!(GuiConfig::load(dir.path()).is_err());
        assert!(GuiConfig::load_and_migrate(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn update_config_defaults_and_revision_conflict_detection() -> Result<()> {
        let dir = ScratchDir::new()?;
        let raw_without_update = serde_json::json!({
            "schema_version": CONFIG_SCHEMA_VERSION,
            "mode": "builtin_local"
        });
        fs::write(
            dir.path().join("config.json"),
            raw_without_update.to_string(),
        )?;

        let cfg = GuiConfig::load(dir.path())?;
        assert!(cfg.update.auto_check);
        assert!(cfg.update.auto_download);
        assert!(is_locked_config_key_allowed("update"));

        let rev0 = cfg.config_revision;
        let saved = GuiConfig::update_serialized(
            dir.path(),
            Some(rev0),
            |_| Ok(()),
            |c| {
                c.updated(ConfigUpdate {
                    update: Some(UpdateConfigUpdate {
                        auto_check: Some(false),
                        auto_download: None,
                    }),
                    ..Default::default()
                })
            },
        )?;
        let rev1 = match saved {
            ConfigSaveOutcome::Saved { config, .. } => {
                assert!(!config.update.auto_check);
                assert!(config.update.auto_download);
                config.config_revision
            }
            ConfigSaveOutcome::Conflict { .. } => bail!("unexpected conflict"),
        };
        assert!(rev1 > rev0);

        let conflict = GuiConfig::update_serialized(
            dir.path(),
            Some(rev0),
            |_| Ok(()),
            |c| {
                c.updated(ConfigUpdate {
                    update: Some(UpdateConfigUpdate {
                        auto_check: Some(true),
                        auto_download: None,
                    }),
                    ..Default::default()
                })
            },
        )?;
        assert!(matches!(conflict, ConfigSaveOutcome::Conflict { .. }));
        Ok(())
    }

    #[test]
    fn cloud_translate_slots_reuse_key_validation_and_routing_revision() -> Result<()> {
        let dir = ScratchDir::new()?;

        // Doubao fixed model is strictly pinned to doubao-seed-2-1-lite-260915.
        assert_eq!(
            TranslateCloudProvider::Doubao.fixed_model(),
            Some("doubao-seed-2-1-lite-260915")
        );

        // Built-in providers reject arbitrary endpoint or model overrides.
        assert!(
            GuiConfig::default()
                .updated(ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        backend: Some(TranslateBackendMode::Cloud),
                        cloud: Some(TranslateCloudUpdate {
                            provider: Some(TranslateCloudProvider::Doubao),
                            endpoint: Some("https://evil.example/v1".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(
            GuiConfig::default()
                .updated(ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        backend: Some(TranslateBackendMode::Cloud),
                        cloud: Some(TranslateCloudUpdate {
                            provider: Some(TranslateCloudProvider::Doubao),
                            model: Some("other-model".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_err()
        );

        // Unknown field inside translate.cloud (e.g. base_url) is rejected by deny_unknown_fields.
        assert!(
            ConfigUpdate::from_json_value(serde_json::json!({
                "translate": { "cloud": { "base_url": "https://evil.example/v1" } }
            }))
            .is_err()
        );

        // Custom channel accepts http/https endpoint + model + optional origin-bound API key.
        let custom_cfg = GuiConfig::default().updated(ConfigUpdate {
            translate: Some(TranslateUpdate {
                backend: Some(TranslateBackendMode::Cloud),
                cloud: Some(TranslateCloudUpdate {
                    provider: Some(TranslateCloudProvider::Custom),
                    endpoint: Some("http://127.0.0.1:9999/v1".into()),
                    model: Some("my-local-model".into()),
                    api_key: Some("sk-custom-origin-1".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(
            custom_cfg.translate.cloud.custom.api_key_origin.as_deref(),
            Some("http://127.0.0.1:9999")
        );
        // Changing custom origin clears the bound API key.
        let custom_moved = custom_cfg.updated(ConfigUpdate {
            translate: Some(TranslateUpdate {
                cloud: Some(TranslateCloudUpdate {
                    provider: Some(TranslateCloudProvider::Custom),
                    endpoint: Some("https://other.example/v1".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert!(custom_moved.translate.cloud.custom.api_key.is_none());
        assert!(custom_moved.translate.cloud.custom.api_key_origin.is_none());

        // Reject cloud_debounce_ms < 1000.
        assert!(
            GuiConfig::default()
                .updated(ConfigUpdate {
                    translate: Some(TranslateUpdate {
                        cloud_debounce_ms: Some(999),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_err()
        );

        // Reuse review key fails when review origin does not match target provider.
        let cfg = GuiConfig::default().updated(ConfigUpdate {
            mode: Some(BackendMode::RemoteApi),
            remote_api: Some(RemoteApiUpdate {
                endpoint: Some("https://api.deepseek.com/v1".into()),
                model: Some("deepseek-chat".into()),
                api_key: Some("sk-review-deepseek-123456".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert!(
            cfg.updated(ConfigUpdate {
                translate: Some(TranslateUpdate {
                    backend: Some(TranslateBackendMode::Cloud),
                    cloud: Some(TranslateCloudUpdate {
                        provider: Some(TranslateCloudProvider::Doubao),
                        reuse_review_api_key: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .is_err()
        );

        // Reuse succeeds when review origin matches DeepSeek official origin.
        let public_before = cfg.public();
        assert!(public_before.translate.cloud.deepseek.can_reuse_review_key);
        assert!(!public_before.translate.cloud.doubao.can_reuse_review_key);
        assert!(!public_before.translate.cloud.glm.can_reuse_review_key);

        let reused = cfg.updated(ConfigUpdate {
            translate: Some(TranslateUpdate {
                backend: Some(TranslateBackendMode::Cloud),
                cloud: Some(TranslateCloudUpdate {
                    provider: Some(TranslateCloudProvider::Deepseek),
                    reuse_review_api_key: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert_eq!(
            reused.translate.cloud.deepseek.api_key.as_deref(),
            Some("sk-review-deepseek-123456")
        );
        assert!(reused.translate.cloud.doubao.api_key.is_none());
        assert_eq!(reused.translate.effective_debounce_ms(), 1000);
        assert!(!format!("{:?}", reused.translate.cloud).contains("sk-review-deepseek-123456"));

        // Save/load round-trip preserves encrypted key & per-provider slot isolation.
        reused.save(dir.path())?;
        let reloaded = GuiConfig::load(dir.path())?;
        assert_eq!(reloaded.translate.backend, TranslateBackendMode::Cloud);
        assert_eq!(
            reloaded.translate.cloud.provider,
            TranslateCloudProvider::Deepseek
        );
        assert_eq!(
            reloaded.translate.cloud.deepseek.api_key.as_deref(),
            Some("sk-review-deepseek-123456")
        );
        #[cfg(windows)]
        {
            let raw = fs::read_to_string(dir.path().join("config.json"))?;
            assert!(!raw.contains("sk-review-deepseek-123456"));
            assert!(raw.contains("dpapi:"));
        }

        // Switching cloud provider/model/key bumps routing_revision.
        let (touched, routing_changed) = diff_config_fields(&cfg, &reused);
        assert!(routing_changed);
        assert!(touched.iter().any(|f| f == "translate.backend"));
        assert!(touched.iter().any(|f| f == "translate.cloud.provider"));
        assert!(
            touched
                .iter()
                .any(|f| f == "translate.cloud.deepseek.api_key")
        );
        Ok(())
    }
}
