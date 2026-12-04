use serde::Serialize;
use std::{
    error::Error,
    time::{Duration, Instant},
};

pub type SensorError = Box<dyn Error + Send + Sync>;

/// The sensor owns its platform permissions and emits only guarded observations.
pub trait InputSensor {
    fn recv_timeout(&self, timeout: Duration) -> Result<Option<SensorEvent>, SensorError>;
}

pub trait PrivacyGuard {
    fn check(&self, process_name: &str, is_password: bool) -> Access;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    #[default]
    Normal,
    BlockedPassword,
    BlockedProcess,
    Elevated,
    Unavailable,
}

impl Access {
    pub fn placeholder(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::BlockedPassword | Self::BlockedProcess => Some("[BLOCKED:PASSWORD]"),
            Self::Elevated => Some("[Elevated-App]"),
            Self::Unavailable => Some("[App-Session]"),
        }
    }

    pub fn blocked(self) -> bool {
        matches!(self, Self::BlockedPassword | Self::BlockedProcess)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ContextSnapshot {
    pub window_id: u64,
    pub process_id: u32,
    pub process_name: String,
    pub window_title: String,
    pub peer_name: Option<String>,
    pub file_name: Option<String>,
    pub tab_title: Option<String>,
    pub session_label: String,
    pub access: Access,
}

impl ContextSnapshot {
    pub fn restricted(window_id: u64, process_id: u32, access: Access) -> Self {
        let placeholder = access.placeholder().unwrap_or("[App-Session]");
        let (window_id, process_id) = if access.blocked() {
            (0, 0)
        } else {
            (window_id, process_id)
        };
        Self {
            window_id,
            process_id,
            window_title: placeholder.to_owned(),
            session_label: placeholder.to_owned(),
            access,
            ..Self::default()
        }
    }

    pub fn same_window(&self, other: &Self) -> bool {
        (self.window_id, self.process_id) == (other.window_id, other.process_id)
    }

    pub fn same_session_key(&self, other: &Self) -> bool {
        self.process_name == other.process_name && self.session_scope() == other.session_scope()
    }

    fn session_scope(&self) -> &str {
        [
            self.peer_name.as_deref(),
            self.file_name.as_deref(),
            self.tab_title.as_deref(),
            Some(self.session_label.as_str()),
            Some(self.window_title.as_str()),
        ]
        .into_iter()
        .flatten()
        .find(|label| !label.is_empty())
        .unwrap_or("[App-Session]")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum InputOrigin {
    Typing,
    VoiceOrBulkInsert,
    Paste,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum FlushReason {
    SendClear,
    FocusSwitch,
    IdleTimeout,
}

#[derive(Serialize)]
pub struct CapturedCommit {
    pub text: String,
    pub origin: InputOrigin,
    pub deleted_chars: usize,
    pub backspace_like_chars: usize,
    pub reason: FlushReason,
    pub session_id: u64,
    pub context: ContextSnapshot,
}

pub enum InputSample {
    Editable {
        control_id: u64,
        text: String,
        // Only supply a hint when the platform has independent evidence.
        origin_hint: Option<InputOrigin>,
    },
    OtherFocus,
    Unavailable,
    Inspection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FocusNode {
    pub control_type: String,
    pub control_type_id: i32,
    pub name: Option<String>,
    pub automation_id: Option<String>,
    pub class_name: Option<String>,
    pub writable_pattern: Option<String>,
    pub is_password: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FocusInspection {
    pub focus: FocusNode,
    pub ancestors: Vec<FocusNode>,
}

pub struct SensorEvent {
    pub observed_at: Instant,
    pub context: ContextSnapshot,
    pub input: InputSample,
    pub inspection: Option<FocusInspection>,
}

pub struct Sessionizer {
    idle_timeout: Duration,
    active: Option<Session>,
    next_id: u64,
}

struct Session {
    process_name: String,
    label: String,
    last_input: Instant,
    id: u64,
}

impl Session {
    fn matches(&self, context: &ContextSnapshot) -> bool {
        self.process_name == context.process_name && self.label == context.session_scope()
    }
}

impl Sessionizer {
    pub fn new(idle_timeout: Duration) -> Self {
        Self {
            idle_timeout,
            active: None,
            next_id: 1,
        }
    }

    pub fn observe_context(&mut self, context: &ContextSnapshot) {
        if self
            .active
            .as_ref()
            .is_some_and(|session| !session.matches(context))
        {
            self.active = None;
        }
    }

    pub fn record_input(&mut self, context: &ContextSnapshot, now: Instant) -> u64 {
        if let Some(session) = &mut self.active
            && session.matches(context)
            && now.saturating_duration_since(session.last_input) < self.idle_timeout
        {
            session.last_input = now;
            return session.id;
        }

        let id = self.next_id;
        self.next_id += 1;
        self.active = Some(Session {
            process_name: context.process_name.clone(),
            label: context.session_scope().to_owned(),
            last_input: now,
            id,
        });
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_key_merges_and_switches_or_expires() {
        let mut context = ContextSnapshot {
            process_name: "wechat.exe".into(),
            peer_name: Some("小组甲".into()),
            ..ContextSnapshot::default()
        };
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let mut sessions = Sessionizer::new(second * 5);

        assert_eq!(sessions.record_input(&context, start), 1);
        context.window_id = 2;
        assert_eq!(sessions.record_input(&context, start + second), 1);
        context.peer_name = Some("小组乙".into());
        sessions.observe_context(&context);
        context.peer_name = Some("小组甲".into());
        assert_eq!(sessions.record_input(&context, start + second * 2), 2);
        context.process_name = "feishu.exe".into();
        assert_eq!(sessions.record_input(&context, start + second * 3), 3);
        assert_eq!(sessions.record_input(&context, start + second * 8), 4);
    }
}
