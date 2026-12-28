use std::{fmt, net::SocketAddr, time::Duration};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use ureq::Agent;

use crate::{
    config::{
        BackendMode, BuiltinPreset, DailyReviewTarget, GuiConfig, LastLocalTarget,
        TranslateCloudProvider,
    },
    net_util::{
        VerifiedLocalSocket, canonical_base_url, is_loopback_host, normalize_origin,
        parse_base_url, parse_windows_proxy_server, verify_local_service_endpoint,
        verify_public_https_endpoint, windows_proxy_server,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionSource {
    ManualGui,
    Cli,
    Mcp,
    ScheduledDaily,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogRetentionPolicy {
    Disabled,
    Enabled,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalTargetKind {
    Builtin { preset: BuiltinPreset },
    External,
}

/// Capability token proving a target is verified for local-only translation (RFC §2.1).
///
/// All fields are private. Can ONLY be constructed from:
/// - a verified loopback built-in runtime lease (`from_builtin_lease`), or
/// - a verified local external service passing NIC/listener/PID, local-execution qualification,
///   and Request-Monitor log-retention policy checks (`from_verified_external`).
#[derive(Clone)]
pub struct VerifiedLocalTarget {
    kind: LocalTargetKind,
    is_strata: bool,
    base_url: String,
    origin: String,
    service_identity: String,
    model: String,
    api_key: Option<String>,
    ctx_size: Option<u32>,
    routing_revision: u64,
    log_policy: LogRetentionPolicy,
    verified_socket: VerifiedLocalSocket,
}

impl fmt::Debug for VerifiedLocalTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedLocalTarget")
            .field("kind", &self.kind)
            .field("is_strata", &self.is_strata)
            .field("base_url", &self.base_url)
            .field("origin", &self.origin)
            .field("service_identity", &self.service_identity)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .field("ctx_size", &self.ctx_size)
            .field("routing_revision", &self.routing_revision)
            .field("log_policy", &self.log_policy)
            .finish()
    }
}

impl VerifiedLocalTarget {
    /// Constructs a `VerifiedLocalTarget` from a verified built-in loopback runtime lease.
    pub fn from_builtin_lease(
        preset: BuiltinPreset,
        base_url: &str,
        model: &str,
        service_identity: &str,
        session_token: &str,
        ctx_size: u32,
        routing_revision: u64,
    ) -> Result<Self> {
        let uri = parse_base_url(base_url)?;
        let host = uri.host().unwrap_or("");
        ensure!(
            is_loopback_host(host),
            "built-in runtime must bind strictly to loopback"
        );
        ensure!(!model.trim().is_empty(), "built-in model alias is required");
        ensure!(
            !service_identity.trim().is_empty(),
            "built-in service_identity is required"
        );
        ensure!(
            !session_token.trim().is_empty(),
            "built-in session token is required"
        );
        ensure!(ctx_size > 0, "built-in ctx_size must be positive");

        let verified_socket = verify_local_service_endpoint(base_url)?;
        ensure!(
            verified_socket.is_loopback,
            "built-in runtime socket must be loopback"
        );

        Ok(Self {
            kind: LocalTargetKind::Builtin { preset },
            is_strata: false,
            base_url: verified_socket.base_url.clone(),
            origin: verified_socket.origin.clone(),
            service_identity: service_identity.to_owned(),
            model: model.trim().to_owned(),
            api_key: Some(session_token.to_owned()),
            ctx_size: Some(ctx_size),
            routing_revision,
            log_policy: LogRetentionPolicy::Disabled,
            verified_socket,
        })
    }

    /// Constructs a `VerifiedLocalTarget` from a verified external local service (e.g. Strata).
    /// Enforces RFC §2.1 local-execution qualification, identity binding, origin-bound API key,
    /// and Request-Monitor log-retention policy checks.
    pub fn from_verified_external(
        config: &GuiConfig,
        verified_socket: VerifiedLocalSocket,
        expected_service_identity: &str,
        is_known_local_strata: bool,
        log_policy: LogRetentionPolicy,
    ) -> Result<Self> {
        let ext = &config.external_local;
        let model = ext.model.trim();
        ensure!(!model.is_empty(), "external local model name is required");
        // RFC §2.1(3): local IP/port alone does not prove local execution.
        let identity_ok = crate::net_util::external_identity_matches(
            Some(expected_service_identity),
            &verified_socket,
        );
        ensure!(
            identity_ok,
            "本机端口上的运行程序已变更，请在控制台重新启用"
        );

        let explicitly_confirmed = crate::net_util::external_identity_matches(
            ext.local_confirmed_identity.as_deref(),
            &verified_socket,
        );
        ensure!(
            is_known_local_strata || explicitly_confirmed,
            "尚未确认该本机服务，请在控制台「模型配置 → 本机引擎」重新启用"
        );

        // RFC §2.1(6): Request-Monitor prompt retention check.
        match log_policy {
            LogRetentionPolicy::Disabled => {}
            LogRetentionPolicy::Enabled => {
                bail!("检测到该服务已开启请求正文监控，实时翻译已暂停");
            }
            LogRetentionPolicy::Unknown => {
                let trusted = is_known_local_strata
                    || crate::net_util::external_identity_matches(
                        ext.trusted_unknown_log_policy_identity.as_deref(),
                        &verified_socket,
                    );
                ensure!(trusted, "该本机服务的请求记录策略未知，请在控制台确认启用");
            }
        }

        // RFC §2.1(5): never attach an API key bound to a different origin.
        let api_key = match (&ext.api_key, ext.api_key_origin.as_deref()) {
            (Some(key), Some(origin)) if origin == verified_socket.origin => Some(key.clone()),
            _ => None,
        };

        Ok(Self {
            kind: LocalTargetKind::External,
            is_strata: is_known_local_strata,
            base_url: verified_socket.base_url.clone(),
            origin: verified_socket.origin.clone(),
            service_identity: verified_socket.service_identity.clone(),
            model: model.to_owned(),
            api_key,
            ctx_size: None,
            routing_revision: config.routing_revision,
            log_policy,
            verified_socket,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn service_identity(&self) -> &str {
        &self.service_identity
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn ctx_size(&self) -> Option<u32> {
        self.ctx_size
    }

    pub fn routing_revision(&self) -> u64 {
        self.routing_revision
    }

    pub fn log_policy(&self) -> LogRetentionPolicy {
        self.log_policy
    }

    pub fn is_builtin(&self) -> bool {
        matches!(self.kind, LocalTargetKind::Builtin { .. })
    }

    pub fn is_external(&self) -> bool {
        matches!(self.kind, LocalTargetKind::External)
    }

    pub fn is_strata(&self) -> bool {
        self.is_strata
    }

    pub fn builtin_preset(&self) -> Option<BuiltinPreset> {
        match self.kind {
            LocalTargetKind::Builtin { preset } => Some(preset),
            LocalTargetKind::External => None,
        }
    }

    pub fn is_still_valid(&self) -> Result<()> {
        self.verified_socket.is_still_valid()
    }

    pub(crate) fn verified_socket_addr(&self) -> SocketAddr {
        self.verified_socket.socket_addr
    }

    pub fn agent(&self, timeout: Duration) -> Result<Agent> {
        self.verified_socket.agent(timeout)
    }
}

/// Capability token proving a target is either one of the built-in official HTTPS cloud
/// translation providers (Volcengine Doubao, DeepSeek, Zhipu GLM) or the user-configured
/// `+ 自定义` translation endpoint.
///
/// Built-in providers use compiled-in official HTTPS hostnames authenticated by TLS certificates
/// (compatible with system HTTPS proxies and TUN/Fake-IP resolvers such as `198.18.0.0/15`).
/// The `Custom` provider accepts HTTP or HTTPS endpoints with optional origin-bound API key.
#[derive(Clone)]
pub struct VerifiedCloudTranslateTarget {
    provider: TranslateCloudProvider,
    base_url: String,
    origin: String,
    model: String,
    api_key: Option<String>,
    routing_revision: u64,
    https_only: bool,
}

impl fmt::Debug for VerifiedCloudTranslateTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedCloudTranslateTarget")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("origin", &self.origin)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .field("routing_revision", &self.routing_revision)
            .field("https_only", &self.https_only)
            .finish()
    }
}

impl VerifiedCloudTranslateTarget {
    pub fn from_config(config: &GuiConfig) -> Result<Self> {
        let provider = config.translate.cloud.provider;
        if provider.is_custom() {
            let custom = &config.translate.cloud.custom;
            let raw_endpoint = custom.endpoint.trim();
            ensure!(!raw_endpoint.is_empty(), "请先填写自定义节点的地址");
            let uri = parse_base_url(raw_endpoint).map_err(|_| {
                anyhow::anyhow!(
                    "自定义节点地址须为合法的 HTTP/HTTPS URL（不含凭据、查询参数或锚点）"
                )
            })?;
            let model = custom.model.trim();
            ensure!(!model.is_empty(), "请先填写自定义节点的模型名称");
            let base_url = canonical_base_url(raw_endpoint)?;
            let origin = normalize_origin(raw_endpoint)?;
            let https_only = uri
                .scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https"));
            let api_key = match (custom.api_key.as_deref(), custom.api_key_origin.as_deref()) {
                (Some(k), Some(bound)) if bound == origin => {
                    let stripped = k.strip_prefix("Bearer ").unwrap_or(k).trim();
                    (!stripped.is_empty()).then(|| stripped.to_owned())
                }
                _ => None,
            };
            return Ok(Self {
                provider,
                base_url,
                origin,
                model: model.to_owned(),
                api_key,
                routing_revision: config.routing_revision,
                https_only,
            });
        }
        let slot = config
            .translate
            .cloud
            .builtin_slot(provider)
            .expect("non-custom provider has builtin slot");
        let raw_key = slot
            .api_key
            .as_deref()
            .map(str::trim)
            .map(|k| k.strip_prefix("Bearer ").unwrap_or(k).trim())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("请先为「{}」填写或复用 API 密钥", provider.display_name())
            })?;
        let model = provider
            .fixed_model()
            .ok_or_else(|| anyhow::anyhow!("内置链路缺少固定模型定义"))?
            .to_owned();
        let uri = parse_base_url(provider.base_url())?;
        ensure!(
            uri.scheme_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("https")),
            "云端翻译链路必须使用 HTTPS"
        );
        let base_url = canonical_base_url(provider.base_url())?;
        let origin = normalize_origin(provider.base_url())?;
        ensure!(
            Some(origin.as_str()) == provider.official_origin(),
            "云端翻译服务来源与内置官方域名不匹配"
        );
        Ok(Self {
            provider,
            base_url,
            origin,
            model,
            api_key: Some(raw_key.to_owned()),
            routing_revision: config.routing_revision,
            https_only: true,
        })
    }

    #[cfg(test)]
    pub fn from_test_loopback(
        provider: TranslateCloudProvider,
        base_url: &str,
        model: &str,
        api_key: Option<&str>,
        routing_revision: u64,
    ) -> Result<Self> {
        let uri = parse_base_url(base_url)?;
        let host = uri
            .host()
            .ok_or_else(|| anyhow::anyhow!("missing host"))?
            .trim_matches(['[', ']'])
            .to_owned();
        ensure!(
            is_loopback_host(&host),
            "test cloud target must be loopback"
        );
        let origin = normalize_origin(base_url)?;
        let canonical = canonical_base_url(base_url)?;
        Ok(Self {
            provider,
            base_url: canonical,
            origin,
            model: model.trim().to_owned(),
            api_key: api_key
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_owned),
            routing_revision,
            https_only: false,
        })
    }

    pub fn provider(&self) -> TranslateCloudProvider {
        self.provider
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn service_identity(&self) -> String {
        format!("cloud:{}|{}", self.provider.id(), self.origin)
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn routing_revision(&self) -> u64 {
        self.routing_revision
    }

    pub fn is_still_valid(&self) -> Result<()> {
        ensure!(
            !self.base_url.is_empty() && !self.model.is_empty(),
            "cloud translation target is incomplete"
        );
        ensure!(
            self.provider.is_custom() || self.api_key.is_some(),
            "cloud translation API key missing"
        );
        Ok(())
    }

    pub fn agent(&self, timeout: Duration) -> Result<Agent> {
        let uri = parse_base_url(&self.base_url)?;
        let proxy = cloud_https_proxy(&uri)?;
        let config = Agent::config_builder()
            .https_only(self.https_only)
            .proxy(proxy)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(timeout))
            .build();
        Ok(Agent::new_with_config(config))
    }
}

fn cloud_https_proxy(uri: &ureq::http::Uri) -> Result<Option<ureq::Proxy>> {
    if uri.host().is_some_and(is_loopback_host)
        || ureq::Proxy::try_from_env().is_some_and(|proxy| proxy.is_no_proxy(uri))
    {
        return Ok(None);
    }
    let https = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"));
    let key = if https { "HTTPS_PROXY" } else { "HTTP_PROXY" };
    let proxy = [key, "ALL_PROXY"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| {
            let (http_proxy, https_proxy) = parse_windows_proxy_server(&windows_proxy_server()?);
            if https { https_proxy } else { http_proxy }
        });
    let proxy = proxy
        .map(|value| ureq::Proxy::new(value.trim()))
        .transpose()
        .map_err(|_| anyhow::anyhow!("云端翻译代理地址无效"))?;
    if let Some(proxy) = &proxy {
        ensure!(
            matches!(
                proxy.protocol(),
                ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https
            ),
            "云端翻译代理仅支持 HTTP(S)"
        );
    }
    Ok(proxy)
}

/// Unified verified target for live translation (either local model or built-in cloud provider).
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum VerifiedTranslationTarget {
    Local(VerifiedLocalTarget),
    Cloud(VerifiedCloudTranslateTarget),
}

impl VerifiedTranslationTarget {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    pub fn is_cloud(&self) -> bool {
        matches!(self, Self::Cloud(_))
    }

    pub fn is_builtin(&self) -> bool {
        matches!(self, Self::Local(t) if t.is_builtin())
    }

    pub fn is_external(&self) -> bool {
        matches!(self, Self::Local(t) if t.is_external())
    }

    pub fn is_strata(&self) -> bool {
        matches!(self, Self::Local(t) if t.is_strata())
    }

    pub fn cloud_provider(&self) -> Option<TranslateCloudProvider> {
        match self {
            Self::Cloud(t) => Some(t.provider()),
            Self::Local(_) => None,
        }
    }

    pub fn base_url(&self) -> &str {
        match self {
            Self::Local(t) => t.base_url(),
            Self::Cloud(t) => t.base_url(),
        }
    }

    pub fn origin(&self) -> &str {
        match self {
            Self::Local(t) => t.origin(),
            Self::Cloud(t) => t.origin(),
        }
    }

    pub fn service_identity(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Local(t) => std::borrow::Cow::Borrowed(t.service_identity()),
            Self::Cloud(t) => std::borrow::Cow::Owned(t.service_identity()),
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::Local(t) => t.model(),
            Self::Cloud(t) => t.model(),
        }
    }

    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::Local(t) => t.api_key(),
            Self::Cloud(t) => t.api_key(),
        }
    }

    pub fn routing_revision(&self) -> u64 {
        match self {
            Self::Local(t) => t.routing_revision(),
            Self::Cloud(t) => t.routing_revision(),
        }
    }

    pub fn is_still_valid(&self) -> Result<()> {
        match self {
            Self::Local(t) => t.is_still_valid(),
            Self::Cloud(t) => t.is_still_valid(),
        }
    }

    pub fn agent(&self, timeout: Duration) -> Result<Agent> {
        match self {
            Self::Local(t) => t.agent(timeout),
            Self::Cloud(t) => t.agent(timeout),
        }
    }
}

/// Which local target is configured for translation (before live socket verification).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalTargetSelection {
    Builtin {
        preset: BuiltinPreset,
    },
    External {
        base_url: String,
        model: String,
        expected_identity: Option<String>,
    },
}

/// Determines the configured local target for translation without ever falling back to remote API (RFC §2).
pub fn resolve_active_local_selection(config: &GuiConfig) -> Result<Option<LocalTargetSelection>> {
    match config.mode {
        BackendMode::BuiltinLocal => Ok(Some(LocalTargetSelection::Builtin {
            preset: config.builtin.preset,
        })),
        BackendMode::ExternalLocal => {
            if config.external_local.base_url.trim().is_empty()
                || config.external_local.model.trim().is_empty()
            {
                return Ok(None);
            }
            Ok(Some(LocalTargetSelection::External {
                base_url: config.external_local.base_url.clone(),
                model: config.external_local.model.clone(),
                expected_identity: config.external_local.local_confirmed_identity.clone(),
            }))
        }
        BackendMode::RemoteApi => match &config.last_local_target {
            Some(LastLocalTarget::Builtin { preset }) => {
                Ok(Some(LocalTargetSelection::Builtin { preset: *preset }))
            }
            Some(LastLocalTarget::External {
                base_url,
                model,
                service_identity,
            }) => Ok(Some(LocalTargetSelection::External {
                base_url: base_url.clone(),
                model: model.clone(),
                expected_identity: Some(service_identity.clone()),
            })),
            None => Ok(None),
        },
    }
}

/// Resolved target for a compilation/review job (RFC §2, §7.3, §8.3).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompilationTarget {
    BuiltinLocal {
        preset: BuiltinPreset,
        base_url: String,
        service_identity: String,
        model: String,
        ctx_size: u32,
        routing_revision: u64,
    },
    ExternalLocal {
        base_url: String,
        origin: String,
        service_identity: String,
        model: String,
        api_key_origin: Option<String>,
        routing_revision: u64,
    },
    RemoteApi {
        endpoint: String,
        origin: String,
        model: String,
        api_key_origin: Option<String>,
        routing_revision: u64,
    },
    OfflineMock,
}

impl CompilationTarget {
    pub fn target_kind(&self) -> &'static str {
        match self {
            Self::BuiltinLocal { .. } => "builtin_local",
            Self::ExternalLocal { .. } => "external_local",
            Self::RemoteApi { .. } => "remote_api",
            Self::OfflineMock => "offline_mock",
        }
    }

    pub fn service_identity(&self) -> &str {
        match self {
            Self::BuiltinLocal {
                service_identity, ..
            }
            | Self::ExternalLocal {
                service_identity, ..
            } => service_identity,
            Self::RemoteApi { origin, .. } => origin,
            Self::OfflineMock => "offline_mock",
        }
    }

    pub fn model_id(&self) -> &str {
        match self {
            Self::BuiltinLocal { model, .. }
            | Self::ExternalLocal { model, .. }
            | Self::RemoteApi { model, .. } => model,
            Self::OfflineMock => "offline_mock",
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::RemoteApi { .. })
    }
}

/// Resolves the compilation target according to execution source, config mode, and daily review policy.
/// Remote targets are verified with `verify_public_https_endpoint` before returning.
pub fn resolve_compilation_target(
    config: &GuiConfig,
    source: ExecutionSource,
    override_offline_mock: bool,
    builtin_lease: Option<(&str, &str, &str, u32)>,
) -> Result<CompilationTarget> {
    if override_offline_mock {
        return Ok(CompilationTarget::OfflineMock);
    }

    let effective_mode = match source {
        ExecutionSource::ScheduledDaily => match config.daily_review.target {
            DailyReviewTarget::FollowMain => config.mode,
            DailyReviewTarget::Builtin { preset } => {
                let (base_url, service_identity, model, ctx_size) =
                    builtin_lease.ok_or_else(|| {
                        anyhow::anyhow!(
                            "built-in runtime lease required for scheduled daily review"
                        )
                    })?;
                return Ok(CompilationTarget::BuiltinLocal {
                    preset,
                    base_url: base_url.to_owned(),
                    service_identity: service_identity.to_owned(),
                    model: model.to_owned(),
                    ctx_size,
                    routing_revision: config.routing_revision,
                });
            }
            DailyReviewTarget::ExternalLocal => BackendMode::ExternalLocal,
            DailyReviewTarget::RemoteApi => BackendMode::RemoteApi,
        },
        ExecutionSource::ManualGui | ExecutionSource::Cli | ExecutionSource::Mcp => config.mode,
    };

    match effective_mode {
        BackendMode::BuiltinLocal => {
            let (base_url, service_identity, model, ctx_size) = builtin_lease.ok_or_else(|| {
                anyhow::anyhow!("built-in runtime lease required for compilation")
            })?;
            Ok(CompilationTarget::BuiltinLocal {
                preset: config.builtin.preset,
                base_url: base_url.to_owned(),
                service_identity: service_identity.to_owned(),
                model: model.to_owned(),
                ctx_size,
                routing_revision: config.routing_revision,
            })
        }
        BackendMode::ExternalLocal => {
            let verified = verify_local_service_endpoint(&config.external_local.base_url)?;
            ensure!(
                !config.external_local.model.trim().is_empty(),
                "external local model is required"
            );
            Ok(CompilationTarget::ExternalLocal {
                base_url: verified.base_url,
                origin: verified.origin,
                service_identity: verified.service_identity,
                model: config.external_local.model.trim().to_owned(),
                api_key_origin: config.external_local.api_key_origin.clone(),
                routing_revision: config.routing_revision,
            })
        }
        BackendMode::RemoteApi => {
            let verified = verify_public_https_endpoint(&config.remote_api.endpoint)?;
            ensure!(
                !config.remote_api.model.trim().is_empty(),
                "remote API model is required"
            );
            Ok(CompilationTarget::RemoteApi {
                endpoint: verified.base_url,
                origin: verified.origin,
                model: config.remote_api.model.trim().to_owned(),
                api_key_origin: config.remote_api.api_key_origin.clone(),
                routing_revision: config.routing_revision,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigUpdate, ExternalLocalUpdate, RemoteApiUpdate};
    use std::net::TcpListener;

    #[test]
    fn remote_mode_never_routes_translation_to_remote() -> Result<()> {
        let cfg = GuiConfig::default().updated(ConfigUpdate {
            mode: Some(BackendMode::RemoteApi),
            remote_api: Some(RemoteApiUpdate {
                endpoint: Some("https://93.184.216.34/v1".into()),
                model: Some("remote-m".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        // No last_local_target => translation has NO target (paused), never remote!
        assert_eq!(resolve_active_local_selection(&cfg)?, None);

        let with_last = cfg.updated(ConfigUpdate {
            last_local_target: Some(LastLocalTarget::Builtin {
                preset: BuiltinPreset::Qwen35_9B,
            }),
            ..Default::default()
        })?;
        assert_eq!(
            resolve_active_local_selection(&with_last)?,
            Some(LocalTargetSelection::Builtin {
                preset: BuiltinPreset::Qwen35_9B
            })
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn verified_local_target_enforces_confirmation_and_log_policy() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}/v1");
        let sock = verify_local_service_endpoint(&url)?;
        let sid = sock.service_identity.clone();

        let base_cfg = GuiConfig::default().updated(ConfigUpdate {
            mode: Some(BackendMode::ExternalLocal),
            external_local: Some(ExternalLocalUpdate {
                base_url: Some(url.clone()),
                model: Some("strata-9b".into()),
                api_key: Some("sk-local-secret".into()),
                ..Default::default()
            }),
            ..Default::default()
        })?;

        // 1. Unconfirmed non-Strata service MUST be rejected.
        assert!(
            VerifiedLocalTarget::from_verified_external(
                &base_cfg,
                sock.clone(),
                &sid,
                false,
                LogRetentionPolicy::Disabled,
            )
            .is_err()
        );

        // 2. Request-Monitor Enabled MUST ALWAYS be rejected (even for known Strata).
        assert!(
            VerifiedLocalTarget::from_verified_external(
                &base_cfg,
                sock.clone(),
                &sid,
                true,
                LogRetentionPolicy::Enabled,
            )
            .is_err()
        );

        // 3. Unknown log policy on an unrecognized non-Strata service without explicit trust MUST be rejected.
        assert!(
            VerifiedLocalTarget::from_verified_external(
                &base_cfg,
                sock.clone(),
                &sid,
                false,
                LogRetentionPolicy::Unknown,
            )
            .is_err()
        );

        // 3b. Known local Strata with Unknown log policy (Request Monitor off by default) succeeds.
        assert!(
            VerifiedLocalTarget::from_verified_external(
                &base_cfg,
                sock.clone(),
                &sid,
                true,
                LogRetentionPolicy::Unknown,
            )
            .is_ok()
        );

        // 4. Known local Strata with Disabled log policy succeeds & redacts Debug output!
        let target = VerifiedLocalTarget::from_verified_external(
            &base_cfg,
            sock.clone(),
            &sid,
            true,
            LogRetentionPolicy::Disabled,
        )?;
        assert!(target.is_external());
        assert_eq!(target.model(), "strata-9b");
        assert_eq!(target.api_key(), Some("sk-local-secret"));
        assert!(!format!("{target:?}").contains("sk-local-secret"));

        // 5. Unknown log policy succeeds ONLY after explicit identity-scoped trust.
        let trusted_cfg = base_cfg.updated(ConfigUpdate {
            external_local: Some(ExternalLocalUpdate {
                trusted_unknown_log_policy_identity: Some(sid.clone()),
                ..Default::default()
            }),
            ..Default::default()
        })?;
        assert!(
            VerifiedLocalTarget::from_verified_external(
                &trusted_cfg,
                sock.clone(),
                &sid,
                true,
                LogRetentionPolicy::Unknown,
            )
            .is_ok()
        );

        // 6. Identity mismatch (port reuse) MUST be rejected.
        assert!(
            VerifiedLocalTarget::from_verified_external(
                &trusted_cfg,
                sock,
                "different-identity",
                true,
                LogRetentionPolicy::Disabled,
            )
            .is_err()
        );

        // 7. Built-in lease works on loopback and redacts token in Debug.
        let builtin = VerifiedLocalTarget::from_builtin_lease(
            BuiltinPreset::Qwen35_9B,
            &url,
            "qwen3.5-9b",
            "builtin-gen-1",
            "ephemeral-32byte-token",
            32_768,
            3,
        )?;
        assert!(builtin.is_builtin());
        assert_eq!(builtin.ctx_size(), Some(32_768));
        assert!(!format!("{builtin:?}").contains("ephemeral-32byte-token"));
        Ok(())
    }
}
