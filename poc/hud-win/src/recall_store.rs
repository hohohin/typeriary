#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Memory,
    Open,
    Overdue,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Memory => "",
            Self::Open => "OPEN",
            Self::Overdue => "OVERDUE",
        }
    }

    fn urgency(self) -> u32 {
        match self {
            Self::Memory => 0,
            Self::Open => 1,
            Self::Overdue => 2,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Memory {
    pub peer: String,
    pub title: String,
    pub tags: String,
    pub status: Status,
    pub text: String,
}

impl Memory {
    pub fn new(
        peer: impl Into<String>,
        title: impl Into<String>,
        tags: impl Into<String>,
        status: Status,
        text: impl Into<String>,
    ) -> Self {
        Self {
            peer: peer.into(),
            title: title.into(),
            tags: tags.into(),
            status,
            text: text.into(),
        }
    }
}

struct IndexedMemory {
    memory: Memory,
    title: String,
    peer: String,
    tags: String,
    text: String,
}

pub struct RecallStore {
    entries: Vec<IndexedMemory>,
}

impl Default for RecallStore {
    fn default() -> Self {
        Self::from_memories(Vec::new())
    }
}

impl RecallStore {
    pub fn from_memories(memories: Vec<Memory>) -> Self {
        Self {
            entries: memories
                .into_iter()
                .map(|memory| IndexedMemory {
                    title: memory.title.to_lowercase(),
                    peer: memory.peer.to_lowercase(),
                    tags: memory.tags.to_lowercase(),
                    text: memory.text.to_lowercase(),
                    memory,
                })
                .collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All terms must match. `peer:`, `tag:`, and `status:` restrict individual terms.
    pub fn search(&self, query: &str) -> Vec<&Memory> {
        let query = query.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().map(Term::parse).collect();
        let mut results: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let score = terms.iter().try_fold(0u32, |sum, term| {
                    entry.score(term).map(|score| sum.saturating_add(score))
                })?;
                Some((
                    std::cmp::Reverse(score),
                    std::cmp::Reverse(entry.memory.status.urgency()),
                    index,
                    &entry.memory,
                ))
            })
            .collect();
        results.sort_unstable_by_key(|&(score, urgency, index, _)| (score, urgency, index));
        results
            .into_iter()
            .map(|(_, _, _, memory)| memory)
            .collect()
    }

    pub fn for_peer<'a>(&'a self, peer: &'a str) -> impl Iterator<Item = &'a Memory> + 'a {
        let peer = peer.to_lowercase();
        self.entries
            .iter()
            .filter(move |entry| entry.peer == peer)
            .map(|entry| &entry.memory)
    }
}

enum Term<'a> {
    Any(&'a str),
    Peer(&'a str),
    Tag(&'a str),
    Status(&'a str),
}

impl<'a> Term<'a> {
    fn parse(term: &'a str) -> Self {
        match term.split_once(':') {
            Some(("peer", value)) if !value.is_empty() => Self::Peer(value),
            Some(("tag", value)) if !value.is_empty() => Self::Tag(value),
            Some(("status", value)) if !value.is_empty() => Self::Status(value),
            _ => Self::Any(term),
        }
    }
}

impl IndexedMemory {
    fn score(&self, term: &Term<'_>) -> Option<u32> {
        match *term {
            Term::Peer(term) => substring(&self.peer, term, 90),
            Term::Tag(term) => substring(&self.tags, term, 80),
            Term::Status(term) => self
                .memory
                .status
                .label()
                .eq_ignore_ascii_case(term)
                .then_some(1),
            Term::Any(term) => best([
                substring(&self.title, term, 100),
                substring(&self.peer, term, 90),
                substring(&self.tags, term, 80),
                substring(&self.text, term, 50),
                self.memory
                    .status
                    .label()
                    .eq_ignore_ascii_case(term)
                    .then_some(40),
            ])
            .or_else(|| {
                best([
                    fuzzy(&self.title, term),
                    fuzzy(&self.peer, term),
                    fuzzy(&self.tags, term),
                ])
            }),
        }
    }
}

fn best<const N: usize>(scores: [Option<u32>; N]) -> Option<u32> {
    scores.into_iter().flatten().max()
}

fn substring(field: &str, term: &str, score: u32) -> Option<u32> {
    let index = field.find(term)?;
    let bonus = if field == term {
        25
    } else if index == 0 {
        10
    } else {
        0
    };
    Some(score + bonus)
}

fn fuzzy(field: &str, term: &str) -> Option<u32> {
    let length = term.chars().count();
    if length < 2 {
        return None;
    }
    // Score only reasonably compact ordered matches, which keeps distant letters from dominating.
    let first = term.chars().next()?;
    field
        .char_indices()
        .filter(|&(_, ch)| ch == first)
        .filter_map(|(start, _)| {
            let mut query = term.chars();
            let mut next = query.next()?;
            for (offset, ch) in field[start..]
                .chars()
                .take(length.saturating_add(6))
                .enumerate()
            {
                if ch == next {
                    let Some(ch) = query.next() else {
                        return Some(30 - (offset + 1 - length) as u32);
                    };
                    next = ch;
                }
            }
            None
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_store() -> RecallStore {
        RecallStore::from_memories(vec![
            Memory::new(
                String::from("Weixin.exe"),
                "Confirm rollout window",
                "release 发布",
                Status::Open,
                "群里说灰度发布安排在周四，具体时间待定。",
            ),
            Memory::new(
                "antigravity.exe",
                "Review rollback metrics",
                "metrics 回滚",
                Status::Overdue,
                "Please attach the dashboard for 灰度发布.",
            ),
            Memory::new(
                "Weixin.exe",
                "灰度发布",
                "release 发布",
                Status::Memory,
                "先让 10% 的用户使用新版。",
            ),
            Memory::new(
                "Weixin.exe",
                "Share dashboards",
                "metrics 发布",
                Status::Open,
                "把灰度发布的 dashboard 链接发给群里。",
            ),
        ])
    }

    #[test]
    fn default_store_is_empty() {
        let store = RecallStore::default();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        assert!(store.search("anything").is_empty());
        assert_eq!(store.for_peer("anyone").count(), 0);
    }

    #[test]
    fn searches_and_ranks_dynamically_loaded_memories() {
        let store = sample_store();
        assert_eq!(store.len(), 4);
        assert!(!store.is_empty());
        let titles = |query| {
            store
                .search(query)
                .into_iter()
                .map(|memory| memory.title.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            titles("灰度发布"),
            [
                "灰度发布",
                "Review rollback metrics",
                "Confirm rollout window",
                "Share dashboards",
            ]
        );
        assert_eq!(
            titles("peer:WEIXIN.exe 灰度发布"),
            ["灰度发布", "Confirm rollout window", "Share dashboards"]
        );
        assert_eq!(
            titles("peer:antigravity.exe 灰度发布"),
            ["Review rollback metrics"]
        );
        assert_eq!(store.for_peer("Weixin.exe").count(), 3);
        assert_eq!(store.for_peer("WEIXIN.EXE").count(), 3);
        assert_eq!(store.for_peer("weixin").count(), 0);
    }

    #[test]
    fn ranks_exact_titles_before_body_hits_and_breaks_ties_by_status() {
        let store = RecallStore::from_memories(vec![
            Memory::new("PeerA", "Note A", "tag", Status::Memory, "body api hit"),
            Memory::new("PeerA", "api", "tag", Status::Open, "exact title"),
            Memory::new("PeerA", "Other", "tag", Status::Overdue, "body api hit"),
        ]);
        let results = store.search("api");
        assert_eq!(
            results
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["api", "Other", "Note A"]
        );
    }

    #[test]
    fn handles_bilingual_terms_fuzzy_and_field_filters() {
        let store = RecallStore::from_memories(vec![
            Memory::new(
                "Contact One",
                "Windows HUD validation",
                "windows caret",
                Status::Overdue,
                "Review Retry-After behavior.",
            ),
            Memory::new(
                "Contact One",
                "Other note",
                "networking",
                Status::Open,
                "Details.",
            ),
        ]);
        assert_eq!(
            store.search("peer:contact tag:caret status:overdue")[0].title,
            "Windows HUD validation"
        );
        assert_eq!(
            store.search("wndws ReTrY-AfTeR")[0].title,
            "Windows HUD validation"
        );
        assert!(store.search("peer:missing tag:caret").is_empty());
    }

    #[test]
    fn saturating_add_prevents_score_overflow_on_long_queries() {
        let store = sample_store();
        let long_query = vec!["灰度发布"; 40_000_000 / 100].join(" ");
        // A high term count should saturate rather than panicking on overflow.
        let _ = store.search(&long_query);
        let term = Term::Any("灰度发布");
        let entry = &store.entries[2];
        assert!(entry.score(&term).unwrap() > 0);
    }
}
