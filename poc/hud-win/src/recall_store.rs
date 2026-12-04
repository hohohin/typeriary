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
    // Pinyin initials for the Chinese titles and keywords in the simulated corpus.
    initials: String,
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
            initials: String::new(),
        }
    }
}

pub const ALICE: &str = "王晓 Alice";
pub const MARK: &str = "李明 Mark";
pub const MIA: &str = "陈雨 Mia";
pub const DANIEL: &str = "Daniel Park";

fn demo_memory(
    peer: &str,
    title: &str,
    tags: &str,
    status: Status,
    text: &str,
    initials: &str,
) -> Memory {
    Memory {
        initials: initials.to_owned(),
        ..Memory::new(peer, title, tags, status, text)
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
        Self::from_memories(vec![
            demo_memory(
                ALICE,
                "结算接口回滚方案",
                "payments rollback API 支付",
                Status::Memory,
                "上次与王晓确认：结算接口先保留 v1 路由。错误率连续 5 分钟超过 1% 时，关闭 v2 开关并切回 v1。",
                "jsjkhgfa jk hg fa",
            ),
            demo_memory(
                ALICE,
                "发送结算灰度指标",
                "payments canary SLA 支付",
                Status::Overdue,
                "我会补发结算灰度的 P95 延迟、成功率和回滚阈值，再和王晓确认上线窗口。",
                "fsjshdzb js hd zb",
            ),
            demo_memory(
                ALICE,
                "对账差异处理",
                "ledger reconciliation 对账",
                Status::Open,
                "王晓负责确认跨日退款的对账口径。我在周五前提供三笔差异样例。",
                "dzcycl dz",
            ),
            demo_memory(
                MARK,
                "Windows HUD DPI validation",
                "windows caret DPI 多显示器",
                Status::Open,
                "跟李明确认双屏测试矩阵。覆盖 100% 与 150% 混合缩放、左侧副屏和底部任务栏。",
                "dxsq rwb",
            ),
            demo_memory(
                MARK,
                "剪贴板恢复决策",
                "windows clipboard formats 剪贴板",
                Status::Memory,
                "剪贴板临时写入前保留原格式。发现序列号变化时，保留用户后来复制的新内容。",
                "jtbhfjc jtb hf",
            ),
            demo_memory(
                MARK,
                "Document keyboard smoke tests",
                "windows smoke test 热键",
                Status::Overdue,
                "I owe Mark a Windows smoke-test log for Alt+Shift+Space, Escape and Unicode paste in Notepad.",
                "rj",
            ),
            demo_memory(
                MIA,
                "中文检索排序",
                "search relevance 拼音",
                Status::Memory,
                "陈雨建议标题精确匹配优先。同分时按承诺紧急程度排序，再保留稳定输入顺序。",
                "zwjspx js px py",
            ),
            demo_memory(
                MIA,
                "提交用户访谈摘要",
                "research onboarding 访谈",
                Status::Open,
                "我会汇总三次用户访谈的主要问题，并发给陈雨确认引导页措辞。",
                "tjyhftzy ft zy",
            ),
            demo_memory(
                MIA,
                "Search query examples",
                "search accessibility 搜索",
                Status::Memory,
                "Mia prefers short bilingual search examples that include a contact, a tag, and an exact phrase.",
                "ss",
            ),
            demo_memory(
                DANIEL,
                "Review API retry budget",
                "api networking retry 限流",
                Status::Memory,
                "Daniel agreed to cap retries at two with exponential backoff and honor Retry-After for HTTP 429.",
                "xl",
            ),
            demo_memory(
                DANIEL,
                "Share incident timeline",
                "incident API deadlines 事故",
                Status::Overdue,
                "Send Daniel the timeline with UTC timestamps and the first customer-visible impact by Thursday.",
                "sg",
            ),
            demo_memory(
                DANIEL,
                "Decide audit log retention",
                "security storage 审计",
                Status::Open,
                "Ask Daniel to confirm 90 days for audit events and owner approval for any retention extension.",
                "sj",
            ),
        ])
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
                let score = terms
                    .iter()
                    .try_fold(0, |sum, term| entry.score(term).map(|score| sum + score))?;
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
        self.entries
            .iter()
            .map(|entry| &entry.memory)
            .filter(move |memory| memory.peer == peer)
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
        let initials = peer_initials(&self.memory.peer);
        match *term {
            Term::Peer(term) => best([
                substring(&self.peer, term, 90),
                initials_score(initials, term),
            ]),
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
                initials_score(&self.memory.initials, term),
                initials_score(initials, term),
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

fn peer_initials(peer: &str) -> &'static str {
    match peer {
        ALICE => "wx",
        MARK => "lm",
        MIA => "cy",
        _ => "",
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

fn initials_score(initials: &str, term: &str) -> Option<u32> {
    (term.len() >= 2 && term.bytes().all(|byte| byte.is_ascii_lowercase()))
        .then(|| {
            initials
                .split_whitespace()
                .filter_map(|field| substring(field, term, 55))
                .max()
        })
        .flatten()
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
    use std::time::{Duration, Instant};

    #[test]
    fn searches_and_ranks_dynamically_loaded_memories() {
        let store = RecallStore::from_memories(vec![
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
        ]);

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

        let empty = RecallStore::from_memories(Vec::new());
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
        assert!(empty.search("").is_empty());
    }

    #[test]
    fn ranks_exact_titles_before_body_hits_and_breaks_ties_by_status() {
        let store = RecallStore::default();
        assert_eq!(store.len(), 12);
        assert_eq!(store.search("剪贴板恢复决策")[0].title, "剪贴板恢复决策");
        assert_eq!(store.search("api")[0].title, "Review API retry budget");
        let results = store.search("peer:ALICE");
        assert_eq!(
            results.iter().map(|entry| entry.status).collect::<Vec<_>>(),
            [Status::Overdue, Status::Open, Status::Memory]
        );
    }

    #[test]
    fn handles_bilingual_terms_initials_fuzzy_and_field_filters() {
        let store = RecallStore::default();
        assert_eq!(
            store.search("peer:wx tag:payments status:overdue")[0].title,
            "发送结算灰度指标"
        );
        assert_eq!(store.search("jtb 恢复")[0].title, "剪贴板恢复决策");
        assert_eq!(
            store.search("ReTrY-AfTeR API")[0].title,
            "Review API retry budget"
        );
        assert_eq!(
            store.search("wndws caret 李明")[0].title,
            "Windows HUD DPI validation"
        );
        assert!(store.search("peer:Alice tag:networking").is_empty());
    }

    #[test]
    fn bilingual_search_stays_under_five_milliseconds_on_the_demo_corpus() {
        let store = RecallStore::default();
        for query in [
            "peer:wx tag:payments",
            "剪贴板 Windows",
            "wndws caret 李明",
            "jtb 恢复",
            "unfindable xyz",
        ] {
            let start = Instant::now();
            for _ in 0..100 {
                std::hint::black_box(store.search(query));
            }
            let average = start.elapsed() / 100;
            assert!(
                average < Duration::from_millis(5),
                "{query:?} averaged {average:?}"
            );
        }
    }
}
