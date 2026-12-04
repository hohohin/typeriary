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

#[derive(Debug)]
pub struct Memory {
    pub peer: &'static str,
    pub title: &'static str,
    pub tags: &'static str,
    pub status: Status,
    pub text: &'static str,
    // Pinyin initials for the Chinese titles and keywords in the simulated corpus.
    initials: &'static str,
}

pub const ALICE: &str = "王晓 Alice";
pub const MARK: &str = "李明 Mark";
pub const MIA: &str = "陈雨 Mia";
pub const DANIEL: &str = "Daniel Park";

static MEMORIES: &[Memory] = &[
    Memory {
        peer: ALICE,
        title: "结算接口回滚方案",
        tags: "payments rollback API 支付",
        status: Status::Memory,
        text: "上次与王晓确认：结算接口先保留 v1 路由。错误率连续 5 分钟超过 1% 时，关闭 v2 开关并切回 v1。",
        initials: "jsjkhgfa jk hg fa",
    },
    Memory {
        peer: ALICE,
        title: "发送结算灰度指标",
        tags: "payments canary SLA 支付",
        status: Status::Overdue,
        text: "我会补发结算灰度的 P95 延迟、成功率和回滚阈值，再和王晓确认上线窗口。",
        initials: "fsjshdzb js hd zb",
    },
    Memory {
        peer: ALICE,
        title: "对账差异处理",
        tags: "ledger reconciliation 对账",
        status: Status::Open,
        text: "王晓负责确认跨日退款的对账口径。我在周五前提供三笔差异样例。",
        initials: "dzcycl dz",
    },
    Memory {
        peer: MARK,
        title: "Windows HUD DPI validation",
        tags: "windows caret DPI 多显示器",
        status: Status::Open,
        text: "跟李明确认双屏测试矩阵。覆盖 100% 与 150% 混合缩放、左侧副屏和底部任务栏。",
        initials: "dxsq rwb",
    },
    Memory {
        peer: MARK,
        title: "剪贴板恢复决策",
        tags: "windows clipboard formats 剪贴板",
        status: Status::Memory,
        text: "剪贴板临时写入前保留原格式。发现序列号变化时，保留用户后来复制的新内容。",
        initials: "jtbhfjc jtb hf",
    },
    Memory {
        peer: MARK,
        title: "Document keyboard smoke tests",
        tags: "windows smoke test 热键",
        status: Status::Overdue,
        text: "I owe Mark a Windows smoke-test log for Alt+Shift+Space, Escape and Unicode paste in Notepad.",
        initials: "rj",
    },
    Memory {
        peer: MIA,
        title: "中文检索排序",
        tags: "search relevance 拼音",
        status: Status::Memory,
        text: "陈雨建议标题精确匹配优先。同分时按承诺紧急程度排序，再保留稳定输入顺序。",
        initials: "zwjspx js px py",
    },
    Memory {
        peer: MIA,
        title: "提交用户访谈摘要",
        tags: "research onboarding 访谈",
        status: Status::Open,
        text: "我会汇总三次用户访谈的主要问题，并发给陈雨确认引导页措辞。",
        initials: "tjyhftzy ft zy",
    },
    Memory {
        peer: MIA,
        title: "Search query examples",
        tags: "search accessibility 搜索",
        status: Status::Memory,
        text: "Mia prefers short bilingual search examples that include a contact, a tag, and an exact phrase.",
        initials: "ss",
    },
    Memory {
        peer: DANIEL,
        title: "Review API retry budget",
        tags: "api networking retry 限流",
        status: Status::Memory,
        text: "Daniel agreed to cap retries at two with exponential backoff and honor Retry-After for HTTP 429.",
        initials: "xl",
    },
    Memory {
        peer: DANIEL,
        title: "Share incident timeline",
        tags: "incident API deadlines 事故",
        status: Status::Overdue,
        text: "Send Daniel the timeline with UTC timestamps and the first customer-visible impact by Thursday.",
        initials: "sg",
    },
    Memory {
        peer: DANIEL,
        title: "Decide audit log retention",
        tags: "security storage 审计",
        status: Status::Open,
        text: "Ask Daniel to confirm 90 days for audit events and owner approval for any retention extension.",
        initials: "sj",
    },
];

struct IndexedMemory {
    memory: &'static Memory,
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
        Self {
            entries: MEMORIES
                .iter()
                .map(|memory| IndexedMemory {
                    memory,
                    title: memory.title.to_lowercase(),
                    peer: memory.peer.to_lowercase(),
                    tags: memory.tags.to_lowercase(),
                    text: memory.text.to_lowercase(),
                })
                .collect(),
        }
    }
}

impl RecallStore {
    /// All terms must match. `peer:`, `tag:`, and `status:` restrict individual terms.
    pub fn search(&self, query: &str) -> Vec<&'static Memory> {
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
                    entry.memory,
                ))
            })
            .collect();
        results.sort_unstable_by_key(|&(score, urgency, index, _)| (score, urgency, index));
        results
            .into_iter()
            .map(|(_, _, _, memory)| memory)
            .collect()
    }

    pub fn for_peer<'a>(&'a self, peer: &'a str) -> impl Iterator<Item = &'static Memory> + 'a {
        self.entries
            .iter()
            .map(|entry| entry.memory)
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
        let initials = peer_initials(self.memory.peer);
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
                initials_score(self.memory.initials, term),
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
    fn ranks_exact_titles_before_body_hits_and_breaks_ties_by_status() {
        let store = RecallStore::default();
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
