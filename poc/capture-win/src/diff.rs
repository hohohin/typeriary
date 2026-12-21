use crate::core::{
    Access, CapturedCommit, ContextSnapshot, FlushReason, InputOrigin, InputSample, SensorEvent,
    Sessionizer,
};
use std::{
    ops::Range,
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
struct Edit {
    removed: Range<usize>,
    inserted: Range<usize>,
}

fn diff(previous: &[char], next: &[char]) -> Edit {
    let prefix = previous
        .iter()
        .zip(next)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = previous[prefix..]
        .iter()
        .rev()
        .zip(next[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Edit {
        removed: prefix..previous.len() - suffix,
        inserted: prefix..next.len() - suffix,
    }
}

fn is_zero_width_placeholder(ch: char) -> bool {
    matches!(ch, '\u{200b}' | '\u{feff}')
}

pub(crate) fn is_meaningful(ch: char) -> bool {
    !ch.is_whitespace() && !is_zero_width_placeholder(ch)
}

fn is_effectively_empty(chars: &[char]) -> bool {
    !chars.iter().copied().any(is_meaningful)
}

fn new_meaningful_len(chars: &[char], origins: &[Option<InputOrigin>]) -> usize {
    chars
        .iter()
        .zip(origins)
        .filter(|&(&ch, origin)| origin.is_some() && is_meaningful(ch))
        .count()
}

struct Draft {
    control_id: u64,
    context: ContextSnapshot,
    raw_text: String,
    buffer: Vec<char>,
    origins: Vec<Option<InputOrigin>>,
    deleted_chars: usize,
    backspace_like_chars: usize,
    last_input: Instant,
    last_commit: Option<String>,
    session_id: Option<u64>,
    dirty: bool,
    interrupted: bool,
}

impl Draft {
    fn baseline(
        control_id: u64,
        context: ContextSnapshot,
        raw_text: String,
        buffer: Vec<char>,
        now: Instant,
    ) -> Self {
        Self {
            control_id,
            context,
            raw_text,
            origins: vec![None; buffer.len()],
            buffer,
            deleted_chars: 0,
            backspace_like_chars: 0,
            last_input: now,
            last_commit: None,
            session_id: None,
            dirty: false,
            interrupted: false,
        }
    }

    fn apply(&mut self, raw_text: String, next: Vec<char>, now: Instant) {
        let edit = diff(&self.buffer, &next);
        let removed = edit.removed.len();
        let inserted = edit.inserted.len();
        self.deleted_chars += removed;
        if inserted == 0 && edit.removed.end == self.buffer.len() {
            self.backspace_like_chars += removed;
        }
        let origin = if inserted > 1 {
            InputOrigin::VoiceOrBulkInsert
        } else {
            InputOrigin::Typing
        };
        self.origins
            .splice(edit.removed, std::iter::repeat_n(Some(origin), inserted));
        self.raw_text = raw_text;
        self.buffer = next;
        self.last_input = now;
        self.dirty = true;
    }

    fn flush(&mut self, reason: FlushReason) -> Option<CapturedCommit> {
        let session_id = self.session_id?;
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        let mut text = String::new();
        let mut origin = InputOrigin::Unknown;
        for (&ch, &source) in self.buffer.iter().zip(&self.origins) {
            if let Some(source) = source
                && !is_zero_width_placeholder(ch)
            {
                text.push(ch);
                if origin_priority(source) > origin_priority(origin) {
                    origin = source;
                }
            }
        }
        if text.trim().is_empty() || self.last_commit.as_ref() == Some(&text) {
            return None;
        }
        self.last_commit = Some(text.clone());
        Some(CapturedCommit {
            text,
            origin,
            deleted_chars: self.deleted_chars,
            backspace_like_chars: self.backspace_like_chars,
            reason,
            session_id,
            context: self.context.clone(),
        })
    }
}

fn origin_priority(origin: InputOrigin) -> u8 {
    match origin {
        InputOrigin::Unknown => 0,
        InputOrigin::Typing => 1,
        InputOrigin::VoiceOrBulkInsert => 2,
    }
}

pub struct CommitEngine {
    draft: Option<Draft>,
    idle_timeout: Duration,
    sessions: Sessionizer,
}

impl CommitEngine {
    pub fn new(idle_timeout: Duration, session_timeout: Duration) -> Self {
        Self {
            draft: None,
            idle_timeout,
            sessions: Sessionizer::new(session_timeout),
        }
    }

    pub fn ingest(&mut self, event: SensorEvent) -> Option<CapturedCommit> {
        let SensorEvent {
            observed_at: now,
            context,
            input,
            ..
        } = event;
        if context.access.blocked() {
            self.draft = None;
            return None;
        }
        if context.access != Access::Normal || matches!(input, InputSample::Unavailable) {
            if let Some(draft) = &mut self.draft {
                if context.window_id != 0 && !draft.context.same_window(&context) {
                    return self.flush_focus();
                }
                draft.interrupted = true;
            }
            return None;
        }

        self.sessions.observe_context(&context);
        let (control_id, text) = match input {
            InputSample::Editable { control_id, text } => (control_id, text),
            InputSample::OtherFocus => return self.flush_focus(),
            InputSample::Unavailable => return None,
        };
        let switched = self.draft.as_ref().is_some_and(|draft| {
            draft.control_id != control_id
                || !draft.context.same_window(&context)
                || !draft.context.same_session_key(&context)
        });
        let commit = if switched { self.flush_focus() } else { None };
        let Some(draft) = &mut self.draft else {
            let next: Vec<char> = text.chars().collect();
            self.draft = Some(Draft::baseline(control_id, context, text, next, now));
            return commit;
        };

        draft.context = context;
        // Fast path: unchanged text avoids allocating Vec<char> on every poll tick.
        if !draft.interrupted && draft.raw_text == text {
            return if now.saturating_duration_since(draft.last_input) >= self.idle_timeout {
                draft.flush(FlushReason::IdleTimeout)
            } else {
                None
            };
        }
        let next: Vec<char> = text.chars().collect();
        if std::mem::take(&mut draft.interrupted) && next != draft.buffer {
            *draft = Draft::baseline(control_id, draft.context.clone(), text, next, now);
            return None;
        }
        if next == draft.buffer {
            return if now.saturating_duration_since(draft.last_input) >= self.idle_timeout {
                draft.flush(FlushReason::IdleTimeout)
            } else {
                None
            };
        }
        if is_effectively_empty(&next) {
            // One meaningful character can disappear with a single backspace.
            let commit = if new_meaningful_len(&draft.buffer, &draft.origins) > 1 {
                draft.flush(FlushReason::SendClear)
            } else {
                None
            };
            *draft = Draft::baseline(control_id, draft.context.clone(), text, next, now);
            return commit;
        }
        draft.apply(text, next, now);
        draft.session_id = Some(self.sessions.record_input(&draft.context, now));
        None
    }

    fn flush_focus(&mut self) -> Option<CapturedCommit> {
        self.draft.take()?.flush(FlushReason::FocusSwitch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ContextSnapshot;

    struct Timeline {
        engine: CommitEngine,
        start: Instant,
        context: ContextSnapshot,
    }

    impl Timeline {
        fn new() -> Self {
            Self {
                engine: CommitEngine::new(Duration::from_secs(2), Duration::from_secs(30)),
                start: Instant::now(),
                context: ContextSnapshot {
                    window_id: 1,
                    process_id: 2,
                    process_name: "wechat.exe".into(),
                    session_label: "小组".into(),
                    ..ContextSnapshot::default()
                },
            }
        }

        fn sample(&mut self, ms: u64, control_id: u64, text: &str) -> Option<CapturedCommit> {
            self.event(
                ms,
                InputSample::Editable {
                    control_id,
                    text: text.into(),
                },
            )
        }

        fn event(&mut self, ms: u64, input: InputSample) -> Option<CapturedCommit> {
            self.engine.ingest(SensorEvent {
                observed_at: self.start + Duration::from_millis(ms),
                context: self.context.clone(),
                input,
                text_scope: None,
                scope_control_id: None,
            })
        }
    }

    #[test]
    fn incremental_unicode_typing_backspace_and_middle_replacement() {
        let mut line = Timeline::new();
        for (ms, text) in [
            (0, ""),
            (100, "你"),
            (200, "你界"),
            (300, "你"),
            (400, "你🙂"),
            (500, "你🙂好"),
            (600, "你世好"),
        ] {
            assert!(line.sample(ms, 1, text).is_none());
        }
        let commit = line.sample(2700, 1, "你世好").unwrap();
        assert_eq!(commit.text, "你世好");
        assert_eq!(commit.origin, InputOrigin::Typing);
        assert_eq!(commit.deleted_chars, 2);
        assert_eq!(commit.backspace_like_chars, 1);
    }

    #[test]
    fn multi_character_insertion_and_send_clear() {
        let mut line = Timeline::new();
        let text = "Windows 语音输入，一次上屏。";
        assert!(line.sample(0, 1, "").is_none());
        assert!(line.sample(100, 1, text).is_none());
        let commit = line.sample(200, 1, "").unwrap();
        assert_eq!(commit.text, text);
        assert_eq!(commit.origin, InputOrigin::VoiceOrBulkInsert);
        assert_eq!(commit.reason, FlushReason::SendClear);
        assert_eq!(commit.deleted_chars, 0);
        assert!(line.sample(300, 1, "").is_none());
        line.sample(400, 1, text);
        assert_eq!(line.sample(500, 1, "").unwrap().text, text);
    }

    #[test]
    fn contenteditable_placeholders_trigger_send_clear_and_keep_spaces() {
        for residue in [
            "\n",
            "\r\n",
            "\u{200b}",
            "\u{feff}",
            "\t\r\n\u{200b}\u{feff}",
        ] {
            let mut line = Timeline::new();
            let text = format!(" \u{200b}hello\u{feff} world {residue}");
            assert!(line.sample(0, 1, residue).is_none());
            assert!(line.sample(100, 1, &text).is_none());
            let first = line.sample(200, 1, residue).unwrap();
            assert_eq!(first.reason, FlushReason::SendClear);
            assert_eq!(first.text, " hello world ");
            assert_eq!(first.deleted_chars, 0);
            assert!(line.sample(300, 1, residue).is_none());
            assert!(line.sample(400, 1, &text).is_none());
            let second = line.sample(500, 1, residue).unwrap();
            assert_eq!(second.reason, FlushReason::SendClear);
            assert_eq!(second.text, first.text);
        }
    }

    #[test]
    fn contenteditable_single_character_erasure_does_not_commit() {
        for residue in ["", "\n", "\r\n", "\u{200b}", "\u{feff}"] {
            let mut line = Timeline::new();
            assert!(line.sample(0, 1, residue).is_none());
            assert!(line.sample(100, 1, " x\u{200b}\u{feff}\n").is_none());
            assert!(line.sample(200, 1, residue).is_none());
            assert!(line.sample(2300, 1, residue).is_none());
            assert!(line.event(2400, InputSample::OtherFocus).is_none());
        }
    }

    #[test]
    fn idle_then_clear_or_switch_does_not_duplicate() {
        let mut line = Timeline::new();
        line.sample(0, 1, "");
        line.sample(100, 1, "hello");
        assert_eq!(
            line.sample(2100, 1, "hello").unwrap().reason,
            FlushReason::IdleTimeout
        );
        assert!(line.sample(2200, 1, "hello").is_none());
        assert!(line.sample(2300, 1, "").is_none());
        assert!(line.sample(2400, 2, "").is_none());
        line.sample(2500, 2, "again");
        assert_eq!(
            line.sample(4500, 2, "again").unwrap().reason,
            FlushReason::IdleTimeout
        );
        assert!(line.sample(4600, 3, "").is_none());
    }

    #[test]
    fn focus_and_peer_switch_flush_without_sending() {
        let mut line = Timeline::new();
        line.sample(0, 1, "");
        line.sample(100, 1, "hello");
        let first = line.sample(200, 2, "").unwrap();
        assert_eq!(first.reason, FlushReason::FocusSwitch);
        assert_eq!(first.text, "hello");
        line.sample(300, 2, "draft");
        line.context.session_label = "新群".into();
        let second = line.sample(400, 2, "").unwrap();
        assert_eq!(second.reason, FlushReason::FocusSwitch);
        assert_eq!(second.session_id, first.session_id);
        assert_eq!(second.context.session_label, "小组");
        line.sample(500, 2, "new draft");
        let third = line.event(600, InputSample::OtherFocus).unwrap();
        assert_ne!(third.session_id, second.session_id);
    }

    #[test]
    fn existing_text_and_single_character_erasure_are_not_committed() {
        let mut line = Timeline::new();
        line.sample(0, 1, "existing");
        line.sample(100, 1, "existing补");
        assert_eq!(line.event(200, InputSample::OtherFocus).unwrap().text, "补");
        line.sample(300, 2, "");
        line.sample(400, 2, "字");
        assert!(line.sample(500, 2, "").is_none());
        assert!(line.sample(2600, 2, "").is_none());
    }

    #[test]
    fn send_clear_counts_only_newly_typed_characters_not_baseline() {
        let mut line = Timeline::new();
        line.sample(0, 1, "existing");
        line.sample(100, 1, "existing字");
        // Clearing the field when only 1 new meaningful char was typed must not commit.
        assert!(line.sample(200, 1, "").is_none());

        line.sample(300, 2, "existing");
        line.sample(400, 2, "existing你好");
        let commit = line.sample(500, 2, "").unwrap();
        assert_eq!(commit.reason, FlushReason::SendClear);
        assert_eq!(commit.text, "你好");
    }

    #[test]
    fn blocked_samples_discard_pending_and_unavailable_samples_are_not_clears() {
        let mut line = Timeline::new();
        line.sample(0, 1, "");
        line.sample(100, 1, "draft");
        line.context.access = Access::BlockedPassword;
        assert!(line.sample(200, 1, "secret").is_none());
        line.context.access = Access::Normal;
        assert!(line.sample(300, 1, "").is_none());
        line.sample(400, 1, "draft");
        assert!(line.event(500, InputSample::Unavailable).is_none());
        assert!(line.sample(600, 1, "").is_none());
    }

    #[test]
    fn unchanged_poll_text_short_circuits_and_still_flushes_on_idle_timeout() {
        let mut line = Timeline::new();
        assert!(line.sample(0, 1, "").is_none());
        assert!(line.sample(100, 1, "hello").is_none());
        assert!(line.sample(200, 1, "hello").is_none());
        assert!(line.sample(500, 1, "hello").is_none());
        let commit = line.sample(2_500, 1, "hello").unwrap();
        assert_eq!(commit.reason, FlushReason::IdleTimeout);
        assert_eq!(commit.text, "hello");
    }
}
