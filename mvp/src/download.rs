//! Shared resilient HTTP(S) downloader for GitHub Releases and large assets.
//!
//! Provides unified proxy resolution, strict redirect/host validation,
//! per-hop retry with cancellable exponential backoff, per-read stall
//! detection, RFC 9110 `Range` / `If-Range` breakpoint resume with incremental
//! SHA-256 hashing, and human-readable Chinese error formatting without
//! leaking URL query tokens.

use std::{
    env, fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use sha2::{Digest, Sha256};

use crate::{
    local_llm::install::{CancelToken, check_not_reparse},
    net_util::{is_loopback, parse_windows_proxy_server, windows_proxy_server},
};

const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const PROGRESS_RESET_THRESHOLD_BYTES: u64 = 128 * 1024;
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub enum RedirectPolicy<'a> {
    /// Strict host allowlist enforced on the initial URL and every redirect hop.
    AllowHosts {
        allowed_hosts: &'a [String],
        require_https: bool,
    },
    /// Standard asset policy: rejects embedded credentials, enforces HTTPS on
    /// non-loopback hosts when requested, and forbids HTTPS -> HTTP downgrade.
    Standard { require_https_non_loopback: bool },
}

#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub max_stream_resumes: usize,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub connect_timeout: Duration,
    pub recv_response_timeout: Duration,
    pub per_read_timeout: Duration,
    pub max_redirects: usize,
    pub retry_429: bool,
}

impl RetryPolicy {
    /// Policy for binary/archive downloads (installers, grammar models, runtimes, GGUF).
    pub const fn for_asset() -> Self {
        #[cfg(not(test))]
        {
            Self {
                max_attempts: 5,
                max_stream_resumes: 10,
                base_backoff: Duration::from_millis(500),
                max_backoff: Duration::from_secs(5),
                connect_timeout: Duration::from_secs(12),
                recv_response_timeout: Duration::from_secs(30),
                per_read_timeout: Duration::from_secs(25),
                max_redirects: 5,
                retry_429: true,
            }
        }
        #[cfg(test)]
        {
            Self {
                max_attempts: 4,
                max_stream_resumes: 4,
                base_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(40),
                connect_timeout: Duration::from_secs(2),
                recv_response_timeout: Duration::from_secs(2),
                per_read_timeout: Duration::from_secs(2),
                max_redirects: 5,
                retry_429: true,
            }
        }
    }

    /// Policy for small metadata calls (GitHub Releases JSON, 302 `/releases/latest`, `SHA256SUMS.txt`).
    pub const fn for_metadata() -> Self {
        #[cfg(not(test))]
        {
            Self {
                max_attempts: 3,
                max_stream_resumes: 0,
                base_backoff: Duration::from_millis(400),
                max_backoff: Duration::from_secs(2),
                connect_timeout: Duration::from_secs(12),
                recv_response_timeout: Duration::from_secs(20),
                per_read_timeout: Duration::from_secs(20),
                max_redirects: 5,
                retry_429: false,
            }
        }
        #[cfg(test)]
        {
            Self {
                max_attempts: 3,
                max_stream_resumes: 0,
                base_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(40),
                connect_timeout: Duration::from_secs(2),
                recv_response_timeout: Duration::from_secs(2),
                per_read_timeout: Duration::from_secs(2),
                max_redirects: 5,
                retry_429: false,
            }
        }
    }

    #[cfg(test)]
    pub const fn for_test() -> Self {
        Self::for_asset()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DownloadProgress {
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub resumed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedFile {
    pub bytes: u64,
    pub sha256: String,
    pub resumes: usize,
}

/// Validates a URL against `policy` and optional HTTPS floor (to prevent HTTPS -> HTTP downgrade).
pub fn validate_url(
    raw: &str,
    policy: &RedirectPolicy<'_>,
    require_https_floor: bool,
) -> Result<ureq::http::Uri> {
    let uri: ureq::http::Uri = raw.trim().parse().context("下载地址无效")?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| anyhow!("下载地址缺少协议"))?;
    let host = uri.host().ok_or_else(|| anyhow!("下载地址缺少主机名"))?;
    ensure!(
        !uri.authority().is_some_and(|a| a.as_str().contains('@')),
        "下载地址不得包含内嵌凭据"
    );

    match policy {
        RedirectPolicy::AllowHosts {
            allowed_hosts,
            require_https,
        } => {
            if *require_https || require_https_floor {
                ensure!(
                    scheme.eq_ignore_ascii_case("https"),
                    "更新源必须使用 HTTPS 协议"
                );
            } else {
                ensure!(
                    scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"),
                    "更新地址协议无效"
                );
            }
            ensure!(
                allowed_hosts
                    .iter()
                    .any(|allowed| host.eq_ignore_ascii_case(allowed)),
                "拒绝访问未授权的更新域名：{host}"
            );
        }
        RedirectPolicy::Standard {
            require_https_non_loopback,
        } => {
            ensure!(
                scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"),
                "下载地址必须使用 HTTP 或 HTTPS"
            );
            if require_https_floor {
                ensure!(
                    scheme.eq_ignore_ascii_case("https"),
                    "重定向拒绝降级为明文 HTTP"
                );
            }
            if *require_https_non_loopback {
                ensure!(
                    scheme.eq_ignore_ascii_case("https") || is_loopback(host),
                    "非本机下载地址必须使用 HTTPS"
                );
            }
        }
    }

    Ok(uri)
}

/// Resolves HTTP(S) proxy from `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, or
/// Windows system proxy settings, honoring `NO_PROXY` and bypassing loopback.
pub fn resolve_http_proxy(uri: &ureq::http::Uri) -> Result<Option<ureq::Proxy>> {
    if uri.host().is_some_and(is_loopback)
        || ureq::Proxy::try_from_env().is_some_and(|proxy| proxy.is_no_proxy(uri))
    {
        return Ok(None);
    }
    let https = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"));
    let primary_key = if https { "HTTPS_PROXY" } else { "HTTP_PROXY" };
    let candidate = [primary_key, "ALL_PROXY"]
        .into_iter()
        .find_map(|k| env::var(k).ok().filter(|v| !v.trim().is_empty()));
    #[cfg(windows)]
    let candidate = candidate.or_else(|| {
        let (http_proxy, https_proxy) = parse_windows_proxy_server(&windows_proxy_server()?);
        if https { https_proxy } else { http_proxy }
    });
    let proxy = candidate
        .map(|value| ureq::Proxy::new(value.trim()))
        .transpose()
        .context("代理地址配置无效")?;
    if let Some(proxy) = &proxy {
        ensure!(
            matches!(
                proxy.protocol(),
                ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https
            ),
            "下载需要 HTTP(S) 代理（请检查 {primary_key} 或系统代理设置）"
        );
    }
    Ok(proxy)
}

/// Performs a single HTTP GET (without following redirects) with automatic
/// retry on transient network/TLS/5xx failures.
pub fn http_get_single_hop_with_retry(
    url: &str,
    policy: &RedirectPolicy<'_>,
    headers: &[(&str, &str)],
    retry: &RetryPolicy,
    cancel: Option<&CancelToken>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let uri = validate_url(url, policy, false)?;
    send_single_hop_with_retry(&uri, policy, headers, retry, cancel)
}

/// Performs an HTTP GET following redirects hop-by-hop, validating every
/// redirect target against `policy` and retrying transient network/TLS/5xx
/// errors on each hop.
pub fn http_get_following_redirects_with_retry(
    url: &str,
    policy: &RedirectPolicy<'_>,
    headers: &[(&str, &str)],
    retry: &RetryPolicy,
    cancel: Option<&CancelToken>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let mut current_url = url.to_owned();
    let initial_uri = validate_url(&current_url, policy, false)?;
    let initial_host = initial_uri.host().map(str::to_ascii_lowercase);
    let mut require_https_floor = initial_uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("https"));

    for hop in 0..=retry.max_redirects {
        ensure_not_cancelled(cancel)?;
        let uri = validate_url(&current_url, policy, require_https_floor)?;
        if uri
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"))
        {
            require_https_floor = true;
        }
        let current_host = uri.host().map(str::to_ascii_lowercase);
        let filtered_headers: Vec<(&str, &str)> = headers
            .iter()
            .copied()
            .filter(|&(name, _)| {
                if current_host != initial_host
                    && (name.eq_ignore_ascii_case("If-None-Match")
                        || name.eq_ignore_ascii_case("Authorization")
                        || name.eq_ignore_ascii_case("Cookie"))
                {
                    return false;
                }
                true
            })
            .collect();

        let resp = send_single_hop_with_retry(&uri, policy, &filtered_headers, retry, cancel)?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            ensure!(hop < retry.max_redirects, "重定向次数过多");
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("重定向响应缺少 Location 头"))?;
            let next_url = resolve_redirect_url(&uri, location)?;
            validate_url(&next_url, policy, require_https_floor)?;
            current_url = next_url;
            continue;
        }
        return Ok(resp);
    }

    bail!("重定向次数过多")
}

/// Streams `url` to `dest` with automatic per-hop retry and HTTP `Range` /
/// `If-Range` breakpoint resume across transient disconnects or premature EOF,
/// enforcing `max_bytes` and computing an exact incremental SHA-256 digest.
#[allow(clippy::too_many_arguments)]
pub fn download_file_resumable(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    label: &str,
    policy: &RedirectPolicy<'_>,
    headers: &[(&str, &str)],
    retry: &RetryPolicy,
    cancel: Option<&CancelToken>,
    on_progress: &impl Fn(DownloadProgress),
) -> Result<DownloadedFile> {
    ensure_not_cancelled(cancel)?;
    validate_url(url, policy, false)?;

    if let Some(parent) = dest.parent() {
        check_not_reparse(parent)?;
        fs::create_dir_all(parent).with_context(|| format!("创建{label}暂存目录失败"))?;
    }
    check_not_reparse(dest)?;
    let _ = fs::remove_file(dest);

    let mut cleanup = PartFileGuard(Some(dest.to_path_buf()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("无法创建{label}临时文件"))?;

    let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    let mut expected_total: Option<u64> = None;
    let mut validator: Option<String> = None;
    let mut total_resumes = 0usize;
    let mut consecutive_stream_errors = 0usize;

    'resume: loop {
        ensure_not_cancelled(cancel)?;

        let mut req_headers: Vec<(String, String)> = headers
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let attempting_resume = written > 0;
        if attempting_resume {
            req_headers.push(("Range".to_owned(), format!("bytes={written}-")));
            if let Some(val) = &validator {
                req_headers.push(("If-Range".to_owned(), val.clone()));
            }
        }
        let header_refs: Vec<(&str, &str)> = req_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let resp =
            match http_get_following_redirects_with_retry(url, policy, &header_refs, retry, cancel)
            {
                Ok(resp) => resp,
                Err(err) => {
                    if attempting_resume {
                        if let Some(exp) = expected_total {
                            bail!(
                                "{label}下载不完整（已收到 {written} / {exp} 字节，续传失败：{}）",
                                format_error_chain(&err)
                            );
                        }
                        bail!(
                            "{label}下载中断（已收到 {written} 字节，续传失败：{}）",
                            format_error_chain(&err)
                        );
                    }
                    return Err(err).with_context(|| format!("无法下载{label}"));
                }
            };

        let status = resp.status().as_u16();
        let content_len = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());

        let resumed_this_turn = match status {
            200 => {
                if let Some(len) = content_len {
                    ensure!(
                        len <= max_bytes,
                        "{label}体积超出安全上限（{len} > {max_bytes} 字节）"
                    );
                }
                if written > 0 {
                    reset_part_file(&mut file, &mut written, &mut hasher)?;
                }
                expected_total = content_len;
                validator = extract_range_validator(resp.headers());
                false
            }
            206 if attempting_resume => {
                let valid_range = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                    .filter(|&(start, end, total)| {
                        let range_len = end.saturating_sub(start).saturating_add(1);
                        let len_ok = content_len.is_none_or(|cl| cl == range_len);
                        let total_ok = match total {
                            Some(t) => {
                                t <= max_bytes && expected_total.is_none_or(|prev| prev == t)
                            }
                            None => end.saturating_add(1) <= max_bytes,
                        };
                        start == written && len_ok && total_ok
                    });

                if let Some((_start, _end, total)) = valid_range {
                    if let Some(t) = total {
                        expected_total = Some(t);
                    }
                    true
                } else if total_resumes < retry.max_stream_resumes {
                    // Server returned an unexpected range; safely restart from byte 0.
                    reset_part_file(&mut file, &mut written, &mut hasher)?;
                    expected_total = None;
                    validator = None;
                    total_resumes += 1;
                    consecutive_stream_errors += 1;
                    sleep_backoff(consecutive_stream_errors, retry, cancel)?;
                    continue 'resume;
                } else {
                    bail!("{label}断点续传响应范围异常");
                }
            }
            416 if attempting_resume => {
                if expected_total.is_some_and(|exp| exp == written) {
                    break 'resume;
                }
                if total_resumes < retry.max_stream_resumes {
                    reset_part_file(&mut file, &mut written, &mut hasher)?;
                    expected_total = None;
                    validator = None;
                    total_resumes += 1;
                    consecutive_stream_errors += 1;
                    sleep_backoff(consecutive_stream_errors, retry, cancel)?;
                    continue 'resume;
                }
                bail!("下载{label}失败（服务器返回 HTTP 416）");
            }
            other => {
                bail!("下载{label}失败（服务器返回 HTTP {other}）");
            }
        };

        on_progress(DownloadProgress {
            bytes_done: written,
            bytes_total: expected_total,
            resumed: resumed_this_turn,
        });

        let bytes_before_attempt = written;
        let mut reader = resp.into_body().into_reader();
        let mut stream_err: Option<String> = None;

        loop {
            ensure_not_cancelled(cancel)?;
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let next_total = written
                        .checked_add(n as u64)
                        .filter(|&total| total <= max_bytes)
                        .with_context(|| format!("{label}体积超出安全上限（{max_bytes} 字节）"))?;
                    file.write_all(&buf[..n])
                        .with_context(|| format!("写入{label}临时文件失败"))?;
                    hasher.update(&buf[..n]);
                    written = next_total;
                    on_progress(DownloadProgress {
                        bytes_done: written,
                        bytes_total: expected_total,
                        resumed: resumed_this_turn,
                    });
                }
                Err(err) => {
                    ensure_not_cancelled(cancel)?;
                    stream_err = Some(describe_io_error(&err).to_owned());
                    break;
                }
            }
        }

        let incomplete = expected_total.is_some_and(|exp| written < exp);
        if stream_err.is_some() || incomplete {
            let _ = file.flush();
            let gained = written.saturating_sub(bytes_before_attempt);
            if gained >= PROGRESS_RESET_THRESHOLD_BYTES {
                consecutive_stream_errors = 0;
            }
            consecutive_stream_errors += 1;
            let can_retry = total_resumes < retry.max_stream_resumes
                && consecutive_stream_errors < retry.max_attempts.max(1);
            if can_retry {
                total_resumes += 1;
                sleep_backoff(consecutive_stream_errors, retry, cancel)?;
                continue 'resume;
            }
            if let Some(reason) = stream_err {
                if total_resumes > 0 {
                    bail!("下载{label}中断：{reason}（已自动重试 {total_resumes} 次）");
                }
                bail!("下载{label}中断：{reason}");
            }
            let exp = expected_total.unwrap_or(0);
            if total_resumes > 0 {
                bail!(
                    "{label}下载不完整（已收到 {written} / {exp} 字节，已自动重试 {total_resumes} 次）"
                );
            }
            bail!("{label}下载不完整（已收到 {written} / {exp} 字节）");
        }

        ensure!(written > 0, "下载的{label}内容为空");
        if let Some(expected) = expected_total {
            ensure!(
                written == expected,
                "{label}下载大小不匹配（收到 {written} / {expected} 字节）"
            );
        }
        break 'resume;
    }

    file.flush()
        .with_context(|| format!("刷新{label}文件失败"))?;
    file.sync_all()
        .with_context(|| format!("同步{label}文件失败"))?;
    drop(file);
    cleanup.disarm();

    Ok(DownloadedFile {
        bytes: written,
        sha256: hex::encode(hasher.finalize()),
        resumes: total_resumes,
    })
}

/// Parses an RFC 9110 `Content-Range: bytes <start>-<end>/<total|*>` header.
pub fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))
        .or_else(|| {
            let (unit, tail) = trimmed.split_once(' ')?;
            unit.eq_ignore_ascii_case("bytes").then_some(tail)
        })?
        .trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total_part.trim() == "*" {
        None
    } else {
        let total = total_part.trim().parse::<u64>().ok()?;
        if end >= total {
            return None;
        }
        Some(total)
    };
    Some((start, end, total))
}

/// Formats an `anyhow::Error` chain for user-facing display, preserving outer
/// context and readable root cause while stripping URL query strings.
pub fn format_error_chain(err: &anyhow::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cause in err.chain() {
        let cleaned = sanitize_error_text(&cause.to_string());
        if cleaned.is_empty() {
            continue;
        }
        if parts
            .iter()
            .any(|existing| existing == &cleaned || existing.contains(&cleaned))
        {
            continue;
        }
        parts.push(cleaned);
        if parts.len() >= 3 {
            break;
        }
    }
    if parts.is_empty() {
        "未知网络错误".to_owned()
    } else {
        parts.join("：")
    }
}

/// Maps a `ureq::Error` to a concise Chinese diagnostic string without leaking
/// URL query parameters or secrets.
pub fn describe_ureq_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::Timeout(ureq::Timeout::Resolve) => "域名解析超时".to_owned(),
        ureq::Error::Timeout(ureq::Timeout::PerRead) | ureq::Error::BodyStalled => {
            "下载读取超时（连接停滞）".to_owned()
        }
        ureq::Error::Timeout(_) => "网络连接超时".to_owned(),
        ureq::Error::HostNotFound => "域名解析失败".to_owned(),
        ureq::Error::ConnectProxyFailed(_) => "代理连接失败（请检查系统代理设置）".to_owned(),
        ureq::Error::InvalidProxyUrl => "代理地址配置无效".to_owned(),
        ureq::Error::ConnectionFailed => "无法建立网络连接".to_owned(),
        ureq::Error::Tls(_) => "TLS 握手失败".to_owned(),
        ureq::Error::Rustls(inner) => {
            if is_deterministic_cert_error(&inner.to_string()) {
                "HTTPS 证书校验失败".to_owned()
            } else {
                "TLS 握手失败或连接被重置".to_owned()
            }
        }
        ureq::Error::Io(io_err) => describe_io_error(io_err).to_owned(),
        ureq::Error::Protocol(_) => "服务器响应中断或协议异常".to_owned(),
        ureq::Error::LargeResponseHeader(_, _) => "服务器响应头过大".to_owned(),
        ureq::Error::RequireHttpsOnly(_) => "目标地址未使用 HTTPS".to_owned(),
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => "重定向异常".to_owned(),
        ureq::Error::BadUri(_) => "下载地址格式无效".to_owned(),
        ureq::Error::StatusCode(code) => format!("服务器返回 HTTP {code}"),
        _ => "网络请求失败".to_owned(),
    }
}

/// Maps an `io::Error` from socket/stream reads into a concise Chinese reason.
pub fn describe_io_error(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => "TLS 握手失败或连接被重置",
        io::ErrorKind::TimedOut => "网络连接超时",
        io::ErrorKind::ConnectionRefused => "连接被拒绝（请检查代理或防火墙）",
        io::ErrorKind::NotConnected => "网络连接已断开",
        _ => {
            let lower = err.to_string().to_ascii_lowercase();
            if lower.contains("tls")
                || lower.contains("handshake")
                || lower.contains("eof")
                || lower.contains("reset")
            {
                "TLS 握手失败或连接被重置"
            } else if lower.contains("timed out") || lower.contains("timeout") {
                "网络连接超时"
            } else {
                "网络传输异常"
            }
        }
    }
}

fn send_single_hop_with_retry(
    uri: &ureq::http::Uri,
    policy: &RedirectPolicy<'_>,
    headers: &[(&str, &str)],
    retry: &RetryPolicy,
    cancel: Option<&CancelToken>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let require_https = match policy {
        RedirectPolicy::AllowHosts { require_https, .. } => *require_https,
        RedirectPolicy::Standard { .. } => uri
            .scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https")),
    };
    let proxy = resolve_http_proxy(uri)?;
    let max_attempts = retry.max_attempts.max(1);
    let mut last_reason = String::new();

    for attempt in 1..=max_attempts {
        ensure_not_cancelled(cancel)?;
        let config = ureq::Agent::config_builder()
            .https_only(require_https)
            .proxy(proxy.clone())
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(retry.connect_timeout))
            .timeout_recv_response(Some(retry.recv_response_timeout))
            .timeout_per_read(Some(retry.per_read_timeout))
            .build();
        let mut req = ureq::Agent::new_with_config(config).get(uri);
        for &(name, value) in headers {
            req = req.header(name, value);
        }

        match req.call() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if is_retryable_status(status, retry.retry_429) && attempt < max_attempts {
                    let retry_after = parse_short_retry_after(resp.headers());
                    last_reason = format!("服务器返回 HTTP {status}");
                    if let Some(delay) = retry_after {
                        sleep_cancellable(delay, cancel)?;
                    } else {
                        sleep_backoff(attempt, retry, cancel)?;
                    }
                    continue;
                }
                return Ok(resp);
            }
            Err(err) => {
                ensure_not_cancelled(cancel)?;
                last_reason = describe_ureq_error(&err);
                if is_retryable_ureq_error(&err) && attempt < max_attempts {
                    sleep_backoff(attempt, retry, cancel)?;
                    continue;
                }
                if attempt > 1 {
                    bail!("{last_reason}（已自动重试 {attempt} 次）");
                }
                bail!("{last_reason}");
            }
        }
    }

    bail!("{last_reason}（已自动重试 {max_attempts} 次）")
}

fn is_retryable_status(status: u16, retry_429: bool) -> bool {
    matches!(status, 408 | 500 | 502 | 503 | 504) || (retry_429 && status == 429)
}

fn is_retryable_ureq_error(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(_)
        | ureq::Error::Io(_)
        | ureq::Error::ConnectionFailed
        | ureq::Error::HostNotFound
        | ureq::Error::BodyStalled
        | ureq::Error::Protocol(_)
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::Tls(_) => true,
        ureq::Error::Rustls(inner) => !is_deterministic_cert_error(&inner.to_string()),
        _ => false,
    }
}

fn is_deterministic_cert_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("invalid peer certificate")
        || lower.contains("unknownissuer")
        || lower.contains("unknown issuer")
        || lower.contains("notvalidforname")
        || lower.contains("expired")
        || lower.contains("badsignature")
}

fn parse_short_retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let secs = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())?;
    (secs <= 10).then(|| Duration::from_secs(secs.max(1)))
}

fn extract_range_validator(headers: &ureq::http::HeaderMap) -> Option<String> {
    if let Some(etag) = headers
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("W/") && !s.starts_with("w/"))
    {
        return Some(etag.to_owned());
    }
    headers
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn reset_part_file(file: &mut fs::File, written: &mut u64, hasher: &mut Sha256) -> Result<()> {
    file.set_len(0).context("重置临时下载文件失败")?;
    file.seek(SeekFrom::Start(0))
        .context("定位临时下载文件失败")?;
    *written = 0;
    *hasher = Sha256::new();
    Ok(())
}

fn resolve_redirect_url(base: &ureq::http::Uri, location: &str) -> Result<String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_owned());
    }
    if location.starts_with('/') {
        let scheme = base.scheme_str().ok_or_else(|| anyhow!("缺少协议头"))?;
        let authority = base
            .authority()
            .map(|a| a.as_str())
            .ok_or_else(|| anyhow!("缺少主机头"))?;
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    bail!("不支持的相对重定向地址")
}

fn ensure_not_cancelled(cancel: Option<&CancelToken>) -> Result<()> {
    if let Some(token) = cancel {
        token.ensure_not_cancelled()?;
    }
    Ok(())
}

fn sleep_backoff(attempt: usize, retry: &RetryPolicy, cancel: Option<&CancelToken>) -> Result<()> {
    let shift = attempt.saturating_sub(1).min(5) as u32;
    let factor = 1u32.checked_shl(shift).unwrap_or(32);
    let base = retry
        .base_backoff
        .saturating_mul(factor)
        .min(retry.max_backoff);
    // Add 0-25% deterministic-free jitter to avoid synchronized reconnect bursts.
    let jitter_max = (base.as_millis() as u64) / 4;
    let jitter_ms = if jitter_max > 0 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64;
        nanos % (jitter_max + 1)
    } else {
        0
    };
    sleep_cancellable(base + Duration::from_millis(jitter_ms), cancel)
}

fn sleep_cancellable(total: Duration, cancel: Option<&CancelToken>) -> Result<()> {
    let mut remaining = total;
    while !remaining.is_zero() {
        ensure_not_cancelled(cancel)?;
        let step = remaining.min(CANCEL_POLL_INTERVAL);
        thread::sleep(step);
        remaining = remaining.saturating_sub(step);
    }
    ensure_not_cancelled(cancel)
}

fn sanitize_error_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw.trim();
    while let Some(idx) = rest.find("https://").or_else(|| rest.find("http://")) {
        out.push_str(&rest[..idx]);
        let url_slice = &rest[idx..];
        let end = url_slice
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '）' | '"' | '\'' | ',' | '，'))
            .unwrap_or(url_slice.len());
        let token = &url_slice[..end];
        if let Some((before_query, _)) = token.split_once('?') {
            out.push_str(before_query);
        } else {
            out.push_str(token);
        }
        rest = &url_slice[end..];
    }
    out.push_str(rest);
    out
}

struct PartFileGuard(Option<PathBuf>);

impl PartFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::test_support::ScratchDir;

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, Vec<(String, String)>) {
        let mut reader = BufReader::new(stream);
        let mut first = String::new();
        let _ = reader.read_line(&mut first);
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                }
            }
        }
        (first.trim().to_owned(), headers)
    }

    #[test]
    fn parse_content_range_validates_bounds_and_rejects_malformed() {
        assert_eq!(
            parse_content_range("bytes 10-19/20"),
            Some((10, 19, Some(20)))
        );
        assert_eq!(parse_content_range("BYTES 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("bytes 20-10/30"), None);
        assert_eq!(parse_content_range("bytes 10-20/20"), None);
        assert_eq!(parse_content_range("items 0-5/10"), None);
        assert_eq!(parse_content_range("bytes */20"), None);
    }

    #[test]
    fn format_error_chain_preserves_cause_and_strips_query_tokens() {
        let err = anyhow!(
            "请求失败：https://release-assets.githubusercontent.com/file.exe?sig=secret123&jwt=abc"
        )
        .context("无法下载更新安装包");
        let formatted = format_error_chain(&err);
        assert!(formatted.contains("无法下载更新安装包"));
        assert!(formatted.contains("https://release-assets.githubusercontent.com/file.exe"));
        assert!(!formatted.contains("secret123"));
        assert!(!formatted.contains("jwt="));
    }

    #[test]
    fn retries_transient_502_and_503_then_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                let n = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let resp = match n {
                    1 => {
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    2 => {
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    _ => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let policy = RedirectPolicy::Standard {
            require_https_non_loopback: true,
        };
        let url = format!("http://{addr}/ping");
        let resp = http_get_following_redirects_with_retry(
            &url,
            &policy,
            &[],
            &RetryPolicy::for_test(),
            None,
        )
        .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let _ = handle.join();
    }

    #[test]
    fn resumes_mid_stream_disconnect_with_range_206_and_hashes_accurately() {
        let dir = ScratchDir::new().unwrap();
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let split = 4_096usize;
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_srv = payload.clone();
        let saw_range = Arc::new(AtomicUsize::new(0));
        let saw_range_srv = Arc::clone(&saw_range);

        let handle = thread::spawn(move || {
            // Attempt 1: send first `split` bytes, then abruptly close TCP connection.
            {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload_srv[..split]);
                let _ = stream.flush();
            }
            // Attempt 2: verify Range & If-Range headers, send 206 with remaining bytes.
            {
                let (mut stream, _) = listener.accept().unwrap();
                let (_req_line, headers) = read_http_request(&mut stream);
                let range_ok = headers
                    .iter()
                    .any(|(k, v)| k == "range" && v == &format!("bytes={split}-"));
                let if_range_ok = headers
                    .iter()
                    .any(|(k, v)| k == "if-range" && v == "\"v1\"");
                if range_ok && if_range_ok {
                    saw_range_srv.fetch_add(1, Ordering::SeqCst);
                }
                let rem = &payload_srv[split..];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    rem.len(),
                    split,
                    payload_srv.len() - 1,
                    payload_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(rem);
                let _ = stream.flush();
            }
        });

        let dest = dir.path().join("asset.bin");
        let policy = RedirectPolicy::Standard {
            require_https_non_loopback: true,
        };
        let url = format!("http://{addr}/asset.bin");
        let info = download_file_resumable(
            &url,
            &dest,
            1024 * 1024,
            "测试文件",
            &policy,
            &[],
            &RetryPolicy::for_test(),
            None,
            &|_| {},
        )
        .unwrap();

        assert_eq!(saw_range.load(Ordering::SeqCst), 1);
        assert_eq!(info.bytes, payload.len() as u64);
        assert_eq!(info.sha256, expected_sha);
        assert_eq!(info.resumes, 1);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        let _ = handle.join();
    }

    #[test]
    fn falls_back_cleanly_when_server_ignores_range_and_returns_200() {
        let dir = ScratchDir::new().unwrap();
        let payload: Vec<u8> = b"full-payload-after-non-range-restart-0123456789".repeat(64);
        let split = 512usize;
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload_srv = payload.clone();

        let handle = thread::spawn(move || {
            // Attempt 1: partial body then premature close.
            {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload_srv[..split]);
                let _ = stream.flush();
            }
            // Attempt 2: server ignores Range and sends 200 OK with full payload.
            {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload_srv);
                let _ = stream.flush();
            }
        });

        let dest = dir.path().join("restart.bin");
        let policy = RedirectPolicy::Standard {
            require_https_non_loopback: true,
        };
        let url = format!("http://{addr}/restart.bin");
        let info = download_file_resumable(
            &url,
            &dest,
            1024 * 1024,
            "测试文件",
            &policy,
            &[],
            &RetryPolicy::for_test(),
            None,
            &|_| {},
        )
        .unwrap();

        assert_eq!(info.bytes, payload.len() as u64);
        assert_eq!(info.sha256, expected_sha);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        let _ = handle.join();
    }

    #[test]
    fn rejects_disallowed_redirect_host_immediately_without_retrying() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let resp = "HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/bad.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let allowed = vec!["127.0.0.1".to_owned()];
        let policy = RedirectPolicy::AllowHosts {
            allowed_hosts: &allowed,
            require_https: false,
        };
        let url = format!("http://{addr}/redirect");
        let err = http_get_following_redirects_with_retry(
            &url,
            &policy,
            &[],
            &RetryPolicy::for_test(),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("拒绝访问未授权的更新域名：evil.example.com")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let _ = handle.join();
    }
}
