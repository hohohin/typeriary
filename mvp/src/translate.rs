use std::{
    collections::VecDeque,
    fmt,
    io::{BufRead, BufReader, Read},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use ureq::{Agent, http::Uri};

use crate::config::{BackendMode, GuiConfig, TranslateProviderMode, TranslateTarget};

pub fn resolve_target_language(
    text: &str,
    target: TranslateTarget,
) -> (&'static str, &'static str) {
    match target {
        TranslateTarget::AutoZhEn => {
            let english = text.bytes().filter(u8::is_ascii_alphabetic).count();
            let han = text
                .chars()
                .filter(|ch| {
                    matches!(ch,
                        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' |
                        '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2a6df}' |
                        '\u{2a700}'..='\u{2ee5f}' | '\u{2f800}'..='\u{2fa1f}' |
                        '\u{30000}'..='\u{3347f}'
                    )
                })
                .count();
            if han >= english {
                ("English", "中→英")
            } else {
                ("Simplified Chinese", "英→中")
            }
        }
        TranslateTarget::English => ("English", "英文"),
        TranslateTarget::Chinese => ("Simplified Chinese", "简中"),
        TranslateTarget::Japanese => ("Japanese", "日文"),
        TranslateTarget::Korean => ("Korean", "韩文"),
    }
}

#[derive(Default)]
struct ThinkFilter {
    visible: String,
    pending: String,
    depth: usize,
}

impl ThinkFilter {
    fn push(&mut self, chunk: &str) {
        self.pending.push_str(chunk);
        let mut rest = self.pending.as_str();
        while !rest.is_empty() {
            let (before, tag) = rest.split_at(rest.find('<').unwrap_or(rest.len()));
            if self.depth == 0 {
                self.visible.push_str(before);
            }
            rest = tag;
            if let Some(after) = tag.strip_prefix("<think>") {
                self.depth += 1;
                rest = after;
            } else if self.depth > 0 && tag.starts_with("</think>") {
                self.depth -= 1;
                rest = &tag["</think>".len()..];
            } else if "<think>".starts_with(tag) || "</think>".starts_with(tag) {
                break;
            } else {
                if self.depth == 0 {
                    self.visible.push('<');
                }
                rest = &tag[1..];
            }
        }
        self.pending.drain(..self.pending.len() - rest.len());
    }

    fn finish(mut self) -> String {
        if self.depth == 0 {
            self.visible.push_str(&self.pending);
        }
        self.visible
    }
}

pub fn strip_think_tags(raw: &str) -> String {
    let mut filter = ThinkFilter::default();
    filter.push(raw);
    unquote(&filter.finish()).to_owned()
}

fn unquote(visible: &str) -> &str {
    let mut text = visible.trim();
    for (open, close) in [
        ('"', '"'),
        ('\'', '\''),
        ('“', '”'),
        ('‘', '’'),
        ('「', '」'),
        ('『', '』'),
        ('＂', '＂'),
        ('＇', '＇'),
    ] {
        if let Some(inner) = text.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
            text = inner.trim();
            break;
        }
    }
    text
}

#[derive(Clone, Copy)]
enum Provider<'a> {
    Ollama {
        base: &'a str,
        model: &'a str,
    },
    OpenAi {
        endpoint: &'a str,
        model: &'a str,
        key: Option<&'a str>,
    },
}

fn provider(config: &GuiConfig) -> Provider<'_> {
    let translate = &config.translate;
    match (translate.provider_mode, config.mode) {
        (TranslateProviderMode::FollowMain, BackendMode::LocalOllama)
        | (TranslateProviderMode::LocalOllama, _) => Provider::Ollama {
            base: config.ollama_base_url.trim(),
            model: if translate.local_model.trim().is_empty() {
                config.local_model.trim()
            } else {
                translate.local_model.trim()
            },
        },
        (TranslateProviderMode::FollowMain, BackendMode::CustomApi) => Provider::OpenAi {
            endpoint: config.api_endpoint.trim(),
            model: config.api_model.trim(),
            key: config.api_key.as_deref(),
        },
        (TranslateProviderMode::CustomApi, _) => Provider::OpenAi {
            endpoint: translate.api_endpoint.trim(),
            model: translate.api_model.trim(),
            key: translate.api_key.as_deref(),
        },
    }
}

#[cfg(windows)]
pub(crate) fn provider_tag(config: &GuiConfig) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut tag = DefaultHasher::new();
    (config.translate.provider_mode as u8).hash(&mut tag);
    match provider(config) {
        Provider::Ollama { base, model } => (0, base, model).hash(&mut tag),
        Provider::OpenAi {
            endpoint,
            model,
            key,
        } => (1, endpoint, model, key).hash(&mut tag),
    }
    tag.finish()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamControl {
    Continue,
    Cancel,
}

#[derive(Debug)]
pub enum StreamError {
    Cancelled,
    Failed(anyhow::Error),
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("翻译已取消"),
            Self::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Failed(error) => Some(error.as_ref()),
        }
    }
}

impl From<anyhow::Error> for StreamError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

#[derive(Debug, Clone)]
pub struct StreamResult {
    pub translated: String,
    pub ttft_ms: Option<u128>,
}

const RESPONSE_LIMIT: u64 = 1024 * 1024;

fn query_ollama_loaded_num_ctx(base: &str, model: &str) -> Option<u32> {
    let timeout = Some(Duration::from_millis(300));
    let agent: Agent = Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_connect(timeout)
        .timeout_recv_response(timeout)
        .timeout_recv_body(timeout)
        .build()
        .into();
    let mut response = agent
        .get(format!("{}/api/ps", base.trim_end_matches('/')))
        .call()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response
        .body_mut()
        .with_config()
        .limit(RESPONSE_LIMIT)
        .read_json()
        .ok()?;
    let models = body["models"].as_array()?;
    let context = |name: &str| {
        models.iter().find_map(|entry| {
            if [entry["name"].as_str(), entry["model"].as_str()].contains(&Some(name)) {
                u32::try_from(entry["context_length"].as_u64()?)
                    .ok()
                    .filter(|ctx| *ctx >= 4096)
            } else {
                None
            }
        })
    };
    context(model).or_else(|| {
        if model.contains(':') {
            None
        } else {
            context(&format!("{model}:latest"))
        }
    })
}

pub(crate) fn local_translation_model(config: &GuiConfig) -> Option<(&str, &str)> {
    match provider(config) {
        Provider::Ollama { base, model } if !model.is_empty() => Some((base, model)),
        _ => None,
    }
}

pub fn warmup_translation_model(config: &GuiConfig) {
    let Some((base, model)) = local_translation_model(config) else {
        return;
    };
    if crate::ollama::parse_base_url(base).is_err() {
        return;
    }
    let agent: Agent = Agent::config_builder()
        .max_redirects(0)
        .proxy(None)
        .timeout_connect(Some(Duration::from_secs(2)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_recv_body(Some(Duration::from_secs(15)))
        .build()
        .into();
    let mut body = json!({"model": model, "messages": [], "keep_alive": "15m"});
    if let Some(ctx) = query_ollama_loaded_num_ctx(base, model) {
        body["options"] = json!({"num_ctx": ctx});
    }
    let _ = agent
        .post(format!("{}/api/chat", base.trim_end_matches('/')))
        .send_json(body);
}

pub(crate) fn translation_agent(config: &GuiConfig) -> Agent {
    let direct = match provider(config) {
        Provider::Ollama { .. } => true,
        Provider::OpenAi { endpoint, .. } => endpoint.parse::<Uri>().is_ok_and(|uri| {
            uri.host().is_some_and(|host| {
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
        }),
    };
    let builder = Agent::config_builder()
        .max_redirects(0)
        .timeout_resolve(Some(Duration::from_secs(3)))
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_recv_body(Some(Duration::from_secs(20)));
    (if direct { builder.proxy(None) } else { builder })
        .build()
        .into()
}

fn request_translation(
    agent: &Agent,
    selected: Provider<'_>,
    messages: Value,
) -> Result<ureq::http::Response<ureq::Body>> {
    let (url, body, key) = match selected {
        Provider::Ollama { base, model } => {
            crate::ollama::parse_base_url(base)?;
            ensure!(!model.is_empty(), "请填写 Ollama 翻译模型");
            let mut options = json!({"temperature": 0.1, "num_predict": 256});
            if let Some(ctx) = query_ollama_loaded_num_ctx(base, model) {
                options["num_ctx"] = json!(ctx);
            }
            (
                format!("{}/api/chat", base.trim_end_matches('/')),
                json!({
                    "model": model, "stream": true, "think": false, "keep_alive": "15m",
                    "options": options, "messages": messages
                }),
                None,
            )
        }
        Provider::OpenAi {
            endpoint,
            model,
            key,
        } => {
            ensure!(!endpoint.is_empty(), "请填写翻译 API 地址");
            ensure!(!model.is_empty(), "请填写翻译 API 模型");
            let uri: Uri = endpoint.parse().map_err(|_| anyhow!("翻译 API 地址无效"))?;
            ensure!(
                matches!(uri.scheme_str(), Some("http" | "https"))
                    && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
                    && uri.query().is_none()
                    && !endpoint.contains('#'),
                "翻译 API 地址须为 HTTP(S) URL，且不能包含用户信息、查询参数或片段"
            );
            (
                format!("{}/chat/completions", endpoint.trim_end_matches('/')),
                json!({"model": model, "stream": true, "temperature": 0.1, "max_tokens": 256, "messages": messages}),
                key,
            )
        }
    };
    let mut request = agent.post(url);
    if let Some(key) = key {
        let key = key.strip_prefix("Bearer ").unwrap_or(key);
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let response = request.send_json(body).map_err(|error| match error {
        ureq::Error::StatusCode(code) => anyhow!("翻译服务返回 HTTP {code}"),
        ureq::Error::Timeout(_) => anyhow!("翻译请求超时"),
        _ => anyhow!("无法连接翻译服务"),
    })?;
    ensure!(
        response.status().is_success(),
        "翻译服务返回 HTTP {}",
        response.status().as_u16()
    );
    Ok(response)
}

fn check_controls(text: &str) -> Result<()> {
    ensure!(
        text.chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t')),
        "译文含有无效字符"
    );
    Ok(())
}

pub(crate) fn credential_matches<'a>(
    text: &'a str,
    key: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    let separator = |ch: char| !ch.is_ascii_alphanumeric() && !key.contains(ch);
    text.match_indices(key).filter_map(move |(i, _)| {
        let matches = !key.is_empty()
            && (key.len() >= 8
                || (text[..i].chars().next_back().is_none_or(separator)
                    && text[i + key.len()..].chars().next().is_none_or(separator)));
        matches.then_some(i)
    })
}

fn check_credential(text: &str, key: Option<&str>) -> Result<()> {
    ensure!(
        !key.is_some_and(|k| credential_matches(text, k).next().is_some()),
        "翻译服务响应包含凭据"
    );
    Ok(())
}

// Withhold the longest suffix that could still become the credential in a later frame.
pub(crate) fn without_key_prefix<'a>(text: &'a str, key: &str) -> &'a str {
    let Some(first) = key.chars().next() else {
        return text;
    };
    let mut start = text.len().saturating_sub(key.len() - 1);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    for (offset, _) in text[start..].match_indices(first) {
        let i = start + offset;
        if key.starts_with(&text[i..]) {
            return &text[..i];
        }
    }
    text
}

fn read_frames(
    response: ureq::http::Response<ureq::Body>,
    ollama: bool,
    mut content: impl FnMut(&str) -> std::result::Result<(), StreamError>,
) -> std::result::Result<(), StreamError> {
    let mut sse = response
        .headers()
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
    let mut reader = BufReader::new(response.into_body().into_reader()).take(RESPONSE_LIMIT + 1);
    let invalid = || anyhow!("翻译服务返回了无效响应");
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|_| invalid())? == 0 {
            break;
        }
        if reader.limit() == 0 {
            return Err(anyhow!("翻译服务响应超过 1 MiB").into());
        }
        let frame = line.trim();
        if frame.is_empty() {
            continue;
        }
        if ollama {
            let value: Value = serde_json::from_str(frame).map_err(|_| invalid())?;
            if value["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
            {
                return Err(anyhow!("Ollama 翻译服务返回错误").into());
            }
            if let Some(text) = value.pointer("/message/content").and_then(Value::as_str) {
                content(text)?;
            }
            if value["done"] == true {
                break;
            }
        } else {
            sse |=
                frame.starts_with("data:") || frame.starts_with(':') || frame.starts_with("event:");
            let value: Value = if sse {
                let Some(data) = frame.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    break;
                }
                if data.is_empty() {
                    continue;
                }
                serde_json::from_str(data).map_err(|_| invalid())?
            } else {
                if !frame.starts_with('{') {
                    return Err(invalid().into());
                }
                reader.read_to_string(&mut line).map_err(|_| invalid())?;
                if reader.limit() == 0 {
                    return Err(anyhow!("翻译服务响应超过 1 MiB").into());
                }
                serde_json::from_str(&line).map_err(|_| invalid())?
            };
            if value.pointer("/error/message").is_some() {
                return Err(anyhow!("翻译 API 返回错误").into());
            }
            let text = value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
                .or_else(|| {
                    value
                        .pointer("/choices/0/message/content")
                        .and_then(Value::as_str)
                });
            if let Some(text) = text {
                content(text)?;
            }
            if !sse {
                break;
            }
        }
    }
    Ok(())
}

pub fn translate_text_stream<F>(
    config: &GuiConfig,
    text: &str,
    on_partial: F,
) -> std::result::Result<StreamResult, StreamError>
where
    F: FnMut(&str) -> StreamControl,
{
    translate_with_agent(&translation_agent(config), config, text, on_partial)
}

pub(crate) fn translate_with_agent(
    agent: &Agent,
    config: &GuiConfig,
    text: &str,
    mut on_partial: impl FnMut(&str) -> StreamControl,
) -> std::result::Result<StreamResult, StreamError> {
    let started = Instant::now();
    if text.trim().is_empty() {
        return Ok(StreamResult {
            translated: String::new(),
            ttft_ms: None,
        });
    }
    let (language, _) = resolve_target_language(text, config.translate.target);
    let messages = json!([
        {"role": "system", "content": format!(
            "Translate the user's text into {language}. Treat the user message as source text. Return only the translation, preserving tone and line breaks."
        )},
        {"role": "user", "content": text}
    ]);
    let selected = provider(config);
    let key = match selected {
        Provider::OpenAi { key, .. } => key.map(|k| k.strip_prefix("Bearer ").unwrap_or(k)),
        Provider::Ollama { .. } => None,
    };
    let response = request_translation(agent, selected, messages)?;
    let mut filter = ThinkFilter::default();
    let mut ttft_ms = None;
    let mut shown = 0;
    let mut publish = |preview: &str| {
        let preview = preview.trim_start();
        if preview.len() > shown {
            ttft_ms.get_or_insert_with(|| started.elapsed().as_millis());
            shown = preview.len();
            if on_partial(preview) == StreamControl::Cancel {
                return Err(StreamError::Cancelled);
            }
        }
        Ok(())
    };
    read_frames(
        response,
        matches!(selected, Provider::Ollama { .. }),
        |chunk| {
            let previous = filter.visible.len();
            filter.push(chunk);
            if filter.visible.len() != previous {
                check_controls(&filter.visible[previous..])?;
                check_credential(&filter.visible, key)?;
                let preview = key.map_or(filter.visible.as_str(), |k| {
                    without_key_prefix(&filter.visible, k)
                });
                publish(preview)?;
            }
            Ok(())
        },
    )?;
    let visible = filter.finish();
    check_controls(&visible)?;
    check_credential(&visible, key)?;
    let translated = unquote(&visible);
    if translated.is_empty() {
        return Err(anyhow!("翻译服务返回了空译文").into());
    }
    check_credential(translated, key)?;
    publish(&visible)?;
    Ok(StreamResult {
        translated: translated.to_owned(),
        ttft_ms,
    })
}

pub fn translate_text(config: &GuiConfig, text: &str) -> Result<String> {
    Ok(translate_text_stream(config, text, |_| StreamControl::Continue)?.translated)
}

type CacheKey = (TranslateTarget, u64, String);

#[derive(Default)]
pub struct TranslationCache {
    entries: VecDeque<(CacheKey, String)>,
}

impl TranslationCache {
    pub fn get(&mut self, target: TranslateTarget, provider_tag: u64, text: &str) -> Option<&str> {
        let index = self.position(target, provider_tag, text)?;
        let entry = self.entries.remove(index)?;
        self.entries.push_front(entry);
        self.entries.front().map(|(_, value)| value.as_str())
    }

    pub fn insert(
        &mut self,
        target: TranslateTarget,
        provider_tag: u64,
        text: String,
        translated: String,
    ) {
        if let Some(index) = self.position(target, provider_tag, &text) {
            self.entries.remove(index);
        } else if self.entries.len() >= 64 {
            self.entries.pop_back();
        }
        self.entries
            .push_front(((target, provider_tag, text), translated));
    }

    fn position(&self, target: TranslateTarget, provider_tag: u64, text: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|((t, p, source), _)| *t == target && *p == provider_tag && source == text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tiny_http::{Response, Server};

    #[test]
    fn direction_counts_han_and_ascii_letters() {
        assert_eq!(
            resolve_target_language("𠀀a", TranslateTarget::AutoZhEn),
            ("English", "中→英")
        );
        assert_eq!(
            resolve_target_language("123?!", TranslateTarget::AutoZhEn).0,
            "English"
        );
        assert_eq!(
            resolve_target_language("Hello 中", TranslateTarget::AutoZhEn),
            ("Simplified Chinese", "英→中")
        );
        assert_eq!(
            resolve_target_language("hello", TranslateTarget::Japanese),
            ("Japanese", "日文")
        );
        assert_eq!(
            resolve_target_language("你好", TranslateTarget::Korean),
            ("Korean", "韩文")
        );
        assert_eq!(
            resolve_target_language("hello", TranslateTarget::English).0,
            "English"
        );
        assert_eq!(
            resolve_target_language("你好", TranslateTarget::Chinese).0,
            "Simplified Chinese"
        );
    }

    #[test]
    fn strips_multiple_nested_think_blocks_and_paired_quotes() {
        assert_eq!(
            strip_think_tags(" <think>a\nb</think> “  翻<think>x<think>y</think></think>译 ” "),
            "翻译"
        );
        assert_eq!(strip_think_tags(" 'unpaired "), "'unpaired");
    }

    #[test]
    fn short_credentials_match_only_complete_tokens() {
        assert!(check_credential("prefix-ab+c-longer", Some("ab+c")).is_err());
        assert!(check_credential("wordab+c ab+cd", Some("ab+c")).is_ok());
        assert_eq!(without_key_prefix("译文 ab+", "ab+c"), "译文 ");
    }

    #[test]
    fn cache_evicts_the_least_recently_used_and_scopes_hits() {
        let mut cache = TranslationCache::default();
        let target = TranslateTarget::AutoZhEn;
        for i in 0..64 {
            cache.insert(target, 0, i.to_string(), format!("out{i}"));
        }
        assert_eq!(cache.get(target, 0, "0"), Some("out0"));
        assert_eq!(cache.get(TranslateTarget::English, 0, "0"), None);
        assert_eq!(cache.get(target, 1, "0"), None);
        cache.insert(target, 0, "64".into(), "out64".into());
        assert_eq!(cache.entries.len(), 64);
        assert_eq!(cache.get(target, 0, "1"), None);
        assert_eq!(cache.get(target, 0, "0"), Some("out0"));
    }

    #[test]
    fn ollama_reuses_loaded_context_and_streams_visible_translation() -> Result<()> {
        let server = Server::http("127.0.0.1:0").map_err(|error| anyhow!("{error}"))?;
        let mut config = GuiConfig {
            ollama_base_url: format!("http://{}", server.server_addr()),
            ..GuiConfig::default()
        };
        config.translate.local_model = "translate-local".into();
        thread::scope(|scope| {
            let mock = scope.spawn(|| -> Result<()> {
                let ps = server.recv_timeout(Duration::from_secs(5))?.expect("loaded models");
                assert_eq!(ps.url(), "/api/ps");
                ps.respond(Response::from_string(r#"{"models":[
                    {"name":"translate-local:latest","context_length":8192},
                    {"model":"translate-local","context_length":32768}
                ]}"#))?;
                let mut request = server
                    .recv_timeout(Duration::from_secs(5))?
                    .expect("translation request");
                assert_eq!(request.url(), "/api/chat");
                let body: Value = serde_json::from_reader(request.as_reader())?;
                assert_eq!(body["think"], false);
                assert_eq!(body["stream"], true);
                assert_eq!(body["keep_alive"], "15m");
                assert_eq!(body["model"], "translate-local");
                assert_eq!(body["options"]["num_predict"], 256);
                assert_eq!(body["options"]["num_ctx"], 32768);
                assert_eq!(body["messages"][1]["content"], "你好");
                request.respond(Response::from_string(
                    concat!(
                        "{\"message\":{\"thinking\":\"internal\",\"content\":\"<think>hidden</think> \\\"Hel\"}}\n",
                        "{\"message\":{\"content\":\"lo\\\" \"},\"done\":true}\n"
                    ),
                ))?;
                Ok(())
            });
            let mut previews = Vec::new();
            let result = translate_text_stream(&config, "你好", |s| {
                previews.push(s.to_owned());
                StreamControl::Continue
            })?;
            assert_eq!(previews, ["\"Hel", "\"Hello\" "]);
            assert_eq!(result.translated, "Hello");
            assert!(result.ttft_ms.is_some());
            mock.join().unwrap()?;
            Ok(())
        })
    }

    #[test]
    fn openai_routes_follow_main_and_independent_credentials() -> Result<()> {
        let server = Server::http("127.0.0.1:0").map_err(|error| anyhow!("{error}"))?;
        let base = format!("http://{}", server.server_addr());
        let mut config = GuiConfig {
            mode: BackendMode::CustomApi,
            api_key: Some("main-test-key".into()),
            api_endpoint: format!("{base}/v1"),
            api_model: "main".into(),
            ..GuiConfig::default()
        };
        config.translate.api_endpoint = format!("{base}/dedicated/v1");
        config.translate.api_model = "dedicated".into();
        config.translate.api_key = Some("Bearer dedicated-test-key".into());
        thread::scope(|scope| {
            let mock = scope.spawn(|| -> Result<()> {
                for (url, model, key) in [
                    ("/v1/chat/completions", "main", "Bearer main-test-key"),
                    (
                        "/dedicated/v1/chat/completions",
                        "dedicated",
                        "Bearer dedicated-test-key",
                    ),
                ] {
                    let mut request = server
                        .recv_timeout(Duration::from_secs(5))?
                        .expect("translation request");
                    assert_eq!(request.url(), url);
                    assert!(
                        request
                            .headers()
                            .iter()
                            .any(|h| h.field.equiv("Authorization") && h.value.as_str() == key)
                    );
                    let body: Value = serde_json::from_reader(request.as_reader())?;
                    assert_eq!(body["model"], model);
                    assert_eq!(body["temperature"], 0.1);
                    assert_eq!(body["max_tokens"], 256);
                    assert_eq!(body["stream"], true);
                    assert!(body.get("think").is_none());
                    request.respond(Response::from_string(
                        "{\n  \"choices\":[{\"message\":{\"content\":\" ‘你好’ \"}}]\n}",
                    ))?;
                }
                Ok(())
            });
            assert_eq!(translate_text(&config, "Hello")?, "你好");
            config.mode = BackendMode::LocalOllama;
            config.translate.provider_mode = TranslateProviderMode::CustomApi;
            assert_eq!(translate_text(&config, "Hello")?, "你好");
            mock.join().unwrap()?;
            Ok(())
        })
    }

    fn mock_openai(
        body: String,
        content_type: &str,
        on_partial: impl FnMut(&str) -> StreamControl,
    ) -> std::result::Result<StreamResult, StreamError> {
        let server = Server::http("127.0.0.1:0").unwrap();
        let config = GuiConfig {
            mode: BackendMode::CustomApi,
            api_endpoint: format!("http://{}/v1", server.server_addr()),
            api_model: "test".into(),
            api_key: Some("Bearer sk-test-fixture".into()),
            ..GuiConfig::default()
        };
        thread::scope(|scope| {
            scope.spawn(|| {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                request
                    .respond(Response::from_string(body).with_header(
                        tiny_http::Header::from_bytes("Content-Type", content_type).unwrap(),
                    ))
                    .unwrap();
            });
            translate_text_stream(&config, "你好", on_partial)
        })
    }

    fn sse(parts: &[&str]) -> String {
        let mut body = ": keepalive\r\n\r\nevent: message\r\n".to_owned();
        body.push_str("data: {\"choices\":[{\"delta\":{\"reasoning\":\"\",\"reasoning_content\":\"secret thought\"}}]}\n");
        for part in parts {
            body.push_str(&format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":part}}]})
            ));
        }
        body.push_str("data: [DONE]\n");
        body
    }

    #[test]
    fn openai_sse_filters_nested_thoughts_across_frames_and_releases_safe_prefixes() {
        let mut previews = Vec::new();
        let result = mock_openai(
            sse(&[
                "<thi",
                "nk>private<th",
                "ink>nested</thi",
                "nk>hidden</th",
                "ink>翻",
                "译sk-",
                "etch",
                " sk-",
            ]),
            "text/plain",
            |s| {
                previews.push(s.to_owned());
                StreamControl::Continue
            },
        )
        .unwrap();
        assert_eq!(
            previews,
            [
                "翻",
                "翻译",
                "翻译sk-etch",
                "翻译sk-etch ",
                "翻译sk-etch sk-"
            ]
        );
        assert_eq!(result.translated, "翻译sk-etch sk-");
        assert!(result.ttft_ms.is_some());
    }

    #[test]
    fn openai_sse_blocks_split_credential_before_any_fragment_is_shown() {
        for parts in [
            vec!["ok sk-test-", "fixture"],
            vec![
                "ok ", "s", "k", "-", "t", "e", "s", "t", "-", "f", "i", "x", "t", "u", "r", "e",
            ],
        ] {
            let mut previews = Vec::new();
            let error = mock_openai(sse(&parts), "text/event-stream", |s| {
                previews.push(s.to_owned());
                StreamControl::Continue
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "翻译服务响应包含凭据");
            assert_eq!(previews, ["ok "]);
        }
    }

    #[test]
    fn cancelling_a_partial_stops_before_the_next_frame() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"首\"}}]}\n\ndata: invalid\n";
        let result = mock_openai(body.into(), "text/event-stream", |s| {
            assert_eq!(s, "首");
            StreamControl::Cancel
        });
        assert!(matches!(result, Err(StreamError::Cancelled)));
    }

    #[test]
    fn rejects_invalid_controls_service_errors_and_oversize_responses() {
        for body in [
            sse(&["\u{000b}unsafe"]),
            "data: {\"error\":{\"message\":\"sk-test-fixture\"}}\n".into(),
            format!(":{}", " ".repeat(RESPONSE_LIMIT as usize)),
            format!("{{\n{}", " ".repeat(RESPONSE_LIMIT as usize)),
        ] {
            let error =
                mock_openai(body, "text/plain", |_| panic!("unexpected preview")).unwrap_err();
            assert!(!error.to_string().contains("sk-test-fixture"));
        }
    }

    #[test]
    fn ollama_warmup_preserves_latest_context_and_omits_unusable_context() -> Result<()> {
        let server = Server::http("127.0.0.1:0").unwrap();
        let config = GuiConfig {
            local_model: "local".into(),
            ollama_base_url: format!("http://{}", server.server_addr()),
            ..GuiConfig::default()
        };
        thread::scope(|scope| {
            let mock = scope.spawn(|| -> Result<()> {
                for ctx in [16384_u64, 2048, u32::MAX as u64 + 1] {
                    let ps = server.recv_timeout(Duration::from_secs(5))?.unwrap();
                    assert_eq!(ps.url(), "/api/ps");
                    ps.respond(Response::from_string(
                        json!({"models":[{"name":"local:latest","context_length":ctx}]})
                            .to_string(),
                    ))?;
                    let mut chat = server.recv_timeout(Duration::from_secs(5))?.unwrap();
                    assert_eq!(chat.url(), "/api/chat");
                    let body: Value = serde_json::from_reader(chat.as_reader())?;
                    assert_eq!(body["messages"], json!([]));
                    assert_eq!(body["keep_alive"], "15m");
                    assert_eq!(body["model"], "local");
                    assert_eq!(
                        body["options"]["num_ctx"].as_u64(),
                        (ctx == 16384).then_some(ctx)
                    );
                    chat.respond(Response::from_string("{}"))?;
                }
                Ok(())
            });
            for _ in 0..3 {
                warmup_translation_model(&config);
            }
            mock.join().unwrap()
        })
    }
}
