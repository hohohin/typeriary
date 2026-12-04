use std::{collections::HashMap, time::Duration};

use crate::recall_store::{ALICE, DANIEL, MARK, MIA, RecallStore, Status};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Context {
    process: String,
    peer: &'static str,
}

#[derive(Debug)]
pub struct Card {
    pub heading: String,
    pub last_discussion: String,
    pub commitment: Option<(&'static str, String)>,
}

impl Card {
    pub fn for_peer(store: &RecallStore, peer: &str) -> Option<Self> {
        let last_discussion = store
            .for_peer(peer)
            .find(|entry| entry.status == Status::Memory)?
            .text
            .clone();
        let commitment = store
            .for_peer(peer)
            .find(|entry| entry.status == Status::Overdue)
            .or_else(|| {
                store
                    .for_peer(peer)
                    .find(|entry| entry.status == Status::Open)
            })
            .map(|entry| (entry.status.label(), entry.title.clone()));
        Some(Self {
            heading: peer.to_owned(),
            last_discussion,
            commitment,
        })
    }
}

pub struct Whisper {
    debounce: Duration,
    cooldown: Duration,
    current: Option<Context>,
    pending_since: Option<Duration>,
    last_shown: HashMap<Context, Duration>,
}

impl Default for Whisper {
    fn default() -> Self {
        Self::new(Duration::from_millis(350), Duration::from_secs(90))
    }
}

impl Whisper {
    pub fn new(debounce: Duration, cooldown: Duration) -> Self {
        Self {
            debounce,
            cooldown,
            current: None,
            pending_since: None,
            last_shown: HashMap::new(),
        }
    }

    /// Returns true when the matched context changes, so an old card can be hidden immediately.
    pub fn observe(&mut self, now: Duration, process_name: &str, title: &str) -> bool {
        let process = process_name.to_lowercase();
        let next = match_peer(&process, title).map(|peer| Context { process, peer });
        if self.current == next {
            return false;
        }
        self.pending_since = next.as_ref().map(|_| now);
        self.current = next;
        true
    }

    pub fn tick(&mut self, now: Duration, store: &RecallStore) -> Option<Card> {
        let context = self.current.as_ref()?;
        if now.saturating_sub(self.pending_since?) < self.debounce {
            return None;
        }
        self.pending_since = None;
        self.last_shown
            .retain(|_, last| now.saturating_sub(*last) < self.cooldown);
        if self.last_shown.contains_key(context) {
            return None;
        }
        let card = Card::for_peer(store, context.peer)?;
        self.last_shown.insert(context.clone(), now);
        Some(card)
    }
}

fn match_peer(process: &str, title: &str) -> Option<&'static str> {
    if process.is_empty() || title.is_empty() {
        return None;
    }
    let title = title.to_lowercase();
    let words = || title.split(|ch: char| !ch.is_alphanumeric());
    if title.contains("王晓") || words().any(|word| word == "alice") {
        Some(ALICE)
    } else if title.contains("李明") || words().any(|word| word == "mark") {
        Some(MARK)
    } else if title.contains("陈雨") || words().any(|word| word == "mia") {
        Some(MIA)
    } else if title.contains("daniel park") || words().any(|word| word == "daniel") {
        Some(DANIEL)
    } else {
        match process {
            "code.exe" | "code - insiders.exe" | "devenv.exe" if title.contains("typeriary") => {
                Some(MARK)
            }
            "chrome.exe" | "msedge.exe" | "firefox.exe" if title.contains("incident timeline") => {
                Some(DANIEL)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn debounces_quick_switches_and_emits_once_after_stability() {
        let store = RecallStore::default();
        let mut whisper = Whisper::new(ms(350), ms(1000));
        whisper.observe(ms(0), "WeChat.exe", "王晓 - 微信");
        assert!(whisper.tick(ms(200), &store).is_none());
        whisper.observe(ms(220), "Lark.exe", "Mia | Lark");
        assert!(whisper.tick(ms(569), &store).is_none());
        let card = whisper.tick(ms(570), &store).unwrap();
        assert_eq!(card.heading, MIA);
        assert_eq!(card.commitment.unwrap().0, "OPEN");
        assert!(whisper.tick(ms(2000), &store).is_none());
    }

    #[test]
    fn cooldown_normalizes_contact_and_process_but_keeps_different_keys_independent() {
        let store = RecallStore::default();
        let mut whisper = Whisper::new(ms(10), ms(200));
        whisper.observe(ms(0), "WeChat.exe", "王晓");
        assert_eq!(
            whisper.tick(ms(10), &store).unwrap().commitment.unwrap().0,
            "OVERDUE"
        );
        assert!(!whisper.observe(ms(20), "WECHAT.exe", "Alice | 2 unread"));
        whisper.observe(ms(25), "wechat.exe", "Mark");
        assert_eq!(whisper.tick(ms(35), &store).unwrap().heading, MARK);
        whisper.observe(ms(40), "wechat.exe", "Alice");
        assert!(whisper.tick(ms(50), &store).is_none());
        whisper.observe(ms(60), "lark.exe", "Alice");
        assert_eq!(whisper.tick(ms(70), &store).unwrap().heading, ALICE);
        whisper.observe(ms(200), "wechat.exe", "Alice");
        assert_eq!(whisper.tick(ms(210), &store).unwrap().heading, ALICE);
    }

    #[test]
    fn unrelated_window_cancels_pending_and_project_window_matches() {
        let store = RecallStore::default();
        let mut whisper = Whisper::new(ms(50), ms(200));
        whisper.observe(ms(0), "wechat.exe", "Alice");
        whisper.observe(ms(20), "notepad.exe", "Malice");
        assert!(whisper.tick(ms(100), &store).is_none());
        whisper.observe(
            ms(100),
            "Code.exe",
            "layout.rs - typeriary - Visual Studio Code",
        );
        assert_eq!(whisper.tick(ms(150), &store).unwrap().heading, MARK);
    }
}
