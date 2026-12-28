use crate::{
    core::{ContextSnapshot, SensorError},
    privacy::process_basename,
};
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

pub const CONTEXT_QUERY_BUDGET: Duration = Duration::from_millis(50);
const CONTEXT_TTL: Duration = Duration::from_millis(500);
const APP_SESSION: &str = "[App-Session]";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Target {
    PeerName,
    FileName,
    TabTitle,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TitleRole {
    TitleBar,
    Group,
    Pane,
    ToolBar,
    Text,
    Header,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TitleNode {
    pub(crate) role: TitleRole,
    pub(crate) automation_id: Option<String>,
}

type TitlePath = Vec<TitleNode>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleConfig {
    process_names: Vec<String>,
    target: Target,
    title_regex: Option<String>,
    #[serde(default)]
    title_bar_paths: Vec<TitlePath>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    blocked_processes: Vec<String>,
    rules: Vec<RuleConfig>,
}

#[derive(Clone)]
struct Rule {
    target: Target,
    title_regex: Option<Regex>,
    paths: Arc<[TitlePath]>,
}

#[derive(Clone)]
pub struct Adapters {
    rules: HashMap<String, Rule>,
    pub blocked_processes: Vec<String>,
}

impl Adapters {
    pub fn built_in() -> Result<Self, SensorError> {
        Self::from_json(include_str!("../adapters.example.json"))
    }

    pub fn from_json(json: &str) -> Result<Self, SensorError> {
        let config: Config = serde_json::from_str(json)?;
        let mut rules = HashMap::new();
        for rule in config.rules {
            let title_regex = rule.title_regex.as_deref().map(Regex::new).transpose()?;
            if let Some(regex) = &title_regex
                && !regex.capture_names().flatten().any(|name| name == "name")
            {
                return Err(invalid("title_regex requires a named capture called name"));
            }
            for path in &rule.title_bar_paths {
                validate_path(path)?;
            }
            let paths: Arc<[TitlePath]> = rule.title_bar_paths.into();
            for name in rule.process_names {
                let name = process_basename(&name);
                if name.is_empty() || rules.contains_key(&name) {
                    return Err(invalid("process names must be nonempty and unique"));
                }
                rules.insert(
                    name,
                    Rule {
                        target: rule.target,
                        title_regex: title_regex.clone(),
                        paths: Arc::clone(&paths),
                    },
                );
            }
        }
        Ok(Self {
            rules,
            blocked_processes: config.blocked_processes,
        })
    }
}

fn invalid(message: &str) -> SensorError {
    io::Error::new(io::ErrorKind::InvalidData, message).into()
}

fn validate_path(path: &[TitleNode]) -> Result<(), SensorError> {
    let [first, middle @ .., last] = path else {
        return Err(invalid(
            "a title path requires a title bar and a terminal label",
        ));
    };
    if path.len() > 6
        || first.role != TitleRole::TitleBar
        || !matches!(last.role, TitleRole::Text | TitleRole::Header)
        || !middle.iter().all(|node| {
            matches!(
                node.role,
                TitleRole::Group | TitleRole::Pane | TitleRole::ToolBar
            )
        })
        || !path[1..].iter().all(|node| {
            node.automation_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
        })
    {
        return Err(invalid(
            "a title path must stay inside HWND > TitleBar and use exact AutomationIds",
        ));
    }
    Ok(())
}

pub(crate) struct TitleRequest {
    pub(crate) window_id: u64,
    pub(crate) process_id: u32,
    pub(crate) paths: Arc<[TitlePath]>,
    pub(crate) deadline: Instant,
    pub(crate) reply: SyncSender<Option<String>>,
}

struct CachedTitle {
    process_id: u32,
    window_title: String,
    expires: Instant,
    label: String,
}

pub(crate) struct ContextResolver {
    adapters: Adapters,
    requests: SyncSender<TitleRequest>,
    cache: HashMap<u64, CachedTitle>,
}

impl ContextResolver {
    pub(crate) fn new(adapters: Adapters) -> (Self, Receiver<TitleRequest>) {
        let (requests, receiver) = mpsc::sync_channel(1);
        (
            Self {
                adapters,
                requests,
                cache: HashMap::new(),
            },
            receiver,
        )
    }

    pub(crate) fn resolve(&mut self, context: &mut ContextSnapshot, refresh_peer: bool) {
        let Some(rule) = self.adapters.rules.get(&context.process_name) else {
            let title = if context.process_name == "notepad.exe" {
                context.window_title.trim_start_matches('*')
            } else {
                &context.window_title
            };
            context.session_label = nonempty(title).unwrap_or(APP_SESSION).to_owned();
            return;
        };
        let title_name = rule
            .title_regex
            .as_ref()
            .and_then(|regex| regex.captures(&context.window_title))
            .and_then(|captures| captures.name("name"))
            .and_then(|name| nonempty(name.as_str()));
        let (label, resolved) = if let Some(name) = title_name {
            (name.to_owned(), true)
        } else if rule.paths.is_empty() {
            (APP_SESSION.to_owned(), false)
        } else {
            let now = Instant::now();
            self.cache.retain(|_, entry| now < entry.expires);
            let match_cached = self.cache.get(&context.window_id).filter(|entry| {
                entry.process_id == context.process_id
                    && entry.window_title == context.window_title
                    && !(refresh_peer && rule.target == Target::PeerName)
            });
            let label = if let Some(entry) = match_cached {
                entry.label.clone()
            } else {
                let label = self
                    .query(context, &rule.paths)
                    .unwrap_or_else(|| APP_SESSION.to_owned());
                self.cache.insert(
                    context.window_id,
                    CachedTitle {
                        process_id: context.process_id,
                        window_title: context.window_title.clone(),
                        expires: Instant::now() + CONTEXT_TTL,
                        label: label.clone(),
                    },
                );
                label
            };
            let resolved = label != APP_SESSION;
            (label, resolved)
        };
        if resolved {
            let field = match rule.target {
                Target::PeerName => &mut context.peer_name,
                Target::FileName => &mut context.file_name,
                Target::TabTitle => &mut context.tab_title,
            };
            *field = Some(label.clone());
        }
        context.session_label = label;
    }

    fn query(&self, context: &ContextSnapshot, paths: &Arc<[TitlePath]>) -> Option<String> {
        let deadline = Instant::now() + CONTEXT_QUERY_BUDGET;
        let (reply, response) = mpsc::sync_channel(1);
        self.requests
            .try_send(TitleRequest {
                window_id: context.window_id,
                process_id: context.process_id,
                paths: Arc::clone(paths),
                deadline,
                reply,
            })
            .ok()?;
        let answer = response
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()?;
        if Instant::now() >= deadline {
            return None;
        }
        answer.and_then(|name| nonempty(&name).map(str::to_owned))
    }
}

fn nonempty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn snapshot(process: &str, title: &str) -> ContextSnapshot {
        ContextSnapshot {
            process_name: process.into(),
            window_title: title.into(),
            window_id: 7,
            process_id: 9,
            ..ContextSnapshot::default()
        }
    }

    #[test]
    fn default_rules_match_chat_peer_ide_file_and_browser_tab() {
        let (mut resolver, _worker) = ContextResolver::new(Adapters::built_in().unwrap());
        for (process, title, name, field) in [
            ("wechat.exe", "项目群 - 微信", "项目群", Target::PeerName),
            ("feishu.exe", "设计组 — 飞书", "设计组", Target::PeerName),
            ("dingtalk.exe", "团队 - 钉钉", "团队", Target::PeerName),
            (
                "code.exe",
                "main.rs - project - Visual Studio Code",
                "main.rs",
                Target::FileName,
            ),
            (
                "cursor.exe",
                "● mod.rs - project - Cursor",
                "mod.rs",
                Target::FileName,
            ),
            (
                "chrome.exe",
                "Example Domain - Google Chrome",
                "Example Domain",
                Target::TabTitle,
            ),
            (
                "msedge.exe",
                "Example Domain - Microsoft Edge",
                "Example Domain",
                Target::TabTitle,
            ),
        ] {
            let mut context = snapshot(process, title);
            resolver.resolve(&mut context, false);
            let context_field = match field {
                Target::PeerName => context.peer_name,
                Target::FileName => context.file_name,
                Target::TabTitle => context.tab_title,
            };
            assert_eq!(context_field.as_deref(), Some(name));
            assert_eq!(context.session_label, name);
        }
    }

    #[test]
    fn stale_title_node_falls_back_and_is_cached_by_hwnd_and_pid() {
        let (mut resolver, worker) = ContextResolver::new(Adapters::built_in().unwrap());
        let server = thread::spawn(move || {
            for (pid, title) in [(9, None), (11, Some("新群".to_owned()))] {
                let request = worker.recv().unwrap();
                assert_eq!(request.window_id, 7);
                assert_eq!(request.process_id, pid);
                assert_eq!(request.paths[0][0].role, TitleRole::TitleBar);
                let _ = request.reply.send(title);
            }
        });
        let mut first = snapshot("wechat.exe", "微信");
        resolver.resolve(&mut first, false);
        assert_eq!(first.session_label, APP_SESSION);
        assert!(first.peer_name.is_none());
        let mut cached = snapshot("wechat.exe", "微信");
        resolver.resolve(&mut cached, false);
        assert_eq!(cached.session_label, APP_SESSION);

        let mut reused = snapshot("wechat.exe", "微信");
        reused.process_id = 11;
        resolver.resolve(&mut reused, false);
        assert_eq!(reused.peer_name.as_deref(), Some("新群"));
        server.join().unwrap();
    }

    #[test]
    fn pending_query_expires_at_the_50ms_budget_and_late_reply_is_discarded() {
        let (mut resolver, worker) = ContextResolver::new(Adapters::built_in().unwrap());
        let mut context = snapshot("feishu.exe", "飞书");
        let start = Instant::now();
        resolver.resolve(&mut context, false);
        assert!(start.elapsed() >= CONTEXT_QUERY_BUDGET);
        assert_eq!(context.session_label, APP_SESSION);
        let late_request = worker.try_recv().unwrap();
        assert!(late_request.deadline <= Instant::now());
        assert!(late_request.reply.send(Some("late title".into())).is_err());
    }

    #[test]
    fn potential_chat_clear_rechecks_the_peer_before_using_a_cached_title() {
        let (mut resolver, worker) = ContextResolver::new(Adapters::built_in().unwrap());
        let server = thread::spawn(move || {
            for name in ["原群", "新群"] {
                let request = worker.recv().unwrap();
                let _ = request.reply.send(Some(name.to_owned()));
            }
        });
        let mut first = snapshot("wechat.exe", "微信");
        resolver.resolve(&mut first, false);
        assert_eq!(first.peer_name.as_deref(), Some("原群"));
        let mut cleared = snapshot("wechat.exe", "微信");
        resolver.resolve(&mut cleared, true);
        assert_eq!(cleared.peer_name.as_deref(), Some("新群"));
        assert!(!first.same_session_key(&cleared));
        server.join().unwrap();
    }

    #[test]
    fn configuration_cannot_traverse_message_lists_or_use_unanchored_paths() {
        for path in [
            r#"[{"role":"pane","automation_id":"Main"},{"role":"text","automation_id":"Message"}]"#,
            r#"[{"role":"title_bar"},{"role":"list_item","automation_id":"Messages"},{"role":"text","automation_id":"Message"}]"#,
            r#"[{"role":"title_bar"},{"role":"text"}]"#,
        ] {
            let json = format!(
                r#"{{"rules":[{{"process_names":["wechat.exe"],"target":"peer_name","title_bar_paths":[{path}]}}]}}"#
            );
            assert!(Adapters::from_json(&json).is_err());
        }
    }
}
