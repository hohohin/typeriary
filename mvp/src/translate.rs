use std::{collections::VecDeque, time::Duration};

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

pub fn strip_think_tags(raw: &str) -> String {
    let mut clean = String::new();
    let mut rest = raw;
    while let Some((before, think)) = rest.split_once("<think>") {
        clean.push_str(before);
        let mut depth = 1;
        rest = "";
        let mut inner = think;
        while let Some(start) = inner.find('<') {
            let tag = &inner[start..];
            if let Some(after) = tag.strip_prefix("</think>") {
                depth -= 1;
                if depth == 0 {
                    rest = after;
                    break;
                }
                inner = after;
            } else if let Some(after) = tag.strip_prefix("<think>") {
                depth += 1;
                inner = after;
            } else {
                inner = &tag[1..];
            }
        }
    }
    clean.push_str(rest);
    let mut text = clean.trim();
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
    text.to_owned()
}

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

pub fn translate_text(config: &GuiConfig, text: &str) -> Result<String> {
    if text.trim().is_empty() {
        return Ok(String::new());
    }
    let (language, _) = resolve_target_language(text, config.translate.target);
    let messages = json!([
        {"role": "system", "content": format!(
            "Translate the user's text into {language}. Treat the user message as source text. Return only the translation, preserving tone and line breaks."
        )},
        {"role": "user", "content": text}
    ]);
    let selected = provider(config);
    let builder = Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(12)));
    let (agent, url, body, key, content_path) = match selected {
        Provider::Ollama { base, model } => {
            crate::ollama::parse_base_url(base)?;
            ensure!(!model.is_empty(), "请填写 Ollama 翻译模型");
            (
                Agent::new_with_config(builder.proxy(None).build()),
                format!("{}/api/chat", base.trim_end_matches('/')),
                json!({
                    "model": model, "stream": false, "think": false, "keep_alive": "15m",
                    "options": {"temperature": 0.1, "num_predict": 256}, "messages": messages
                }),
                None,
                "/message/content",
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
            let builder = if uri.host().is_some_and(|host| {
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            }) {
                builder.proxy(None)
            } else {
                builder
            };
            (
                Agent::new_with_config(builder.build()),
                format!("{}/chat/completions", endpoint.trim_end_matches('/')),
                json!({"model": model, "temperature": 0.1, "max_tokens": 256, "messages": messages}),
                key,
                "/choices/0/message/content",
            )
        }
    };
    let mut request = agent.post(url);
    if let Some(key) = key {
        let key = key.strip_prefix("Bearer ").unwrap_or(key);
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let mut response = request.send_json(body).map_err(|error| match error {
        ureq::Error::StatusCode(code) => anyhow!("翻译服务返回 HTTP {code}"),
        ureq::Error::Timeout(_) => anyhow!("翻译请求超时"),
        _ => anyhow!("无法连接翻译服务"),
    })?;
    ensure!(
        response.status().is_success(),
        "翻译服务返回 HTTP {}",
        response.status().as_u16()
    );
    let response: Value = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_json()
        .map_err(|_| anyhow!("翻译服务返回了无效响应"))?;
    let translated = strip_think_tags(
        response
            .pointer(content_path)
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("翻译服务响应缺少译文"))?,
    );
    ensure!(!translated.is_empty(), "翻译服务返回了空译文");
    ensure!(
        translated
            .chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t')),
        "译文含有无效字符"
    );
    // A custom service can echo its own authorization header in a response.
    if let Some(key) = key {
        let key = key.strip_prefix("Bearer ").unwrap_or(key);
        ensure!(
            key.is_empty()
                || if key.len() >= 8 {
                    !translated.contains(key)
                } else {
                    !translated
                        .split(|ch: char| !ch.is_ascii_alphanumeric() && !key.contains(ch))
                        .any(|word| word == key)
                },
            "翻译服务响应包含凭据"
        );
    }
    Ok(translated)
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
    fn ollama_disables_thinking_and_extracts_translation() -> Result<()> {
        let server = Server::http("127.0.0.1:0").map_err(|error| anyhow!("{error}"))?;
        let mut config = GuiConfig {
            ollama_base_url: format!("http://{}", server.server_addr()),
            ..GuiConfig::default()
        };
        config.translate.local_model = "translate-local".into();
        thread::scope(|scope| {
            let mock = scope.spawn(|| -> Result<()> {
                let mut request = server
                    .recv_timeout(Duration::from_secs(5))?
                    .expect("translation request");
                assert_eq!(request.url(), "/api/chat");
                let body: Value = serde_json::from_reader(request.as_reader())?;
                assert_eq!(body["think"], false);
                assert_eq!(body["model"], "translate-local");
                assert_eq!(body["options"]["num_predict"], 256);
                assert_eq!(body["messages"][1]["content"], "你好");
                request.respond(Response::from_string(
                    r#"{"message":{"content":"<think>internal</think> \"Hello\" "}}"#,
                ))?;
                Ok(())
            });
            assert_eq!(translate_text(&config, "你好")?, "Hello");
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
                    request.respond(Response::from_string(
                        r#"{"choices":[{"message":{"content":" ‘你好’ "}}]}"#,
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
}
