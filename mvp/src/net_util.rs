use std::{
    ffi::OsString,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use typeriary_poc_privacy_gateway::gateway::parse_http_url;
use ureq::{
    Agent,
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{ResolvedSocketAddrs, Resolver},
        transport::DefaultConnector,
    },
};

/// Process names commonly used as forwarding proxies, tunnels, or reverse proxies.
/// Used to reject masqueraded local listeners during local-service verification (RFC §2.1).
const PROXY_PROCESS_NAMES: &[&str] = &[
    "bore.exe",
    "caddy.exe",
    "chisel.exe",
    "clash.exe",
    "clash-meta.exe",
    "cloudflared.exe",
    "envoy.exe",
    "frpc.exe",
    "frps.exe",
    "gost.exe",
    "haproxy.exe",
    "mihomo.exe",
    "mitmdump.exe",
    "mitmproxy.exe",
    "mitmweb.exe",
    "netsh.exe",
    "nginx.exe",
    "ngrok.exe",
    "plink.exe",
    "polipo.exe",
    "privoxy.exe",
    "rathole.exe",
    "sing-box.exe",
    "socat.exe",
    "squid.exe",
    "ssh.exe",
    "stunnel.exe",
    "svchost.exe",
    "traefik.exe",
    "v2ray.exe",
    "xray.exe",
];

/// Returns `true` if `host` refers to localhost or a loopback IP literal (including IPv4-mapped IPv6).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(is_loopback_ip)
}

/// Crate-internal alias for `is_loopback_host`.
pub(crate) fn is_loopback(host: &str) -> bool {
    is_loopback_host(host)
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Returns `true` if `host` is `localhost`, `*.localhost`, or mDNS `.local` (case-insensitive).
pub fn is_localhost_or_local_name(host: &str) -> bool {
    let lower = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local")
}

/// Returns `true` only if `ip` is globally routable public unicast space.
/// Rejects loopback, RFC1918, CGNAT, link-local, ULA, multicast, unspecified,
/// documentation, benchmarking, NAT64, deprecated IPv4-compatible, and broadcast ranges.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(v6)
        }
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    // Unspecified / "this network" (0.0.0.0/8)
    if a == 0 {
        return false;
    }
    // RFC 1918 private networks: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
    if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) {
        return false;
    }
    // CGNAT (100.64.0.0/10)
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    // Loopback (127.0.0.0/8)
    if a == 127 {
        return false;
    }
    // Link-local (169.254.0.0/16)
    if a == 169 && b == 254 {
        return false;
    }
    // IETF protocol assignments (192.0.0.0/24) & TEST-NET-1 (192.0.2.0/24)
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return false;
    }
    // Benchmarking (198.18.0.0/15) & TEST-NET-2 (198.51.100.0/24)
    if a == 198 && ((18..=19).contains(&b) || (b == 51 && c == 100)) {
        return false;
    }
    // TEST-NET-3 (203.0.113.0/24)
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    // Multicast (224.0.0.0/4) and Reserved / Broadcast (240.0.0.0/4)
    if a >= 224 {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    // Require global unicast prefix 2000::/3 (rejects ::, ::1, ::/96, ULA fc00::/7,
    // link-local fe80::/10, site-local fec0::/10, multicast ff00::/8, NAT64 64:ff9b::/96, etc.).
    if (segs[0] & 0xe000) != 0x2000 {
        return false;
    }
    // Documentation (2001:db8::/32)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return false;
    }
    // Benchmarking (2001:2::/48)
    if segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0 {
        return false;
    }
    // ORCHID / ORCHIDv2 (2001:10::/28, 2001:20::/28)
    if segs[0] == 0x2001 && (0x0010..=0x002f).contains(&segs[1]) {
        return false;
    }
    // 6to4 (2002::/16): ensure embedded IPv4 address is itself public
    if segs[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            segs[1] as u8,
            (segs[2] >> 8) as u8,
            segs[2] as u8,
        );
        return is_public_ipv4(embedded);
    }
    true
}

/// Parses and validates an HTTP(S) base URL without userinfo, query, fragment, or control chars.
pub fn parse_base_url(value: &str) -> Result<Uri> {
    let trimmed = value.trim();
    ensure!(
        !trimmed.is_empty() && !trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f),
        "base URL must be a valid HTTP(S) URL without credentials, a query or a fragment"
    );
    ensure!(
        !trimmed.contains('#'),
        "base URL must be an HTTP(S) base URL without credentials, a query or a fragment"
    );
    let base = parse_http_url(trimmed).map_err(|_| {
        anyhow::anyhow!(
            "base URL must be an HTTP(S) base URL without credentials, a query or a fragment"
        )
    })?;
    ensure!(
        base.query().is_none(),
        "base URL must be an HTTP(S) base URL without credentials, a query or a fragment"
    );
    let authority = base.authority().context("base URL must include a host")?;
    ensure!(
        !authority.as_str().contains('@'),
        "base URL must not contain userinfo credentials"
    );
    Ok(base)
}

/// Returns the canonical lowercase origin `scheme://host:port` (explicit default port included).
pub fn normalize_origin(base_url: &str) -> Result<String> {
    let uri = parse_base_url(base_url)?;
    let scheme = uri
        .scheme_str()
        .context("missing scheme")?
        .to_ascii_lowercase();
    let host = uri
        .host()
        .context("missing host")?
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let port = uri.port_u16().unwrap_or(match scheme.as_str() {
        "https" => 443,
        _ => 80,
    });
    if host.contains(':') {
        Ok(format!("{scheme}://[{host}]:{port}"))
    } else {
        Ok(format!("{scheme}://{host}:{port}"))
    }
}

/// Returns canonical base URL without trailing slash.
pub fn canonical_base_url(base_url: &str) -> Result<String> {
    let uri = parse_base_url(base_url)?;
    let s = uri.to_string();
    Ok(s.trim_end_matches('/').to_owned())
}

/// Returns the service root URL with a trailing `/v1` segment stripped (e.g. `http://host:8080/v1` -> `http://host:8080`).
pub fn service_root_url(base_url: &str) -> Result<String> {
    let clean = canonical_base_url(base_url)?;
    Ok(clean.strip_suffix("/v1").unwrap_or(&clean).to_owned())
}

/// Appends `/v1` when `base_url` has no path prefix (e.g. `http://host:8080` -> `http://host:8080/v1`).
pub fn ensure_v1_base_url(base_url: &str) -> Result<String> {
    let clean = canonical_base_url(base_url)?;
    let uri = parse_base_url(&clean)?;
    if matches!(uri.path(), "" | "/") {
        Ok(format!("{clean}/v1"))
    } else {
        Ok(clean)
    }
}

/// Returns a restart-stable identity derived from the listener executable path (not PID/start time).
pub fn compute_stable_exe_identity(image_path: &str) -> String {
    let normalized = image_path.trim().to_ascii_lowercase();
    let digest = sha256_hex(normalized.as_bytes());
    format!("exe:{}", &digest[..16])
}

/// Checks whether a stored external `expected` identity matches `sock`.
///
/// - Exact match against `sock.service_identity` (`{origin}|exe:{hash16}`) succeeds.
/// - Self-heals bare `origin` / `base_url` values saved by older UI builds (no `|` separator)
///   when the origin matches `sock.origin`.
/// - Accepts legacy `{origin}|pid:{pid}:ct:{ct}:img:{hash16}` values whose origin matches and
///   whose `img:` digest matches either the executable identity or `sock.process_identity`.
/// - Rejects `None`/empty values and pins pointing to a different origin or executable hash.
pub fn external_identity_matches(expected: Option<&str>, sock: &VerifiedLocalSocket) -> bool {
    let Some(raw) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if raw == sock.service_identity {
        return true;
    }
    if let Some((expected_origin, rest)) = raw.split_once('|') {
        if normalize_origin(expected_origin)
            .ok()
            .as_deref()
            .unwrap_or(expected_origin)
            != sock.origin
        {
            return false;
        }
        if rest.starts_with("exe:") {
            return format!("{}|{rest}", sock.origin) == sock.service_identity;
        }
        if rest == sock.process_identity {
            return true;
        }
        if let Some((_, img_hash)) = rest.split_once(":img:") {
            let expected_exe = format!("exe:{img_hash}");
            return sock.service_identity.ends_with(&format!("|{expected_exe}"));
        }
        return false;
    }
    // Self-healing bare URL/origin saved before stable exe identity pinning.
    normalize_origin(raw).ok().as_deref() == Some(sock.origin.as_str())
}

/// Returns `true` if `image_path`'s filename matches a known proxy/tunnel/forwarding process.
pub fn is_proxy_process_name(image_path: &str) -> bool {
    let file_name = image_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(image_path)
        .to_ascii_lowercase();
    let stem = file_name.strip_suffix(".exe").unwrap_or(&file_name);
    PROXY_PROCESS_NAMES
        .iter()
        .any(|name| name.strip_suffix(".exe").unwrap_or(name) == stem)
}

/// A `ureq` custom resolver pinned to a pre-verified set of socket addresses.
/// Prevents DNS rebinding between verification and connection / reconnection.
#[derive(Clone, Debug)]
pub struct PinnedSocketResolver {
    addrs: Vec<SocketAddr>,
}

impl PinnedSocketResolver {
    pub fn new(addrs: Vec<SocketAddr>) -> Result<Self> {
        ensure!(
            !addrs.is_empty(),
            "pinned resolver requires at least one address"
        );
        Ok(Self { addrs })
    }

    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }
}

impl Resolver for PinnedSocketResolver {
    fn resolve(
        &self,
        _uri: &Uri,
        _config: &Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        let mut out = self.empty();
        for addr in &self.addrs {
            if out.len() >= 16 {
                break;
            }
            out.push(*addr);
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}

/// Result of verifying a local inference service endpoint (loopback or local NIC + listener PID).
#[derive(Clone, Debug)]
pub struct VerifiedLocalSocket {
    pub base_url: String,
    pub origin: String,
    pub socket_addr: SocketAddr,
    pub is_loopback: bool,
    pub listener_pid: u32,
    pub process_image: String,
    pub process_create_time: u64,
    pub process_identity: String,
    pub service_identity: String,
}

impl VerifiedLocalSocket {
    /// Builds a `ureq::Agent` pinned to the verified local socket with proxy disabled and no redirects.
    pub fn agent(&self, timeout: Duration) -> Result<Agent> {
        let resolver = PinnedSocketResolver::new(vec![self.socket_addr])?;
        let config = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(timeout))
            .build();
        Ok(Agent::with_parts(
            config,
            DefaultConnector::default(),
            resolver,
        ))
    }

    /// Re-verifies that the endpoint is still owned by the exact same local listener process.
    pub fn is_still_valid(&self) -> Result<()> {
        #[cfg(windows)]
        {
            if query_process_liveness(self.listener_pid)
                == ProcessLiveness::Alive(self.process_create_time)
                && find_listener_pid(self.socket_addr).ok() == Some(self.listener_pid)
                && (self.is_loopback
                    || verify_local_ip_allowed_cached(self.socket_addr.ip()).is_ok())
            {
                return Ok(());
            }
        }
        let current = verify_local_service_endpoint(&self.base_url)?;
        ensure!(
            current.service_identity == self.service_identity
                && current.socket_addr == self.socket_addr,
            "local service listener identity changed"
        );
        Ok(())
    }
}

/// Result of verifying a public HTTPS endpoint with DNS-pinned addresses.
#[derive(Clone, Debug)]
pub struct VerifiedPublicEndpoint {
    pub base_url: String,
    pub origin: String,
    pub host: String,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
}

impl VerifiedPublicEndpoint {
    pub fn resolver(&self) -> Result<PinnedSocketResolver> {
        PinnedSocketResolver::new(self.addrs.clone())
    }

    /// Builds a `ureq::Agent` pinned to the verified public addresses with no redirects and no proxy bypass.
    pub fn agent(&self, timeout: Duration) -> Result<Agent> {
        let resolver = self.resolver()?;
        let config = Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(timeout))
            .build();
        Ok(Agent::with_parts(
            config,
            DefaultConnector::default(),
            resolver,
        ))
    }

    pub fn verify_addr_allowed(&self, addr: SocketAddr) -> bool {
        is_public_ip(addr.ip()) && self.addrs.contains(&addr)
    }
}

/// Pure validation helper for public HTTPS endpoints given pre-resolved socket addresses.
pub fn verify_public_addrs(host: &str, addrs: &[SocketAddr]) -> Result<Vec<SocketAddr>> {
    let normalized_host = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    ensure!(
        !normalized_host.is_empty(),
        "public HTTPS endpoint host must not be empty"
    );
    ensure!(
        !is_localhost_or_local_name(normalized_host),
        "public HTTPS endpoint must not use localhost or .local domain"
    );
    if let Ok(ip) = normalized_host.parse::<IpAddr>() {
        ensure!(
            is_public_ip(ip),
            "public HTTPS endpoint IP address is not publicly routable"
        );
    }
    ensure!(
        !addrs.is_empty(),
        "public HTTPS endpoint did not resolve to any address"
    );
    let mut verified = Vec::with_capacity(addrs.len());
    for addr in addrs {
        ensure!(
            is_public_ip(addr.ip()),
            "public HTTPS endpoint resolved to a non-public address: {}",
            addr.ip()
        );
        if !verified.contains(addr) {
            verified.push(*addr);
        }
    }
    Ok(verified)
}

/// Verifies that `base_url` is an HTTPS endpoint resolving exclusively to public routable IPs.
pub fn verify_public_https_endpoint(base_url: &str) -> Result<VerifiedPublicEndpoint> {
    let uri = parse_base_url(base_url)?;
    let scheme = uri.scheme_str().context("missing scheme")?;
    ensure!(
        scheme.eq_ignore_ascii_case("https"),
        "public remote endpoint must use https://"
    );
    let host = uri
        .host()
        .context("public HTTPS endpoint missing host")?
        .trim_matches(['[', ']'])
        .to_owned();
    ensure!(
        !is_localhost_or_local_name(&host),
        "public HTTPS endpoint must not use localhost or .local domain"
    );
    let port = uri.port_u16().unwrap_or(443);
    let resolved: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        (host.as_str(), port)
            .to_socket_addrs()
            .context("resolve public HTTPS endpoint DNS")?
            .collect()
    };
    let addrs = verify_public_addrs(&host, &resolved)?;
    Ok(VerifiedPublicEndpoint {
        base_url: canonical_base_url(base_url)?,
        origin: normalize_origin(base_url)?,
        host,
        port,
        addrs,
    })
}

/// Offline classification for migrating legacy `custom_api` endpoints without DNS or network I/O.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OfflineEndpointKind {
    Loopback,
    PublicHttpsCandidate,
    Rejected,
}

/// Classifies a URL strictly offline (no DNS, no socket calls).
pub fn classify_endpoint_offline(base_url: &str) -> OfflineEndpointKind {
    let Ok(uri) = parse_base_url(base_url) else {
        return OfflineEndpointKind::Rejected;
    };
    let Some(scheme) = uri.scheme_str() else {
        return OfflineEndpointKind::Rejected;
    };
    let Some(raw_host) = uri.host() else {
        return OfflineEndpointKind::Rejected;
    };
    let host = raw_host.trim_matches(['[', ']']).trim_end_matches('.');
    if is_loopback_host(host) {
        return OfflineEndpointKind::Loopback;
    }
    if !scheme.eq_ignore_ascii_case("https") {
        return OfflineEndpointKind::Rejected;
    }
    if is_localhost_or_local_name(host) {
        return OfflineEndpointKind::Rejected;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return if is_public_ip(ip) {
            OfflineEndpointKind::PublicHttpsCandidate
        } else {
            OfflineEndpointKind::Rejected
        };
    }
    // Hostname looks like a non-local HTTPS domain; live DNS pinning still runs before any request.
    OfflineEndpointKind::PublicHttpsCandidate
}

/// Validates that a candidate IP is either loopback or owned by a local NIC on this machine.
pub fn verify_local_ip_allowed(ip: IpAddr, local_nic_ips: &[IpAddr]) -> Result<bool> {
    if ip.is_unspecified() || ip.is_multicast() {
        bail!("unspecified or multicast IP cannot be used as a local service endpoint");
    }
    if is_loopback_ip(ip) {
        return Ok(true);
    }
    let normalized = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        other => other,
    };
    let owned = local_nic_ips.iter().any(|nic| {
        let nic_norm = match nic {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(*nic, IpAddr::V4),
            other => *other,
        };
        nic_norm == normalized
    });
    ensure!(
        owned,
        "endpoint IP {ip} does not belong to loopback or any local network adapter"
    );
    Ok(false)
}

/// Verifies a local service endpoint:
/// - rejects userinfo, query, fragment, redirects, proxies
/// - requires loopback or an IP owned by a local NIC (`GetAdaptersAddresses`)
/// - requires an active local TCP listener (`GetExtendedTcpTable` `TCP_TABLE_OWNER_PID_LISTENER`)
/// - queries listener process image (`QueryFullProcessImageNameW`) and creation time (`GetProcessTimes`)
/// - rejects known forwarding proxy / tunnel processes (`netsh`/`svchost`, `nginx`, `caddy`, `ssh`, etc.)
pub fn verify_local_service_endpoint(base_url: &str) -> Result<VerifiedLocalSocket> {
    let uri = parse_base_url(base_url)?;
    let scheme = uri.scheme_str().context("missing scheme")?;
    let host = uri
        .host()
        .context("local endpoint missing host")?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = uri.port_u16().unwrap_or(match scheme {
        "https" => 443,
        _ => 80,
    });
    let canonical = canonical_base_url(base_url)?;
    let origin = normalize_origin(base_url)?;

    let candidates: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else if host.trim_end_matches('.').eq_ignore_ascii_case("localhost") {
        // Never allow DNS/hosts redirection of `localhost` to a remote LAN/public IP.
        vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ]
    } else {
        (host.as_str(), port)
            .to_socket_addrs()
            .context("resolve local service hostname")?
            .collect()
    };
    ensure!(
        !candidates.is_empty(),
        "local service endpoint resolved to no addresses"
    );

    let mut nic_ips_cache: Option<Vec<IpAddr>> = None;
    let mut refreshed_fresh = false;
    let mut last_err: Option<anyhow::Error> = None;

    for addr in candidates {
        let is_lb = if is_loopback_ip(addr.ip()) {
            Ok(true)
        } else {
            let cached = match &nic_ips_cache {
                Some(ips) => ips,
                None => nic_ips_cache.insert(local_nic_ips_cached()?),
            };
            match verify_local_ip_allowed(addr.ip(), cached) {
                Ok(lb) => Ok(lb),
                Err(_) if !refreshed_fresh => {
                    refreshed_fresh = true;
                    let fresh = refresh_local_nic_ips_cache()?;
                    let res = verify_local_ip_allowed(addr.ip(), &fresh);
                    nic_ips_cache = Some(fresh);
                    res
                }
                Err(err) => Err(err),
            }
        };
        let is_lb = match is_lb {
            Ok(lb) => lb,
            Err(err) => {
                // If any resolved address for a non-localhost hostname is non-local, fail closed immediately.
                if !host.trim_end_matches('.').eq_ignore_ascii_case("localhost") {
                    return Err(err);
                }
                last_err = Some(err);
                continue;
            }
        };
        match find_local_listener_identity(addr) {
            Ok(listener) => {
                if is_proxy_process_name(&listener.image_path) {
                    bail!(
                        "local listener process is a forwarding/proxy executable and is rejected for local inference"
                    );
                }
                let proc_id = compute_process_identity(
                    listener.pid,
                    listener.create_time,
                    &listener.image_path,
                );
                let exe_id = compute_stable_exe_identity(&listener.image_path);
                let service_identity = format!("{origin}|{exe_id}");
                return Ok(VerifiedLocalSocket {
                    base_url: canonical,
                    origin,
                    socket_addr: addr,
                    is_loopback: is_lb,
                    listener_pid: listener.pid,
                    process_image: listener.image_path,
                    process_create_time: listener.create_time,
                    process_identity: proc_id,
                    service_identity,
                });
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no verified local TCP listener found")))
}

fn compute_process_identity(pid: u32, create_time: u64, image_path: &str) -> String {
    let normalized = image_path.trim().to_ascii_lowercase();
    let digest = sha256_hex(format!("{pid}|{create_time}|{normalized}").as_bytes());
    format!("pid:{pid}:ct:{create_time}:img:{}", &digest[..16])
}

#[derive(Debug)]
struct ListenerIdentity {
    pid: u32,
    create_time: u64,
    image_path: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProcessLiveness {
    Alive(u64),
    Dead,
    Inaccessible,
}

const NIC_CACHE_TTL: Duration = Duration::from_secs(5);
type CachedNicIps = Option<(Instant, Vec<IpAddr>)>;

fn nic_ips_cache() -> &'static Mutex<CachedNicIps> {
    static CACHE: OnceLock<Mutex<CachedNicIps>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn refresh_local_nic_ips_cache() -> Result<Vec<IpAddr>> {
    let fresh = local_nic_ips()?;
    *nic_ips_cache().lock().unwrap() = Some((Instant::now(), fresh.clone()));
    Ok(fresh)
}

/// Returns cached local network adapter IPs with a 5-second TTL.
pub(crate) fn local_nic_ips_cached() -> Result<Vec<IpAddr>> {
    {
        let guard = nic_ips_cache().lock().unwrap();
        if let Some((ts, ref ips)) = *guard
            && ts.elapsed() < NIC_CACHE_TTL
        {
            return Ok(ips.clone());
        }
    }
    refresh_local_nic_ips_cache()
}

/// Checks `ip` against cached local NIC IPs, falling back once to a fresh adapter
/// query if `ip` is not found so newly brought-up interfaces never false-negative.
#[cfg(windows)]
fn verify_local_ip_allowed_cached(ip: IpAddr) -> Result<bool> {
    if ip.is_unspecified() || ip.is_multicast() {
        bail!("unspecified or multicast IP cannot be used as a local service endpoint");
    }
    if is_loopback_ip(ip) {
        return Ok(true);
    }
    let cached = local_nic_ips_cached()?;
    if let Ok(lb) = verify_local_ip_allowed(ip, &cached) {
        return Ok(lb);
    }
    let fresh = refresh_local_nic_ips_cache()?;
    verify_local_ip_allowed(ip, &fresh)
}

/// Returns the IP addresses assigned to local network adapters.
#[cfg(windows)]
pub fn local_nic_ips() -> Result<Vec<IpAddr>> {
    use std::ptr;

    const AF_UNSPEC: u32 = 0;
    const GAA_FLAG_SKIP_ANYCAST: u32 = 0x0002;
    const GAA_FLAG_SKIP_MULTICAST: u32 = 0x0004;
    const GAA_FLAG_SKIP_DNS_SERVER: u32 = 0x0008;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;

    #[repr(C)]
    struct SockAddr {
        sa_family: u16,
        sa_data: [u8; 14],
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: [u8; 4],
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SockAddrIn6 {
        sin6_family: u16,
        sin6_port: u16,
        sin6_flowinfo: u32,
        sin6_addr: [u8; 16],
        sin6_scope_id: u32,
    }

    #[repr(C)]
    struct SocketAddress {
        lp_sockaddr: *mut SockAddr,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    struct IpAdapterUnicastAddress {
        length: u32,
        flags: u32,
        next: *mut IpAdapterUnicastAddress,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterAddresses {
        length: u32,
        if_index: u32,
        next: *mut IpAdapterAddresses,
        adapter_name: *mut u8,
        first_unicast_address: *mut IpAdapterUnicastAddress,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut core::ffi::c_void,
            adapter_addresses: *mut IpAdapterAddresses,
            size_pointer: *mut u32,
        ) -> u32;
    }

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];

    for _ in 0..4 {
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                flags,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if rc == ERROR_SUCCESS {
            let mut ips = Vec::new();
            let mut adapter = buffer.as_ptr().cast::<IpAdapterAddresses>();
            while !adapter.is_null() {
                let mut unicast = unsafe { (*adapter).first_unicast_address };
                while !unicast.is_null() {
                    let sa = unsafe { (*unicast).address.lp_sockaddr };
                    let sa_len = unsafe { (*unicast).address.i_sockaddr_length };
                    if !sa.is_null() && sa_len >= size_of::<u16>() as i32 {
                        let family = unsafe { (*sa).sa_family };
                        if family == AF_INET && sa_len >= size_of::<SockAddrIn>() as i32 {
                            let v4 = unsafe { &*sa.cast::<SockAddrIn>() };
                            ips.push(IpAddr::V4(Ipv4Addr::from(v4.sin_addr)));
                        } else if family == AF_INET6 && sa_len >= size_of::<SockAddrIn6>() as i32 {
                            let v6 = unsafe { &*sa.cast::<SockAddrIn6>() };
                            ips.push(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr)));
                        }
                    }
                    unicast = unsafe { (*unicast).next };
                }
                adapter = unsafe { (*adapter).next };
            }
            return Ok(ips);
        }
        if rc == ERROR_BUFFER_OVERFLOW {
            buffer.resize((size as usize).div_ceil(8), 0);
            continue;
        }
        bail!("GetAdaptersAddresses failed with error {rc}");
    }
    bail!("GetAdaptersAddresses buffer kept overflowing")
}

#[cfg(not(windows))]
pub fn local_nic_ips() -> Result<Vec<IpAddr>> {
    Ok(vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ])
}

#[cfg(windows)]
fn find_local_listener_identity(addr: SocketAddr) -> Result<ListenerIdentity> {
    let pid = find_listener_pid(addr)?;
    ensure!(pid != 0, "local listener PID is invalid");
    let (create_time, image_path) = query_process_identity_win(pid)?;
    Ok(ListenerIdentity {
        pid,
        create_time,
        image_path,
    })
}

#[cfg(not(windows))]
fn find_local_listener_identity(_addr: SocketAddr) -> Result<ListenerIdentity> {
    bail!("local listener PID verification is only supported on Windows")
}

#[cfg(windows)]
fn find_listener_pid(target: SocketAddr) -> Result<u32> {
    match target {
        SocketAddr::V4(v4) => find_listener_pid_v4(*v4.ip(), v4.port()),
        SocketAddr::V6(v6) => {
            if let Some(pid) = find_listener_pid_v6(*v6.ip(), v6.port())? {
                return Ok(pid);
            }
            if let Some(mapped) = v6.ip().to_ipv4_mapped() {
                return find_listener_pid_v4(mapped, v6.port());
            }
            bail!("no local IPv6 TCP listener found on {target}")
        }
    }
}

#[cfg(windows)]
fn find_listener_pid_v4(target_ip: Ipv4Addr, target_port: u16) -> Result<u32> {
    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        dw_state: u32,
        dw_local_addr: u32,
        dw_local_port: u32,
        dw_remote_addr: u32,
        dw_remote_port: u32,
        dw_owning_pid: u32,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut core::ffi::c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    let mut size: u32 = 8 * 1024;
    let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
    for _ in 0..4 {
        let rc = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut size,
                0,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc == ERROR_SUCCESS {
            let count = buffer[0] as usize;
            let row_ptr = unsafe { buffer.as_ptr().add(1).cast::<MibTcpRowOwnerPid>() };
            let rows = unsafe { std::slice::from_raw_parts(row_ptr, count) };
            let mut wildcard_pid = None;
            for row in rows {
                if row.dw_state != MIB_TCP_STATE_LISTEN {
                    continue;
                }
                let port = u16::from_be(row.dw_local_port as u16);
                if port != target_port {
                    continue;
                }
                let bind_ip = Ipv4Addr::from(row.dw_local_addr.to_ne_bytes());
                if bind_ip == target_ip {
                    return Ok(row.dw_owning_pid);
                }
                if bind_ip.is_unspecified() && wildcard_pid.is_none() {
                    wildcard_pid = Some(row.dw_owning_pid);
                }
            }
            if let Some(pid) = wildcard_pid {
                return Ok(pid);
            }
            // Check IPv6 dual-stack wildcard [::]:port.
            if let Some(pid) = find_listener_pid_v6(Ipv6Addr::UNSPECIFIED, target_port)? {
                return Ok(pid);
            }
            bail!("no local TCP listener found on {target_ip}:{target_port}");
        }
        if rc == ERROR_INSUFFICIENT_BUFFER {
            buffer.resize((size as usize).div_ceil(4), 0);
            continue;
        }
        bail!("GetExtendedTcpTable (IPv4) failed with error {rc}");
    }
    bail!("GetExtendedTcpTable (IPv4) buffer kept overflowing")
}

#[cfg(windows)]
fn find_listener_pid_v6(target_ip: Ipv6Addr, target_port: u16) -> Result<Option<u32>> {
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcp6RowOwnerPid {
        uc_local_addr: [u8; 16],
        dw_local_scope_id: u32,
        dw_local_port: u32,
        uc_remote_addr: [u8; 16],
        dw_remote_scope_id: u32,
        dw_remote_port: u32,
        dw_state: u32,
        dw_owning_pid: u32,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut core::ffi::c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    let mut size: u32 = 8 * 1024;
    let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
    for _ in 0..4 {
        let rc = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut size,
                0,
                AF_INET6,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc == ERROR_SUCCESS {
            let count = buffer[0] as usize;
            let row_ptr = unsafe { buffer.as_ptr().add(1).cast::<MibTcp6RowOwnerPid>() };
            let rows = unsafe { std::slice::from_raw_parts(row_ptr, count) };
            let mut wildcard_pid = None;
            for row in rows {
                if row.dw_state != MIB_TCP_STATE_LISTEN {
                    continue;
                }
                let port = u16::from_be(row.dw_local_port as u16);
                if port != target_port {
                    continue;
                }
                let bind_ip = Ipv6Addr::from(row.uc_local_addr);
                if bind_ip == target_ip {
                    return Ok(Some(row.dw_owning_pid));
                }
                if bind_ip.is_unspecified() && wildcard_pid.is_none() {
                    wildcard_pid = Some(row.dw_owning_pid);
                }
            }
            return Ok(wildcard_pid);
        }
        if rc == ERROR_INSUFFICIENT_BUFFER {
            buffer.resize((size as usize).div_ceil(4), 0);
            continue;
        }
        bail!("GetExtendedTcpTable (IPv6) failed with error {rc}");
    }
    bail!("GetExtendedTcpTable (IPv6) buffer kept overflowing")
}

#[cfg(windows)]
fn query_process_identity_win(pid: u32) -> Result<(u64, String)> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::{FILETIME, HANDLE};

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
        -> HANDLE;
        fn GetExitCodeProcess(h_process: HANDLE, lp_exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            h_process: HANDLE,
            lp_creation_time: *mut FILETIME,
            lp_exit_time: *mut FILETIME,
            lp_kernel_time: *mut FILETIME,
            lp_user_time: *mut FILETIME,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            h_process: HANDLE,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    ensure!(
        !handle.is_invalid() && !handle.0.is_null(),
        "cannot open listener process PID {pid}"
    );
    let guard = HandleGuard(handle);

    let mut exit_code = 0u32;
    ensure!(
        unsafe { GetExitCodeProcess(guard.0, &mut exit_code) } != 0 && exit_code == STILL_ACTIVE,
        "listener process PID {pid} is no longer running"
    );

    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    ensure!(
        unsafe { GetProcessTimes(guard.0, &mut creation, &mut exit, &mut kernel, &mut user) } != 0,
        "cannot query listener process creation time for PID {pid}"
    );
    let create_time = filetime_to_u64(creation);

    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    ensure!(
        unsafe { QueryFullProcessImageNameW(guard.0, 0, buf.as_mut_ptr(), &mut len) } != 0,
        "cannot query listener process executable path for PID {pid}"
    );
    let image = OsString::from_wide(&buf[..len as usize])
        .to_string_lossy()
        .into_owned();
    Ok((create_time, image))
}

#[cfg(windows)]
fn filetime_to_u64(ft: windows::Win32::Foundation::FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

#[cfg(windows)]
struct HandleGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn query_process_liveness(pid: u32) -> ProcessLiveness {
    use windows::Win32::Foundation::{FILETIME, HANDLE};

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_INVALID_PARAMETER: u32 = 87;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
        -> HANDLE;
        fn GetLastError() -> u32;
        fn GetExitCodeProcess(h_process: HANDLE, lp_exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            h_process: HANDLE,
            lp_creation_time: *mut FILETIME,
            lp_exit_time: *mut FILETIME,
            lp_kernel_time: *mut FILETIME,
            lp_user_time: *mut FILETIME,
        ) -> i32;
    }

    if pid == 0 {
        return ProcessLiveness::Dead;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_invalid() || handle.0.is_null() {
        return match unsafe { GetLastError() } {
            ERROR_INVALID_PARAMETER => ProcessLiveness::Dead,
            _ => ProcessLiveness::Inaccessible,
        };
    }
    let guard = HandleGuard(handle);
    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(guard.0, &mut exit_code) } == 0 {
        return ProcessLiveness::Inaccessible;
    }
    if exit_code != STILL_ACTIVE {
        return ProcessLiveness::Dead;
    }
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    if unsafe { GetProcessTimes(guard.0, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return ProcessLiveness::Inaccessible;
    }
    ProcessLiveness::Alive(filetime_to_u64(creation))
}

#[cfg(not(windows))]
pub(crate) fn query_process_liveness(pid: u32) -> ProcessLiveness {
    if pid == 0 {
        ProcessLiveness::Dead
    } else if pid == std::process::id() {
        ProcessLiveness::Alive(current_process_create_time())
    } else {
        ProcessLiveness::Inaccessible
    }
}

#[cfg(windows)]
pub(crate) fn current_process_create_time() -> u64 {
    use windows::Win32::Foundation::{FILETIME, HANDLE};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> HANDLE;
        fn GetProcessTimes(
            h_process: HANDLE,
            lp_creation_time: *mut FILETIME,
            lp_exit_time: *mut FILETIME,
            lp_kernel_time: *mut FILETIME,
            lp_user_time: *mut FILETIME,
        ) -> i32;
    }
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } != 0
    {
        filetime_to_u64(creation)
    } else {
        0
    }
}

#[cfg(not(windows))]
pub(crate) fn current_process_create_time() -> u64 {
    1
}

/// Returns the current Windows user SID string (e.g. `S-1-5-21-...`), or `uid:<n>` fallback on non-Windows.
#[cfg(windows)]
pub(crate) fn current_user_sid() -> Result<String> {
    use std::ptr;
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut core::ffi::c_void,
        attributes: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> HANDLE;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: HANDLE,
            desired_access: u32,
            token_handle: *mut HANDLE,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: HANDLE,
            token_information_class: u32,
            token_information: *mut core::ffi::c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut core::ffi::c_void, string_sid: *mut *mut u16) -> i32;
    }

    let mut token = HANDLE::default();
    ensure!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } != 0,
        "OpenProcessToken failed"
    );
    let _token_guard = HandleGuard(token);

    let mut size = 0u32;
    unsafe {
        let _ = GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut size);
    }
    ensure!(size > 0, "GetTokenInformation returned empty size");
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    ensure!(
        unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } != 0,
        "GetTokenInformation failed"
    );
    let user = unsafe { &*buf.as_ptr().cast::<SidAndAttributes>() };
    let mut sid_ptr: *mut u16 = ptr::null_mut();
    ensure!(
        unsafe { ConvertSidToStringSidW(user.sid, &mut sid_ptr) } != 0 && !sid_ptr.is_null(),
        "ConvertSidToStringSidW failed"
    );
    let mut len = 0usize;
    unsafe {
        while *sid_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_ptr, len);
        let sid = String::from_utf16_lossy(slice);
        let _ = LocalFree(Some(HLOCAL(sid_ptr.cast())));
        Ok(sid)
    }
}

#[cfg(not(windows))]
pub(crate) fn current_user_sid() -> Result<String> {
    Ok(std::env::var("USER").unwrap_or_else(|_| "local-user".into()))
}

/// Normalizes a data directory path for cross-process object naming.
pub(crate) fn normalize_data_dir_key(data_dir: &Path) -> String {
    let resolved = std::fs::canonicalize(data_dir).unwrap_or_else(|_| {
        if data_dir.is_absolute() {
            data_dir.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(data_dir)
        }
    });
    let text = resolved.to_string_lossy();
    let trimmed = text
        .strip_prefix(r"\\?\")
        .unwrap_or(&text)
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    #[cfg(windows)]
    let normalized = trimmed.to_ascii_lowercase();
    #[cfg(not(windows))]
    let normalized = trimmed;
    normalized
}

/// Generates a deterministic Windows kernel object name scoped to `(current user SID, normalized data_dir)`.
pub(crate) fn scoped_object_name(kind: &str, data_dir: &Path) -> Result<String> {
    let sid = current_user_sid()?;
    let dir_key = normalize_data_dir_key(data_dir);
    let digest = sha256_hex(format!("{sid}|{dir_key}|{kind}").as_bytes());
    Ok(format!("Local\\Typeriary.{kind}.{}", &digest[..32]))
}

#[cfg(windows)]
pub(crate) struct NamedMutexGuard {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for NamedMutexGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn ReleaseMutex(h_mutex: windows::Win32::Foundation::HANDLE) -> i32;
        }
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
pub(crate) fn acquire_named_mutex(name: &str, timeout_ms: u32) -> Result<NamedMutexGuard> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};

    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x0000_0080;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *const core::ffi::c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> HANDLE;
        fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: u32) -> u32;
    }

    let wide: Vec<u16> = OsString::from(name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    ensure!(
        !handle.is_invalid() && !handle.0.is_null(),
        "CreateMutexW failed for {name}"
    );
    let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
        return Ok(NamedMutexGuard { handle });
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    bail!("timed out waiting for mutex {name} (status=0x{wait:08x})")
}

#[cfg(not(windows))]
pub(crate) struct NamedMutexGuard;

#[cfg(not(windows))]
pub(crate) fn acquire_named_mutex(_name: &str, _timeout_ms: u32) -> Result<NamedMutexGuard> {
    Ok(NamedMutexGuard)
}

/// Signals a named auto-reset/manual-reset Windows event if any listener has it open,
/// or creates it briefly to avoid losing the signal.
#[cfg(windows)]
pub(crate) fn signal_named_event(name: &str) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenEventW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16)
        -> HANDLE;
        fn SetEvent(h_event: HANDLE) -> i32;
    }

    const EVENT_MODIFY_STATE: u32 = 0x0002;
    let wide: Vec<u16> = OsString::from(name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
    if !handle.is_invalid() && !handle.0.is_null() {
        unsafe {
            let _ = SetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn signal_named_event(_name: &str) {}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// -------------------------------------------------------------------------
// Compact RFC 6234 SHA-256 helper (no extra external crate dependency needed)
// -------------------------------------------------------------------------

pub(crate) fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64) * 8;
    let mut data = input.to_vec();
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, slot) in w[..16].iter_mut().enumerate() {
            *slot = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = Vec::with_capacity(32);
    for word in h {
        out.extend_from_slice(&word.to_be_bytes());
    }
    hex::encode(out)
}

// -------------------------------------------------------------------------
// Proxy parsing helpers shared by voice_asr.rs and rime_setup.rs
// -------------------------------------------------------------------------

#[cfg(any(windows, test))]
pub fn parse_windows_proxy_server(raw: &str) -> (Option<String>, Option<String>) {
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
pub fn apply_windows_proxy(command: &mut Command) {
    let need_http = std::env::var_os("HTTP_PROXY").is_none();
    let need_https = std::env::var_os("HTTPS_PROXY").is_none();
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

    let mut no_proxy = std::env::var_os("NO_PROXY").unwrap_or_default();
    if !no_proxy.is_empty() {
        no_proxy.push(",");
    }
    no_proxy.push("127.0.0.1,localhost,::1");
    command.env("NO_PROXY", no_proxy);
}

#[cfg(windows)]
pub fn windows_proxy_server() -> Option<String> {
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

pub fn quiet_command(exe: &Path) -> Command {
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

impl fmt::Display for VerifiedLocalSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (pid {})", self.origin, self.listener_pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn sha256_matches_nist_abc_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn loopback_and_public_ip_classification() {
        for lb in [
            "localhost",
            "LOCALHOST",
            "localhost.",
            "127.0.0.1",
            "127.5.6.7",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_loopback_host(lb), "{lb} should be loopback");
        }
        for non_lb in [
            "192.168.1.10",
            "10.0.0.1",
            "1.1.1.1",
            "example.com",
            "0.0.0.0",
            "::",
        ] {
            assert!(!is_loopback_host(non_lb), "{non_lb} should not be loopback");
        }

        let private_or_reserved = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "10.255.255.255",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.0.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.2",
            "::ffff:169.254.1.1",
            "::ffff:100.64.0.1",
            "64:ff9b::1.1.1.1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "2002:0a00:0001::1", // 6to4 embedding 10.0.0.1
        ];
        for raw in private_or_reserved {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_public_ip(ip), "{ip} must be rejected as non-public");
        }

        for raw in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "172.15.255.255",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "2606:2800:220:1:248:1893:25c8:1946",
            "::ffff:1.1.1.1",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_public_ip(ip), "{ip} must be accepted as public");
        }
    }

    #[test]
    fn public_https_rejects_bad_urls_and_dns_rebinding_targets() {
        for bad in [
            "http://api.example.com/v1",
            "https://localhost/v1",
            "https://sub.localhost/v1",
            "https://host.local/v1",
            "https://127.0.0.1/v1",
            "https://192.168.1.20/v1",
            "https://10.0.0.5/v1",
            "https://100.64.0.5/v1",
            "https://169.254.169.254/v1",
            "https://[fc00::1]/v1",
            "https://[fe80::1]/v1",
            "https://[::1]/v1",
            "https://user:pass@api.example.com/v1",
            "https://api.example.com/v1?x=1",
            "https://api.example.com/v1#frag",
        ] {
            assert!(
                verify_public_https_endpoint(bad).is_err(),
                "{bad} must be rejected"
            );
        }

        // Mixed public + private DNS answer must fail closed.
        let mixed = [
            "93.184.216.34:443".parse().unwrap(),
            "192.168.1.5:443".parse().unwrap(),
        ];
        assert!(verify_public_addrs("api.example.com", &mixed).is_err());

        // Loopback/CGNAT/ULA in DNS answer must fail closed.
        for bad_ip in [
            "127.0.0.1:443",
            "100.64.0.10:443",
            "[fd00::1]:443",
            "[::]:443",
        ] {
            let addrs = [bad_ip.parse().unwrap()];
            assert!(verify_public_addrs("api.example.com", &addrs).is_err());
        }

        // Empty DNS answer fails.
        assert!(verify_public_addrs("api.example.com", &[]).is_err());

        // Pure public answer succeeds and pins exact addresses.
        let ok = verify_public_addrs(
            "api.example.com",
            &[
                "93.184.216.34:443".parse().unwrap(),
                "93.184.216.35:443".parse().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(ok.len(), 2);

        // Literal public IP succeeds without DNS lookup.
        let ep = verify_public_https_endpoint("https://93.184.216.34/v1").unwrap();
        assert_eq!(ep.origin, "https://93.184.216.34:443");
        assert!(ep.verify_addr_allowed("93.184.216.34:443".parse().unwrap()));
        assert!(!ep.verify_addr_allowed("127.0.0.1:443".parse().unwrap()));
        assert!(!ep.verify_addr_allowed("93.184.216.35:443".parse().unwrap()));
    }

    #[test]
    fn local_nic_validation_rejects_foreign_lan_ips() {
        let nics = vec!["192.168.1.50".parse().unwrap(), "fe80::1".parse().unwrap()];
        assert!(verify_local_ip_allowed("127.0.0.1".parse().unwrap(), &nics).unwrap());
        assert!(verify_local_ip_allowed("::1".parse().unwrap(), &nics).unwrap());
        assert!(!verify_local_ip_allowed("192.168.1.50".parse().unwrap(), &nics).unwrap());
        assert!(verify_local_ip_allowed("192.168.1.99".parse().unwrap(), &nics).is_err());
        assert!(verify_local_ip_allowed("10.0.0.2".parse().unwrap(), &nics).is_err());
        assert!(verify_local_ip_allowed("0.0.0.0".parse().unwrap(), &nics).is_err());
        assert!(verify_local_ip_allowed("::".parse().unwrap(), &nics).is_err());
        assert!(verify_local_ip_allowed("224.0.0.1".parse().unwrap(), &nics).is_err());
    }

    #[test]
    fn proxy_process_detection_flags_forwarders() {
        for exe in [
            r"C:\Windows\System32\svchost.exe",
            r"C:\tools\nginx.exe",
            r"C:\Program Files\OpenSSH\ssh.exe",
            "/usr/bin/caddy",
            r"C:\proxy\mihomo.exe",
            r"C:\tools\cloudflared.exe",
        ] {
            assert!(
                is_proxy_process_name(exe),
                "{exe} should be rejected as proxy"
            );
        }
        for exe in [
            r"C:\Users\me\.typeriary\llm\runtime\llama-server.exe",
            r"D:\Strata\strata.exe",
        ] {
            assert!(!is_proxy_process_name(exe), "{exe} should be allowed");
        }
    }

    #[test]
    fn parse_base_url_rejects_userinfo_query_fragment() {
        assert!(parse_base_url("http://127.0.0.1:8080/v1").is_ok());
        assert!(parse_base_url("https://api.example.com/v1").is_ok());
        for bad in [
            "",
            "ftp://127.0.0.1:8080",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1:8080?x=1",
            "http://127.0.0.1:8080#frag",
            "http://127.0.0.1:8080/v1\nfoo",
        ] {
            assert!(parse_base_url(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[cfg(windows)]
    #[test]
    fn verify_local_service_matches_real_listener_pid_and_rejects_foreign_ip() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}/v1");
        let verified = verify_local_service_endpoint(&url)?;
        assert!(verified.is_loopback);
        assert_eq!(verified.listener_pid, std::process::id());
        assert!(verified.process_create_time > 0);
        assert!(
            verified
                .service_identity
                .starts_with(&format!("http://127.0.0.1:{port}|exe:"))
        );
        assert!(external_identity_matches(
            Some(&verified.service_identity),
            &verified
        ));
        // Self-heals bare URL/origin saved by older UI builds.
        assert!(external_identity_matches(
            Some(&format!("http://127.0.0.1:{port}")),
            &verified
        ));
        // Rejects empty or different executable hash or different origin.
        assert!(!external_identity_matches(None, &verified));
        assert!(!external_identity_matches(
            Some(&format!("http://127.0.0.1:{port}|exe:0000000000000000")),
            &verified
        ));
        assert!(!external_identity_matches(
            Some("http://127.0.0.1:1"),
            &verified
        ));
        assert_eq!(
            service_root_url(&format!("http://127.0.0.1:{port}/v1"))?,
            format!("http://127.0.0.1:{port}")
        );
        assert_eq!(
            ensure_v1_base_url(&format!("http://127.0.0.1:{port}"))?,
            format!("http://127.0.0.1:{port}/v1")
        );
        verified.is_still_valid()?;

        // Unbound port fails.
        drop(listener);
        assert!(verify_local_service_endpoint(&url).is_err());

        // Foreign LAN IP (TEST-NET-3, never on a real NIC) fails.
        assert!(verify_local_service_endpoint("http://203.0.113.42:8080/v1").is_err());

        // Unspecified IP fails.
        assert!(verify_local_service_endpoint("http://0.0.0.0:8080/v1").is_err());

        // Real NIC discovery works cleanly and returns non-empty addresses or loopback.
        let nics = local_nic_ips()?;
        assert!(
            !nics.is_empty(),
            "GetAdaptersAddresses should return local NIC IPs"
        );

        // PinnedSocketResolver returns exact pre-verified addresses regardless of URI host.
        let pinned: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let resolver = PinnedSocketResolver::new(vec![pinned])?;
        let uri: Uri = "https://rebound.example.com/v1/chat/completions".parse()?;
        let resolved = resolver.resolve(
            &uri,
            &Config::default(),
            ureq::unversioned::transport::NextTimeout::default(),
        )?;
        assert_eq!(resolved.iter().copied().collect::<Vec<_>>(), vec![pinned]);
        Ok(())
    }

    #[test]
    fn parse_windows_proxy_server_handles_single_and_per_protocol() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890"),
            (
                Some("http://127.0.0.1:7890".into()),
                Some("http://127.0.0.1:7890".into())
            )
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443"),
            (
                Some("http://127.0.0.1:8080".into()),
                Some("http://127.0.0.1:8443".into())
            )
        );
        assert_eq!(
            parse_windows_proxy_server("socks=127.0.0.1:1080"),
            (
                Some("socks5h://127.0.0.1:1080".into()),
                Some("socks5h://127.0.0.1:1080".into())
            )
        );
    }

    #[test]
    fn offline_endpoint_classification() {
        assert_eq!(
            classify_endpoint_offline("http://127.0.0.1:8080/v1"),
            OfflineEndpointKind::Loopback
        );
        assert_eq!(
            classify_endpoint_offline("http://localhost:1234/v1"),
            OfflineEndpointKind::Loopback
        );
        assert_eq!(
            classify_endpoint_offline("http://[::1]:8080/v1"),
            OfflineEndpointKind::Loopback
        );
        assert_eq!(
            classify_endpoint_offline("https://api.openai.com/v1"),
            OfflineEndpointKind::PublicHttpsCandidate
        );
        assert_eq!(
            classify_endpoint_offline("http://api.openai.com/v1"),
            OfflineEndpointKind::Rejected
        );
        assert_eq!(
            classify_endpoint_offline("https://192.168.1.50/v1"),
            OfflineEndpointKind::Rejected
        );
        assert_eq!(
            classify_endpoint_offline("http://192.168.1.50:8080/v1"),
            OfflineEndpointKind::Rejected
        );
        assert_eq!(
            classify_endpoint_offline("https://10.0.0.1/v1"),
            OfflineEndpointKind::Rejected
        );
        assert_eq!(
            classify_endpoint_offline("https://user:pw@api.openai.com/v1"),
            OfflineEndpointKind::Rejected
        );
    }
}
