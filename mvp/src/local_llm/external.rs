//! On-demand external local `/v1` service discovery, Strata detection,
//! Request Monitor privacy policy checks, live capacity probing, 20-second
//! display cache, and user-authorized idle-verified `POST /v1/unload`
//! (RFC-001 §2.1, §2.2, §4.2, §5.2).
//!
//! Security invariants:
//! - NO LAN scanning: only checks saved URL (if loopback or owned NIC) +
//!   localhost listeners on ports 8080, 8000, 1234.
//! - NO API keys or user drafts are ever sent during discovery probes; HTTP 401
//!   is reported as `AuthRequired`.
//! - NEVER reads Strata's request history / monitor logs endpoint.
//! - 20-second display cache is strictly for UI display and NEVER used for
//!   unload or busy gating.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use ureq::Agent;

pub const DISCOVERY_PORTS: &[u16] = &[8080, 8000, 1234];
pub const DISPLAY_CACHE_TTL: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceReachability {
    Reachable,
    ModelLoaded,
    LoadOnDemand,
    AuthRequired,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestLogPolicy {
    Disabled,
    Enabled,
    Unknown,
}

impl RequestLogPolicy {
    /// Returns true if translation drafts must NOT be submitted automatically.
    pub fn blocks_auto_translation(self, user_trusted_unknown: bool) -> bool {
        match self {
            Self::Enabled => true,
            Self::Unknown => !user_trusted_unknown,
            Self::Disabled => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityDecision {
    Available,
    Busy,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub context_length: Option<u32>,
    pub loaded: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCapacity {
    pub active_requests: Option<u64>,
    pub prefilling_requests: Option<u64>,
    pub queued_requests: Option<u64>,
    pub total_slots: Option<u64>,
    pub free_slots: Option<u64>,
    pub loaded_models: Vec<String>,
    pub supports_busy_reject_unload: bool,
    pub known: bool,
}

impl LiveCapacity {
    pub fn unknown() -> Self {
        Self {
            active_requests: None,
            prefilling_requests: None,
            queued_requests: None,
            total_slots: None,
            free_slots: None,
            loaded_models: Vec::new(),
            supports_busy_reject_unload: false,
            known: false,
        }
    }

    /// Strict idle check for Strata `POST /v1/unload` (RFC-001 §4.2):
    /// a single free slot does NOT prove the service is idle! Every running,
    /// prefilling, and queued request across all clients must be known zero.
    pub fn is_definitely_idle(&self) -> bool {
        self.known
            && self.active_requests == Some(0)
            && self.prefilling_requests.unwrap_or(0) == 0
            && self.queued_requests.unwrap_or(0) == 0
    }

    /// Capacity decision for starting a local translation request (RFC-001 §5.2).
    pub fn can_accept_translation(&self) -> CapacityDecision {
        if !self.known {
            return CapacityDecision::Unknown;
        }
        if let Some(free) = self.free_slots {
            if free > 0 && self.queued_requests.unwrap_or(0) == 0 {
                return CapacityDecision::Available;
            }
            return CapacityDecision::Busy;
        }
        if let (Some(total), Some(active)) = (self.total_slots, self.active_requests) {
            if active < total && self.queued_requests.unwrap_or(0) == 0 {
                return CapacityDecision::Available;
            }
            return CapacityDecision::Busy;
        }
        if self.active_requests == Some(0) && self.queued_requests.unwrap_or(0) == 0 {
            CapacityDecision::Available
        } else {
            CapacityDecision::Busy
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrataStatus {
    pub is_strata: bool,
    pub version: Option<String>,
    pub instance_identity: Option<String>,
    pub request_log_policy: RequestLogPolicy,
    pub capacity: LiveCapacity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredService {
    pub base_url: String,
    pub reachability: ServiceReachability,
    pub is_strata: bool,
    pub strata_version: Option<String>,
    pub instance_identity: Option<String>,
    pub request_log_policy: RequestLogPolicy,
    pub models: Vec<DiscoveredModel>,
    pub capacity: LiveCapacity,
    pub source: String,
    #[serde(default)]
    pub auth_required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalListener {
    pub ip: IpAddr,
    pub port: u16,
    pub pid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrataUnloadRequest {
    pub base_url: String,
    pub model_id: String,
    pub api_key: Option<String>,
    pub expected_identity: Option<String>,
    pub user_authorized: bool,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnloadOutcome {
    Unloaded,
    AbortedNotAuthorized,
    AbortedNotLocal,
    AbortedIdentityMismatch,
    AbortedNotSupported,
    AbortedBusy,
    AbortedUnknownStatus,
    AuthFailed,
    Timeout,
    Failed(String),
}

/// 20-second display-only status cache keyed by `(origin, routing_revision)`.
/// NEVER use this cache for unload authorization or busy checks!
pub struct DisplayStatusCache {
    ttl: Duration,
    entries: Mutex<HashMap<(String, u64), (Instant, DiscoveredService)>>,
}

impl Default for DisplayStatusCache {
    fn default() -> Self {
        Self::new(DISPLAY_CACHE_TTL)
    }
}

impl DisplayStatusCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, origin: &str, routing_revision: u64) -> Option<DiscoveredService> {
        let key = (normalize_origin(origin), routing_revision);
        let guard = self.entries.lock().unwrap();
        let (ts, svc) = guard.get(&key)?;
        (ts.elapsed() < self.ttl).then(|| svc.clone())
    }

    pub fn put(&self, origin: &str, routing_revision: u64, svc: DiscoveredService) {
        let key = (normalize_origin(origin), routing_revision);
        self.entries
            .lock()
            .unwrap()
            .insert(key, (Instant::now(), svc));
    }

    pub fn invalidate_all(&self) {
        self.entries.lock().unwrap().clear();
    }

    pub fn invalidate_origin(&self, origin: &str) {
        let norm = normalize_origin(origin);
        self.entries.lock().unwrap().retain(|(o, _), _| o != &norm);
    }
}

fn normalize_origin(url: &str) -> String {
    strip_v1_root(url).to_ascii_lowercase()
}

fn strip_v1_root(url: &str) -> &str {
    let clean = url.trim().trim_end_matches('/');
    clean.strip_suffix("/v1").unwrap_or(clean)
}

#[derive(Default)]
struct HealthMetadata {
    is_strata: bool,
    model: Option<String>,
    max_context: Option<u32>,
    loaded: Option<bool>,
    api_key_enabled: Option<bool>,
}

impl HealthMetadata {
    fn looks_like_llm(&self) -> bool {
        self.is_strata
            || self.model.is_some()
            || self.max_context.is_some()
            || self.loaded.is_some()
    }
}

fn extract_context_length(json: &serde_json::Value) -> Option<u32> {
    let direct_keys = [
        "context_length",
        "max_context_length",
        "loaded_context_length",
        "max_model_len",
        "max_context",
        "n_ctx",
        "ctx_size",
        "max_positions",
        "contextMax",
    ];
    for key in direct_keys {
        if let Some(val) = json
            .get(key)
            .and_then(|v| v.as_u64())
            .filter(|&v| v > 0)
            .and_then(|v| u32::try_from(v).ok())
        {
            return Some(val);
        }
    }
    let pointers = [
        "/meta/n_ctx",
        "/meta/n_ctx_train",
        "/default_generation_settings/n_ctx",
        "/model_info/context_length",
        "/limits/max_context",
        "/config/max_context",
        "/config/n_ctx",
        "/model/max_context",
        "/model/context_length",
    ];
    for ptr in pointers {
        if let Some(val) = json
            .pointer(ptr)
            .and_then(|v| v.as_u64())
            .filter(|&v| v > 0)
            .and_then(|v| u32::try_from(v).ok())
        {
            return Some(val);
        }
    }
    None
}

fn probe_health_metadata(agent: &Agent, root_url: &str) -> Option<HealthMetadata> {
    let health_url = format!("{root_url}/health");
    let mut resp = agent.get(&health_url).call().ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let json: serde_json::Value = resp.body_mut().read_json().ok()?;
    let service = json
        .get("service")
        .or_else(|| json.get("server"))
        .or_else(|| json.get("engine"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_strata = service.contains("strata");
    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let max_context = extract_context_length(&json);
    let loaded = json.get("loaded").and_then(|v| v.as_bool());
    let api_key_enabled = json.get("api_key").and_then(|v| v.as_bool());
    Some(HealthMetadata {
        is_strata,
        model,
        max_context,
        loaded,
        api_key_enabled,
    })
}

fn local_no_proxy_agent(timeout: Duration) -> Agent {
    let cfg = Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build();
    Agent::new_with_config(cfg)
}

/// Returns true iff `base_url` resolves to a loopback IP or an IP address
/// currently assigned to a network interface owned by this machine.
pub fn is_owned_local_url(base_url: &str) -> bool {
    let Ok(uri) = base_url.trim().parse::<ureq::http::Uri>() else {
        return false;
    };
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return false;
    }
    let Some(host) = uri.host() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() else {
        return false;
    };
    if ip.is_loopback() {
        return true;
    }
    crate::net_util::local_nic_ips_cached()
        .map(|ips| ips.contains(&ip))
        .unwrap_or(false)
}

/// On-demand discovery ONLY checks `saved_url` (if loopback/owned NIC) and
/// local listeners on ports 8080, 8000, 1234.
/// Never scans the LAN and never sends API keys or user text!
pub fn discover_candidates(saved_url: Option<&str>, timeout: Duration) -> Vec<DiscoveredService> {
    let mut targets: Vec<(String, &'static str)> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut push_target = |url: String, source: &'static str| {
        let key = normalize_origin(&url);
        if seen.insert(key) {
            targets.push((url, source));
        }
    };

    if let Some(saved) = saved_url.map(str::trim).filter(|s| !s.is_empty())
        && is_owned_local_url(saved)
    {
        push_target(saved.trim_end_matches('/').to_owned(), "saved");
    }

    for &port in DISCOVERY_PORTS {
        push_target(format!("http://127.0.0.1:{port}"), "well_known_port");
    }

    // Also include active listeners bound on owned local IPs for those exact ports.
    let owned_ips = crate::net_util::local_nic_ips_cached().unwrap_or_default();
    for listener in list_tcp_listeners() {
        if DISCOVERY_PORTS.contains(&listener.port)
            && (listener.ip.is_loopback() || owned_ips.contains(&listener.ip))
            && !listener.ip.is_unspecified()
        {
            let host = match listener.ip {
                IpAddr::V4(v4) => v4.to_string(),
                IpAddr::V6(v6) => format!("[{v6}]"),
            };
            push_target(format!("http://{host}:{}", listener.port), "local_listener");
        }
    }

    let mut results = Vec::new();
    for (url, source) in targets {
        if let Some(svc) = probe_service_unauthenticated(&url, source, timeout) {
            results.push(svc);
        }
    }
    sort_discovered_candidates(&mut results);
    results
}

fn sort_discovered_candidates(results: &mut [DiscoveredService]) {
    results.sort_by_key(|svc| {
        let not_saved = svc.source != "saved";
        let not_strata = !svc.is_strata;
        let reach_rank: u8 = match svc.reachability {
            ServiceReachability::ModelLoaded => 0,
            ServiceReachability::AuthRequired if !svc.models.is_empty() => 1,
            ServiceReachability::LoadOnDemand => 2,
            ServiceReachability::AuthRequired => 3,
            ServiceReachability::Reachable => 4,
            ServiceReachability::Offline => 5,
        };
        (not_saved, not_strata, reach_rank)
    });
}

/// Probes a single local `/v1` service WITHOUT sending any API key or user text.
/// Returns `None` if unreachable/offline; returns `AuthRequired` on HTTP 401.
pub fn probe_service_unauthenticated(
    base_url: &str,
    source: &str,
    timeout: Duration,
) -> Option<DiscoveredService> {
    probe_service_with_key(base_url, None, source, timeout)
}

/// Probes a single local `/v1` service, optionally attaching an already origin-bound API key
/// (or user-supplied key during explicit connection testing/saving) to `/v1/models` and
/// `/v1/status`. Also reads unauthenticated `GET {root}/health` so Strata instances with
/// auth enabled still expose `service: "strata"`, `model`, `max_context`, and `loaded`.
pub fn probe_service_with_key(
    base_url: &str,
    api_key: Option<&str>,
    source: &str,
    timeout: Duration,
) -> Option<DiscoveredService> {
    if !is_owned_local_url(base_url) {
        return None;
    }
    let root = strip_v1_root(base_url);
    let agent = local_no_proxy_agent(timeout);
    let health = probe_health_metadata(&agent, root);
    let key = api_key.map(str::trim).filter(|k| !k.is_empty());

    let models_url = format!("{root}/v1/models");
    let mut models_req = agent.get(&models_url);
    if let Some(k) = key {
        models_req = models_req.header("Authorization", &format!("Bearer {k}"));
    }
    let models_resp = models_req.call().ok();
    let Some(mut resp) = models_resp else {
        let h = health.filter(HealthMetadata::looks_like_llm)?;
        let mut models = Vec::new();
        if let Some(model_id) = h.model {
            models.push(DiscoveredModel {
                id: model_id,
                context_length: h.max_context,
                loaded: h.loaded,
            });
        }
        let needs_auth = h.api_key_enabled.unwrap_or(false);
        return Some(DiscoveredService {
            base_url: root.to_owned(),
            reachability: if needs_auth {
                ServiceReachability::AuthRequired
            } else if h.loaded == Some(true) {
                ServiceReachability::ModelLoaded
            } else {
                ServiceReachability::Reachable
            },
            is_strata: h.is_strata,
            strata_version: None,
            instance_identity: None,
            request_log_policy: RequestLogPolicy::Unknown,
            models,
            capacity: LiveCapacity::unknown(),
            source: source.to_owned(),
            auth_required: needs_auth,
        });
    };
    let status = resp.status().as_u16();

    if status == 401 || status == 403 {
        let strata = fetch_live_strata_status(root, key, timeout).ok().flatten();
        let mut models = Vec::new();
        if let Some(ref h) = health
            && let Some(model_id) = h.model.clone()
        {
            models.push(DiscoveredModel {
                id: model_id,
                context_length: h.max_context,
                loaded: h.loaded,
            });
        }
        return Some(DiscoveredService {
            base_url: root.to_owned(),
            reachability: ServiceReachability::AuthRequired,
            is_strata: strata.as_ref().is_some_and(|s| s.is_strata)
                || health.as_ref().is_some_and(|h| h.is_strata),
            strata_version: strata.as_ref().and_then(|s| s.version.clone()),
            instance_identity: strata.as_ref().and_then(|s| s.instance_identity.clone()),
            request_log_policy: strata
                .as_ref()
                .map_or(RequestLogPolicy::Unknown, |s| s.request_log_policy),
            models,
            capacity: strata.map_or_else(LiveCapacity::unknown, |s| s.capacity),
            source: source.to_owned(),
            auth_required: true,
        });
    }

    if status != 200 {
        if let Some(h) = health.filter(HealthMetadata::looks_like_llm) {
            let mut models = Vec::new();
            if let Some(model_id) = h.model {
                models.push(DiscoveredModel {
                    id: model_id,
                    context_length: h.max_context,
                    loaded: h.loaded,
                });
            }
            let needs_auth = h.api_key_enabled.unwrap_or(false) && key.is_none();
            return Some(DiscoveredService {
                base_url: root.to_owned(),
                reachability: if needs_auth {
                    ServiceReachability::AuthRequired
                } else if h.loaded == Some(true) {
                    ServiceReachability::ModelLoaded
                } else {
                    ServiceReachability::Reachable
                },
                is_strata: h.is_strata,
                strata_version: None,
                instance_identity: None,
                request_log_policy: RequestLogPolicy::Unknown,
                models,
                capacity: LiveCapacity::unknown(),
                source: source.to_owned(),
                auth_required: needs_auth,
            });
        }
        return None;
    }

    let body: serde_json::Value = resp.body_mut().read_json().ok()?;
    let mut models = parse_models_list(&body);
    let strata = fetch_live_strata_status(root, key, timeout).ok().flatten();
    let mut fallback_ctx = health
        .as_ref()
        .and_then(|h| h.max_context)
        .or_else(|| strata.as_ref().and_then(|s| s.max_context));
    if fallback_ctx.is_none()
        && !strata.as_ref().is_some_and(|s| s.is_strata)
        && models.iter().all(|m| m.context_length.is_none())
    {
        fallback_ctx = probe_props_context_length(&agent, root, key);
    }

    if models.is_empty()
        && let Some(ref h) = health
        && let Some(model_id) = h.model.clone()
    {
        models.push(DiscoveredModel {
            id: model_id,
            context_length: fallback_ctx,
            loaded: h.loaded,
        });
    } else {
        if let Some(ref h) = health
            && let Some(h_model) = h.model.as_deref()
            && let Some(existing) = models
                .iter_mut()
                .find(|m| m.id == h_model || m.id.eq_ignore_ascii_case(h_model))
        {
            if existing.context_length.is_none() {
                existing.context_length = fallback_ctx;
            }
            if existing.loaded.is_none() {
                existing.loaded = h.loaded;
            }
        }
        if let Some(ctx) = fallback_ctx {
            if models.len() == 1 && models[0].context_length.is_none() {
                models[0].context_length = Some(ctx);
            } else {
                for m in &mut models {
                    if m.context_length.is_none() && m.loaded == Some(true) {
                        m.context_length = Some(ctx);
                    }
                }
            }
        }
    }

    let reachability = if models.iter().any(|m| m.loaded == Some(true))
        || health.as_ref().is_some_and(|h| h.loaded == Some(true))
        || strata
            .as_ref()
            .is_some_and(|s| !s.capacity.loaded_models.is_empty())
    {
        ServiceReachability::ModelLoaded
    } else if !models.is_empty() {
        ServiceReachability::LoadOnDemand
    } else {
        ServiceReachability::Reachable
    };

    Some(DiscoveredService {
        base_url: root.to_owned(),
        reachability,
        is_strata: strata.as_ref().is_some_and(|s| s.is_strata)
            || health.as_ref().is_some_and(|h| h.is_strata),
        strata_version: strata.as_ref().and_then(|s| s.version.clone()),
        instance_identity: strata.as_ref().and_then(|s| s.instance_identity.clone()),
        request_log_policy: strata
            .as_ref()
            .map_or(RequestLogPolicy::Unknown, |s| s.request_log_policy),
        models,
        capacity: strata.map_or_else(LiveCapacity::unknown, |s| s.capacity),
        source: source.to_owned(),
        auth_required: false,
    })
}

fn probe_props_context_length(agent: &Agent, root_url: &str, key: Option<&str>) -> Option<u32> {
    let props_url = format!("{root_url}/props");
    let mut req = agent.get(&props_url);
    if let Some(k) = key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {k}"));
    }
    let mut resp = req.call().ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let json: serde_json::Value = resp.body_mut().read_json().ok()?;
    extract_context_length(&json)
}

/// Resolves the best known context length for `model_id` from a discovered service.
pub fn resolve_discovered_model_context(svc: &DiscoveredService, model_id: &str) -> Option<usize> {
    let needle = model_id.trim();
    let exact = svc
        .models
        .iter()
        .find(|m| m.id == needle)
        .and_then(|m| m.context_length)
        .filter(|&n| n > 0);
    if let Some(n) = exact {
        return Some(n as usize);
    }
    let ci = svc
        .models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(needle))
        .and_then(|m| m.context_length)
        .filter(|&n| n > 0);
    if let Some(n) = ci {
        return Some(n as usize);
    }
    if svc.models.len() == 1
        && let Some(n) = svc.models[0].context_length.filter(|&n| n > 0)
    {
        return Some(n as usize);
    }
    let mut loaded_ctxs = svc
        .models
        .iter()
        .filter(|m| m.loaded == Some(true))
        .filter_map(|m| m.context_length.filter(|&n| n > 0));
    if let Some(first) = loaded_ctxs.next()
        && loaded_ctxs.next().is_none()
    {
        return Some(first as usize);
    }
    None
}

/// Lightweight live context-length probe for an external local `/v1` service.
/// Short-circuits as soon as a positive context length is discovered.
pub fn probe_external_model_context(
    base_url: &str,
    api_key: Option<&str>,
    model_id: &str,
    timeout: Duration,
) -> Option<usize> {
    if !is_owned_local_url(base_url) {
        return None;
    }
    let root = strip_v1_root(base_url);
    let agent = local_no_proxy_agent(timeout);
    let key = api_key.map(str::trim).filter(|k| !k.is_empty());

    // 1. Check `/v1/models` first (standard OpenAI endpoint; Strata v0.2.17+, vLLM, LM Studio).
    let models_url = format!("{root}/v1/models");
    let mut models_req = agent.get(&models_url);
    if let Some(k) = key {
        models_req = models_req.header("Authorization", &format!("Bearer {k}"));
    }
    if let Ok(mut resp) = models_req.call()
        && resp.status().as_u16() == 200
        && let Ok(body) = resp.body_mut().read_json::<serde_json::Value>()
    {
        let models = parse_models_list(&body);
        let probe_svc = DiscoveredService {
            base_url: root.to_owned(),
            reachability: ServiceReachability::Reachable,
            is_strata: false,
            strata_version: None,
            instance_identity: None,
            request_log_policy: RequestLogPolicy::Unknown,
            models,
            capacity: LiveCapacity::unknown(),
            source: "context_probe".into(),
            auth_required: false,
        };
        if let Some(ctx) = resolve_discovered_model_context(&probe_svc, model_id) {
            return Some(ctx);
        }
    }

    // 2. Fall back to `/health` (Strata / llama-server health metadata).
    if let Some(h) = probe_health_metadata(&agent, root)
        && let Some(ctx) = h.max_context.filter(|&n| n > 0)
    {
        return Some(ctx as usize);
    }

    // 3. Fall back to `/v1/status` (Strata status metadata).
    if let Ok(Some(strata)) = fetch_live_strata_status(root, key, timeout)
        && let Some(ctx) = strata.max_context.filter(|&n| n > 0)
    {
        return Some(ctx as usize);
    }

    // 4. Fall back to `/props` (llama-server slot `default_generation_settings.n_ctx`).
    probe_props_context_length(&agent, root, key).map(|n| n as usize)
}

fn parse_models_list(json: &serde_json::Value) -> Vec<DiscoveredModel> {
    let Some(arr) = json.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let context_length = extract_context_length(item);
            let loaded = item.get("loaded").and_then(|v| v.as_bool());
            Some(DiscoveredModel {
                id,
                context_length,
                loaded,
            })
        })
        .collect()
}

/// Fetches LIVE `/v1/status` (NEVER cached!). NEVER queries any request
/// history or monitor log endpoint.
pub fn fetch_live_strata_status(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<Option<StrataStatus>> {
    ensure!(
        is_owned_local_url(base_url),
        "拒绝向非本机地址请求 /v1/status"
    );
    let root = strip_v1_root(base_url);
    let url = format!("{root}/v1/status");
    let agent = local_no_proxy_agent(timeout);
    let mut req = agent.get(&url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    let mut resp = req.call().context("请求 /v1/status 失败")?;
    let code = resp.status().as_u16();
    if code == 404 {
        return Ok(None);
    }
    if code == 401 || code == 403 {
        bail!("auth_required");
    }
    ensure!(code == 200, "/v1/status 返回异常状态：{code}");
    let json: serde_json::Value = resp
        .body_mut()
        .read_json()
        .context("解析 /v1/status 失败")?;
    Ok(Some(parse_strata_status(&json)))
}

/// Parses Strata `/v1/status` JSON conservatively:
/// - Treats missing request-monitor policy as `RequestLogPolicy::Unknown`.
/// - Treats missing active/queued counters as `known = false` (blocks auto unload!).
pub fn parse_strata_status(json: &serde_json::Value) -> StrataStatus {
    let service_name = json
        .get("service")
        .or_else(|| json.get("server"))
        .or_else(|| json.get("engine"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_strata = service_name.contains("strata")
        || json.get("strata").is_some()
        || json.get("request_monitor").is_some()
        || json.get("supports_unload").is_some();

    let service_is_strata = json
        .get("service")
        .or_else(|| json.get("server"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.to_ascii_lowercase().contains("strata"));
    let version = json
        .get("version")
        .and_then(|v| v.as_str())
        .or_else(|| {
            service_is_strata
                .then(|| json.get("engine").and_then(|v| v.as_str()))
                .flatten()
        })
        .map(str::to_owned);
    let instance_identity = json
        .get("instance_id")
        .or_else(|| json.get("identity"))
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    // Detect Request Monitor / prompt logging policy without reading history.
    let request_log_policy = if let Some(mon) = json.get("request_monitor") {
        if let Some(enabled) = mon.as_bool() {
            if enabled {
                RequestLogPolicy::Enabled
            } else {
                RequestLogPolicy::Disabled
            }
        } else if let Some(enabled) = mon.get("enabled").and_then(|v| v.as_bool()) {
            if enabled {
                RequestLogPolicy::Enabled
            } else {
                RequestLogPolicy::Disabled
            }
        } else {
            RequestLogPolicy::Unknown
        }
    } else if let Some(enabled) = json
        .get("capabilities")
        .and_then(|c| c.get("request_monitor_enabled"))
        .and_then(|v| v.as_bool())
    {
        if enabled {
            RequestLogPolicy::Enabled
        } else {
            RequestLogPolicy::Disabled
        }
    } else {
        RequestLogPolicy::Unknown
    };

    let active_requests = json
        .get("active_requests")
        .or_else(|| json.get("running_requests"))
        .or_else(|| json.get("in_flight"))
        .or_else(|| json.pointer("/activity/in_flight"))
        .and_then(|v| v.as_u64());
    let prefilling_requests = json
        .get("prefilling_requests")
        .or_else(|| json.get("prefill_requests"))
        .and_then(|v| v.as_u64());
    let queued_requests = json
        .get("queued_requests")
        .or_else(|| json.get("queue_depth"))
        .and_then(|v| v.as_u64());

    let slots = json.get("slots");
    let total_slots = json
        .get("total_slots")
        .or_else(|| json.get("max_concurrency"))
        .or_else(|| slots.and_then(|s| s.get("total")))
        .or_else(|| json.pointer("/concurrency/serving"))
        .and_then(|v| v.as_u64());
    let free_slots = json
        .get("free_slots")
        .or_else(|| json.get("available_slots"))
        .or_else(|| slots.and_then(|s| s.get("free")))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            total_slots
                .zip(active_requests)
                .map(|(t, a)| t.saturating_sub(a))
        });

    let mut loaded_models: Vec<String> = json
        .get("loaded_models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("id").and_then(|id| id.as_str()))
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    if loaded_models.is_empty()
        && json.get("loaded").and_then(|v| v.as_bool()) == Some(true)
        && let Some(model) = json
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        loaded_models.push(model.to_owned());
    }

    let supports_busy_reject_unload = json
        .get("supports_busy_reject_unload")
        .or_else(|| {
            json.get("capabilities")
                .and_then(|c| c.get("busy_reject_unload"))
        })
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let known = active_requests.is_some();
    let max_context = extract_context_length(json);

    StrataStatus {
        is_strata,
        version,
        instance_identity,
        request_log_policy,
        capacity: LiveCapacity {
            active_requests,
            prefilling_requests,
            queued_requests,
            total_slots,
            free_slots,
            loaded_models,
            supports_busy_reject_unload,
            known,
        },
        max_context,
    }
}

/// User-authorized, live-idle-verified `POST /v1/unload` for shared Strata
/// services (RFC-001 §4.2).
///
/// Always bypasses the 20s display cache, sends `Content-Type: application/json`
/// with NO wait parameter, and aborts cleanly on 401/404/409/busy/timeout/
/// identity mismatch without retrying or forcing shutdown.
pub fn unload_strata_model(req: &StrataUnloadRequest) -> UnloadOutcome {
    if !req.user_authorized {
        return UnloadOutcome::AbortedNotAuthorized;
    }
    if !is_owned_local_url(&req.base_url) {
        return UnloadOutcome::AbortedNotLocal;
    }

    let clean_url = strip_v1_root(&req.base_url);
    let live = match fetch_live_strata_status(clean_url, req.api_key.as_deref(), req.timeout) {
        Ok(Some(s)) => s,
        Ok(None) => return UnloadOutcome::AbortedNotSupported,
        Err(e) if e.to_string().contains("auth_required") => return UnloadOutcome::AuthFailed,
        Err(_) => return UnloadOutcome::AbortedUnknownStatus,
    };

    if !live.is_strata || !live.capacity.supports_busy_reject_unload {
        return UnloadOutcome::AbortedNotSupported;
    }

    if let Some(expected) = &req.expected_identity
        && live.instance_identity.as_deref() != Some(expected.as_str())
    {
        return UnloadOutcome::AbortedIdentityMismatch;
    }

    if !live.capacity.known {
        return UnloadOutcome::AbortedUnknownStatus;
    }
    if !live.capacity.is_definitely_idle() {
        return UnloadOutcome::AbortedBusy;
    }

    // Issue authenticated POST /v1/unload (application/json, NO wait parameter!).
    let unload_url = format!("{clean_url}/v1/unload");
    let agent = local_no_proxy_agent(req.timeout);
    let mut http_req = agent
        .post(&unload_url)
        .header("Content-Type", "application/json");
    if let Some(key) = req
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        http_req = http_req.header("Authorization", &format!("Bearer {key}"));
    }
    let body = serde_json::json!({ "model": req.model_id });
    let resp = match http_req.send_json(body) {
        Ok(r) => r,
        Err(ureq::Error::Timeout(_)) => return UnloadOutcome::Timeout,
        Err(err) => return UnloadOutcome::Failed(err.to_string()),
    };

    match resp.status().as_u16() {
        200..=299 => {
            // Confirm model is no longer reported loaded in live status.
            if let Ok(Some(after)) =
                fetch_live_strata_status(clean_url, req.api_key.as_deref(), req.timeout)
                && after
                    .capacity
                    .loaded_models
                    .iter()
                    .any(|m| m == &req.model_id)
            {
                return UnloadOutcome::Failed("服务返回成功但模型仍处于已加载状态".into());
            }
            UnloadOutcome::Unloaded
        }
        401 | 403 => UnloadOutcome::AuthFailed,
        404 => UnloadOutcome::AbortedNotSupported,
        409 => UnloadOutcome::AbortedBusy,
        code => UnloadOutcome::Failed(format!("POST /v1/unload 返回 HTTP {code}")),
    }
}

/// Returns the PID owning a local TCP listener on `port`, if present.
pub fn find_listener_pid_for_port(port: u16) -> Option<u32> {
    list_tcp_listeners()
        .into_iter()
        .find(|l| l.port == port && (l.ip.is_loopback() || l.ip.is_unspecified()))
        .map(|l| l.pid)
}

#[cfg(windows)]
pub fn local_interface_ips() -> Vec<IpAddr> {
    win::local_interface_ips()
}

#[cfg(not(windows))]
pub fn local_interface_ips() -> Vec<IpAddr> {
    vec![
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
    ]
}

#[cfg(windows)]
pub fn list_tcp_listeners() -> Vec<LocalListener> {
    win::list_tcp_listeners()
}

#[cfg(not(windows))]
pub fn list_tcp_listeners() -> Vec<LocalListener> {
    Vec::new()
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use windows::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{
            GAA_FLAG_INCLUDE_PREFIX, GetAdaptersAddresses, GetExtendedTcpTable,
            IP_ADAPTER_ADDRESSES_LH, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
            TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6},
    };

    pub(super) fn local_interface_ips() -> Vec<IpAddr> {
        let mut out = vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ];
        let mut size = 16 * 1024u32;
        for _ in 0..3 {
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let rc = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC.0 as u32,
                    GAA_FLAG_INCLUDE_PREFIX,
                    None,
                    Some(buf.as_mut_ptr().cast()),
                    &mut size,
                )
            };
            if rc == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if rc != NO_ERROR.0 {
                break;
            }
            let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            while !cur.is_null() {
                let adapter = unsafe { &*cur };
                let mut ua = adapter.FirstUnicastAddress;
                while !ua.is_null() {
                    let addr = unsafe { &*ua }.Address;
                    if !addr.lpSockaddr.is_null() {
                        let family = unsafe { (*addr.lpSockaddr).sa_family };
                        if family == AF_INET {
                            let sin = unsafe { &*(addr.lpSockaddr.cast::<SOCKADDR_IN>()) };
                            let octets = unsafe { sin.sin_addr.S_un.S_addr.to_ne_bytes() };
                            let ip = IpAddr::V4(Ipv4Addr::from(octets));
                            if !out.contains(&ip) {
                                out.push(ip);
                            }
                        } else if family == AF_INET6 {
                            let sin6 = unsafe { &*(addr.lpSockaddr.cast::<SOCKADDR_IN6>()) };
                            let octets = unsafe { sin6.sin6_addr.u.Byte };
                            let ip = IpAddr::V6(Ipv6Addr::from(octets));
                            if !out.contains(&ip) {
                                out.push(ip);
                            }
                        }
                    }
                    ua = unsafe { &*ua }.Next;
                }
                cur = adapter.Next;
            }
            break;
        }
        out
    }

    pub(super) fn list_tcp_listeners() -> Vec<LocalListener> {
        let mut out = Vec::new();
        collect_tcp4_listeners(&mut out);
        collect_tcp6_listeners(&mut out);
        out
    }

    fn collect_tcp4_listeners(out: &mut Vec<LocalListener>) {
        let mut size = 0u32;
        let _ = unsafe {
            GetExtendedTcpTable(
                None,
                &mut size,
                false,
                AF_INET.0 as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if size == 0 {
            return;
        }
        for _ in 0..3 {
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let rc = unsafe {
                GetExtendedTcpTable(
                    Some(buf.as_mut_ptr().cast()),
                    &mut size,
                    false,
                    AF_INET.0 as u32,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if rc == ERROR_INSUFFICIENT_BUFFER.0 {
                continue;
            }
            if rc != NO_ERROR.0 {
                return;
            }
            let table = unsafe { &*(buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>()) };
            let rows = unsafe {
                std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize)
            };
            for row in rows {
                let ip = IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes()));
                let port = u16::from_be(row.dwLocalPort as u16);
                out.push(LocalListener {
                    ip,
                    port,
                    pid: row.dwOwningPid,
                });
            }
            break;
        }
    }

    fn collect_tcp6_listeners(out: &mut Vec<LocalListener>) {
        let mut size = 0u32;
        let _ = unsafe {
            GetExtendedTcpTable(
                None,
                &mut size,
                false,
                AF_INET6.0 as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if size == 0 {
            return;
        }
        for _ in 0..3 {
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let rc = unsafe {
                GetExtendedTcpTable(
                    Some(buf.as_mut_ptr().cast()),
                    &mut size,
                    false,
                    AF_INET6.0 as u32,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if rc == ERROR_INSUFFICIENT_BUFFER.0 {
                continue;
            }
            if rc != NO_ERROR.0 {
                return;
            }
            let table = unsafe { &*(buf.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>()) };
            let rows = unsafe {
                std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize)
            };
            for row in rows {
                let ip = IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr));
                let port = u16::from_be(row.dwLocalPort as u16);
                out.push(LocalListener {
                    ip,
                    port,
                    pid: row.dwOwningPid,
                });
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::{Header, Response, Server};

    fn json_resp(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
        let h = Header::from_bytes("Content-Type", "application/json").unwrap();
        Response::from_string(body)
            .with_status_code(status)
            .with_header(h)
    }

    #[test]
    fn probe_401_reports_auth_required_and_sends_no_key() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let url = format!("http://{addr}");

        let t = std::thread::spawn(move || {
            for _ in 0..2 {
                let req = server.recv().unwrap();
                let auth = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"));
                assert!(auth.is_none(), "probe must never send Authorization header");
                let _ = req.respond(json_resp(401, r#"{"error":"unauthorized"}"#));
            }
        });

        let svc = probe_service_unauthenticated(&url, "saved", Duration::from_secs(2)).unwrap();
        assert_eq!(svc.reachability, ServiceReachability::AuthRequired);
        t.join().unwrap();
    }

    #[test]
    fn strata_monitor_policy_blocks_when_enabled_or_unknown() {
        let enabled = parse_strata_status(&serde_json::json!({
            "service": "strata",
            "request_monitor": { "enabled": true },
            "active_requests": 0
        }));
        assert_eq!(enabled.request_log_policy, RequestLogPolicy::Enabled);
        assert!(enabled.request_log_policy.blocks_auto_translation(true));

        let unknown = parse_strata_status(&serde_json::json!({
            "service": "strata",
            "active_requests": 0
        }));
        assert_eq!(unknown.request_log_policy, RequestLogPolicy::Unknown);
        assert!(unknown.request_log_policy.blocks_auto_translation(false));
        assert!(!unknown.request_log_policy.blocks_auto_translation(true));

        let disabled = parse_strata_status(&serde_json::json!({
            "service": "strata",
            "request_monitor": { "enabled": false },
            "active_requests": 0
        }));
        assert_eq!(disabled.request_log_policy, RequestLogPolicy::Disabled);
        assert!(!disabled.request_log_policy.blocks_auto_translation(false));
    }

    #[test]
    fn unload_respects_authorization_idle_check_409_and_no_wait_param() {
        // 1. Unauthorized aborts without hitting server
        let res = unload_strata_model(&StrataUnloadRequest {
            base_url: "http://127.0.0.1:1".into(),
            model_id: "qwen3.5-9b".into(),
            api_key: None,
            expected_identity: None,
            user_authorized: false,
            timeout: Duration::from_secs(1),
        });
        assert_eq!(res, UnloadOutcome::AbortedNotAuthorized);

        // 2. Non-local URL rejected
        let res_lan = unload_strata_model(&StrataUnloadRequest {
            base_url: "http://198.51.100.42:8080".into(),
            model_id: "qwen3.5-9b".into(),
            api_key: None,
            expected_identity: None,
            user_authorized: true,
            timeout: Duration::from_secs(1),
        });
        assert_eq!(res_lan, UnloadOutcome::AbortedNotLocal);

        // 3. One free slot with active_requests=1 is NOT idle!
        let server_busy = Server::http("127.0.0.1:0").unwrap();
        let addr_busy = server_busy.server_addr().to_ip().unwrap();
        let t_busy = std::thread::spawn(move || {
            let req = server_busy.recv().unwrap();
            assert_eq!(req.url(), "/v1/status");
            let _ = req.respond(json_resp(
                200,
                r#"{"service":"strata","instance_id":"inst-1","active_requests":1,"queued_requests":0,"total_slots":2,"free_slots":1,"supports_busy_reject_unload":true}"#,
            ));
        });
        assert_eq!(
            unload_strata_model(&StrataUnloadRequest {
                base_url: format!("http://{addr_busy}"),
                model_id: "qwen3.5-9b".into(),
                api_key: Some("k".into()),
                expected_identity: Some("inst-1".into()),
                user_authorized: true,
                timeout: Duration::from_secs(2),
            }),
            UnloadOutcome::AbortedBusy
        );
        t_busy.join().unwrap();

        // 4. Idle check passes, server responds 409 -> clean AbortedBusy, NO wait param sent
        let server_409 = Server::http("127.0.0.1:0").unwrap();
        let addr_409 = server_409.server_addr().to_ip().unwrap();
        let t_409 = std::thread::spawn(move || {
            let r1 = server_409.recv().unwrap();
            assert_eq!(r1.url(), "/v1/status");
            let _ = r1.respond(json_resp(
                200,
                r#"{"service":"strata","instance_id":"inst-1","active_requests":0,"prefilling_requests":0,"queued_requests":0,"supports_busy_reject_unload":true,"loaded_models":["qwen3.5-9b"]}"#,
            ));
            let mut r2 = server_409.recv().unwrap();
            assert_eq!(r2.url(), "/v1/unload");
            let mut body = String::new();
            let _ = r2.as_reader().read_to_string(&mut body);
            assert!(
                !body.contains("wait"),
                "unload must never send wait parameter"
            );
            let _ = r2.respond(json_resp(409, r#"{"error":"busy"}"#));
        });
        assert_eq!(
            unload_strata_model(&StrataUnloadRequest {
                base_url: format!("http://{addr_409}"),
                model_id: "qwen3.5-9b".into(),
                api_key: Some("k".into()),
                expected_identity: Some("inst-1".into()),
                user_authorized: true,
                timeout: Duration::from_secs(2),
            }),
            UnloadOutcome::AbortedBusy
        );
        t_409.join().unwrap();

        // 5. Full success flow confirms unloaded via second live /v1/status
        let server_ok = Server::http("127.0.0.1:0").unwrap();
        let addr_ok = server_ok.server_addr().to_ip().unwrap();
        let t_ok = std::thread::spawn(move || {
            let r1 = server_ok.recv().unwrap();
            let _ = r1.respond(json_resp(
                200,
                r#"{"service":"strata","instance_id":"inst-1","active_requests":0,"prefilling_requests":0,"queued_requests":0,"supports_busy_reject_unload":true,"loaded_models":["qwen3.5-9b"]}"#,
            ));
            let r2 = server_ok.recv().unwrap();
            assert_eq!(r2.url(), "/v1/unload");
            let _ = r2.respond(json_resp(200, r#"{"unloaded":true}"#));
            let r3 = server_ok.recv().unwrap();
            assert_eq!(r3.url(), "/v1/status");
            let _ = r3.respond(json_resp(
                200,
                r#"{"service":"strata","instance_id":"inst-1","active_requests":0,"queued_requests":0,"supports_busy_reject_unload":true,"loaded_models":[]}"#,
            ));
        });
        assert_eq!(
            unload_strata_model(&StrataUnloadRequest {
                base_url: format!("http://{addr_ok}"),
                model_id: "qwen3.5-9b".into(),
                api_key: Some("k".into()),
                expected_identity: Some("inst-1".into()),
                user_authorized: true,
                timeout: Duration::from_secs(2),
            }),
            UnloadOutcome::Unloaded
        );
        t_ok.join().unwrap();
    }

    #[test]
    fn display_cache_invalidates_and_expires() {
        let cache = DisplayStatusCache::new(Duration::from_millis(50));
        let svc = DiscoveredService {
            base_url: "http://127.0.0.1:8080".into(),
            reachability: ServiceReachability::Reachable,
            is_strata: false,
            strata_version: None,
            instance_identity: None,
            request_log_policy: RequestLogPolicy::Unknown,
            models: vec![],
            capacity: LiveCapacity::unknown(),
            source: "saved".into(),
            auth_required: false,
        };
        cache.put("http://127.0.0.1:8080/", 1, svc);
        assert!(cache.get("http://127.0.0.1:8080", 1).is_some());
        assert!(cache.get("http://127.0.0.1:8080", 2).is_none());
        std::thread::sleep(Duration::from_millis(65));
        assert!(cache.get("http://127.0.0.1:8080", 1).is_none());
    }

    #[test]
    fn strata_health_probe_extracts_model_and_strips_v1_suffix() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let t = std::thread::spawn(move || {
            // Probe 1 (unauthenticated with /v1 suffix): /health -> 200, /v1/models -> 401, /v1/status -> 401
            for _ in 0..3 {
                let req = server.recv().unwrap();
                match req.url() {
                    "/health" => {
                        let _ = req.respond(json_resp(
                            200,
                            r#"{"status":"ok","service":"strata","model":"qwen4-35b-a3b-compact","max_context":32768,"loaded":true,"api_key":true}"#,
                        ));
                    }
                    "/v1/models" | "/v1/status" => {
                        let _ = req.respond(json_resp(401, r#"{"error":"unauthorized"}"#));
                    }
                    other => panic!("unexpected path: {other}"),
                }
            }
            // Probe 2 (authenticated): /health -> 200, /v1/models -> 200, /v1/status -> 200
            for _ in 0..3 {
                let req = server.recv().unwrap();
                match req.url() {
                    "/health" => {
                        let _ = req.respond(json_resp(
                            200,
                            r#"{"status":"ok","service":"strata","model":"qwen4-35b-a3b-compact","max_context":32768,"loaded":true,"api_key":true}"#,
                        ));
                    }
                    "/v1/models" => {
                        let auth = req
                            .headers()
                            .iter()
                            .find(|h| h.field.equiv("Authorization"))
                            .map(|h| h.value.as_str());
                        assert_eq!(auth, Some("Bearer secret-k"));
                        let _ = req.respond(json_resp(
                            200,
                            r#"{"data":[{"id":"qwen4-35b-a3b-compact","loaded":true}]}"#,
                        ));
                    }
                    "/v1/status" => {
                        let _ = req.respond(json_resp(
                            200,
                            r#"{"service":"strata","request_monitor":false,"active_requests":0,"queued_requests":0,"supports_busy_reject_unload":true}"#,
                        ));
                    }
                    other => panic!("unexpected path: {other}"),
                }
            }
        });

        let base = format!("http://{addr}/v1");
        let unauth = probe_service_unauthenticated(&base, "test", Duration::from_secs(2)).unwrap();
        assert!(unauth.is_strata);
        assert!(unauth.auth_required);
        assert_eq!(unauth.reachability, ServiceReachability::AuthRequired);
        assert_eq!(unauth.base_url, format!("http://{addr}"));
        assert_eq!(unauth.models.len(), 1);
        assert_eq!(unauth.models[0].id, "qwen4-35b-a3b-compact");
        assert_eq!(unauth.models[0].context_length, Some(32768));

        let authed =
            probe_service_with_key(&base, Some("secret-k"), "test", Duration::from_secs(2))
                .unwrap();
        assert!(authed.is_strata);
        assert!(!authed.auth_required);
        assert_eq!(authed.reachability, ServiceReachability::ModelLoaded);
        assert_eq!(authed.request_log_policy, RequestLogPolicy::Disabled);
        assert_eq!(authed.models[0].context_length, Some(32768));
        t.join().unwrap();
    }

    #[test]
    fn non_llm_health_with_404_models_returns_none() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let t = std::thread::spawn(move || {
            for _ in 0..2 {
                let req = server.recv().unwrap();
                match req.url() {
                    "/health" => {
                        let _ = req.respond(json_resp(200, r#"{"status":"ok"}"#));
                    }
                    "/v1/models" => {
                        let _ = req.respond(json_resp(404, r#"{"detail":"Not Found"}"#));
                    }
                    other => panic!("unexpected path: {other}"),
                }
            }
        });

        let base = format!("http://{addr}");
        assert!(
            probe_service_with_key(&base, None, "well_known_port", Duration::from_secs(2))
                .is_none()
        );
        t.join().unwrap();
    }

    #[test]
    fn parse_strata_0_1_93_status_schema() {
        let status = parse_strata_status(&serde_json::json!({
            "service": "strata",
            "model": "qwen4-35b-a3b-compact",
            "loaded": true,
            "engine": "0.1.93",
            "concurrency": { "serving": 1, "requested": 1 },
            "activity": { "requests": 135, "in_flight": 0 }
        }));
        assert!(status.is_strata);
        assert_eq!(status.version.as_deref(), Some("0.1.93"));
        assert!(status.capacity.known);
        assert_eq!(status.capacity.active_requests, Some(0));
        assert_eq!(status.capacity.total_slots, Some(1));
        assert_eq!(status.capacity.free_slots, Some(1));
        assert_eq!(status.capacity.loaded_models, vec!["qwen4-35b-a3b-compact"]);
    }

    #[test]
    fn discovered_candidates_sort_saved_then_strata_then_reachability() {
        let mk = |source: &str,
                  is_strata: bool,
                  reachability: ServiceReachability,
                  models: Vec<DiscoveredModel>,
                  port: u16| {
            DiscoveredService {
                base_url: format!("http://127.0.0.1:{port}"),
                reachability,
                is_strata,
                strata_version: None,
                instance_identity: None,
                request_log_policy: RequestLogPolicy::Unknown,
                models,
                capacity: LiveCapacity::unknown(),
                source: source.into(),
                auth_required: matches!(reachability, ServiceReachability::AuthRequired),
            }
        };
        let m = vec![DiscoveredModel {
            id: "m".into(),
            context_length: None,
            loaded: Some(true),
        }];
        let mut list = vec![
            mk(
                "well_known_port",
                false,
                ServiceReachability::Reachable,
                vec![],
                8000,
            ),
            mk(
                "well_known_port",
                false,
                ServiceReachability::LoadOnDemand,
                m.clone(),
                8001,
            ),
            mk(
                "well_known_port",
                false,
                ServiceReachability::AuthRequired,
                m.clone(),
                8002,
            ),
            mk(
                "well_known_port",
                false,
                ServiceReachability::ModelLoaded,
                m.clone(),
                8003,
            ),
            mk(
                "well_known_port",
                true,
                ServiceReachability::AuthRequired,
                m.clone(),
                8080,
            ),
            mk("saved", false, ServiceReachability::Reachable, vec![], 9000),
        ];
        sort_discovered_candidates(&mut list);
        let urls: Vec<&str> = list.iter().map(|s| s.base_url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "http://127.0.0.1:9000",
                "http://127.0.0.1:8080",
                "http://127.0.0.1:8003",
                "http://127.0.0.1:8002",
                "http://127.0.0.1:8001",
                "http://127.0.0.1:8000",
            ]
        );
    }

    #[test]
    fn extract_context_length_supports_strata_vllm_and_llama_server_schemas() {
        assert_eq!(
            extract_context_length(&serde_json::json!({ "max_model_len": 524_288 })),
            Some(524_288)
        );
        assert_eq!(
            extract_context_length(&serde_json::json!({ "meta": { "n_ctx": 262_144 } })),
            Some(262_144)
        );
        assert_eq!(
            extract_context_length(
                &serde_json::json!({ "default_generation_settings": { "n_ctx": 65_536 } })
            ),
            Some(65_536)
        );
        assert_eq!(
            extract_context_length(&serde_json::json!({ "max_context": 524_288 })),
            Some(524_288)
        );
        assert_eq!(
            extract_context_length(&serde_json::json!({ "context_length": 0 })),
            None
        );
    }

    #[test]
    fn probe_external_model_context_reads_512k_from_models_or_health() -> Result<()> {
        let server = tiny_http::Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let base_url = format!("http://{}/v1", server.server_addr());
        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(2)) else {
                    break;
                };
                let (code, body) = match req.url() {
                    "/v1/models" => (
                        200,
                        r#"{"data":[{"id":"qwen3.5-512k","max_model_len":524288}]}"#,
                    ),
                    "/health" => (
                        200,
                        r#"{"service":"strata","model":"qwen3.5-512k","max_context":524288,"loaded":true}"#,
                    ),
                    _ => (404, "{}"),
                };
                let resp = tiny_http::Response::from_string(body)
                    .with_status_code(code)
                    .with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap(),
                    );
                let _ = req.respond(resp);
            }
        });

        let probed =
            probe_external_model_context(&base_url, None, "qwen3.5-512k", Duration::from_secs(2));
        assert_eq!(probed, Some(524_288));

        let svc = probe_service_with_key(&base_url, None, "test", Duration::from_secs(2))
            .expect("service discovered");
        assert_eq!(
            resolve_discovered_model_context(&svc, "qwen3.5-512k"),
            Some(524_288)
        );
        let _ = handle.join();
        Ok(())
    }
}
