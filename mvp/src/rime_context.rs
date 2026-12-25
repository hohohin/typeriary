use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, RwLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::store::MemoryStore;

pub const MAX_REPLY_BYTES: usize = 2048;
pub const MAX_REPLY_TERMS: usize = 32;

const MAX_SESSION_COMMITS: usize = 40;
const MAX_ACTIVE_SCAN_CHARS: usize = 512;
const MAX_COMMIT_SCAN_CHARS: usize = 256;
const MAX_COMMIT_TERMS: usize = 160;
const BG_DEFAULT_DEBOUNCE: Duration = Duration::from_millis(120);
const BG_RECALL_LIMIT: usize = 15;
const BG_MAX_TERMS: usize = 24;

// Structural particles that separate Chinese phrases rather than belonging inside topic terms.
const CJK_BOUNDARY_PARTICLES: &str = "的了着吗呢吧啊哦嗯呀啦嘛";

// Pure CJK stopword characters; an n-gram composed solely of these characters is skipped.
const CJK_STOP_CHARS: &str = "的了是在我有和就不人都一上也很到说要去你会着没有看这那吗呢吧啊哦嗯呀啦嘛么之与及而或但并却又再还只才刚把被让给从向跟对";

const CJK_STOP_BIGRAMS: &[&str] = &[
    "我们", "你们", "他们", "她们", "它们", "什么", "怎么", "这个", "那个", "这些", "那些", "这里",
    "那里", "这样", "那样", "因为", "所以", "但是", "如果", "虽然", "然后", "已经", "可以", "一下",
    "一些", "一个", "一直",
];

const ASCII_STOPWORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "are", "was", "were", "not", "but", "you",
    "your", "have", "has", "had", "will", "would", "can", "could", "should", "into", "about",
    "then", "than", "when", "what", "where", "which", "while", "also", "just", "very", "more",
    "some", "is", "in", "to", "of", "it", "on", "at", "by", "as", "be", "or", "an", "if", "so",
    "no", "do", "we", "he", "she", "they", "my", "our",
];

#[derive(Clone)]
pub struct ContextReranker {
    state: Arc<RerankerState>,
    _worker: Option<Arc<WorkerGuard>>,
}

struct ReplySnapshot {
    window: Option<(u64, u32)>,
    reply: Arc<String>,
}

impl Default for ReplySnapshot {
    fn default() -> Self {
        Self {
            window: None,
            reply: Arc::new("\n".to_owned()),
        }
    }
}

struct RerankerState {
    inner: Mutex<Inner>,
    reply_snapshot: RwLock<ReplySnapshot>,
    notify: Condvar,
    debounce: Duration,
}

impl RerankerState {
    fn publish_snapshot_locked(&self, guard: &Inner) {
        let (window, reply) =
            if guard.privacy_locked || guard.restricted || guard.active_terms.is_empty() {
                (None, "\n".to_owned())
            } else {
                (
                    guard.active_window,
                    format_merged_reply(
                        &guard.active_terms,
                        &guard.session_cooc_terms,
                        &guard.bg_terms,
                    ),
                )
            };
        let mut snap = self.reply_snapshot.write().unwrap();
        snap.window = window;
        snap.reply = Arc::new(reply);
    }
}

struct WorkerGuard {
    state: Arc<RerankerState>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        {
            let mut guard = self.state.inner.lock().unwrap();
            guard.stop = true;
            self.state.notify.notify_all();
        }
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct Inner {
    active_text: String,
    active_window: Option<(u64, u32)>,
    active_terms: Vec<(String, u32)>,
    active_salient_queries: Vec<String>,
    session_commits: VecDeque<SessionCommit>,
    session_cooc_terms: Vec<(String, u32)>,
    bg_terms: Vec<(String, u32)>,
    bg_scope: u64,
    bg_generation: u64,
    bg_pending_generation: Option<u64>,
    bg_debounce_until: Option<Instant>,
    last_queried_terms: Vec<String>,
    privacy_locked: bool,
    restricted: bool,
    stop: bool,
}

struct SessionCommit {
    terms: HashMap<String, CommitTerm>,
}

struct CommitTerm {
    display: String,
    char_len: usize,
    first_pos: usize,
    last_pos: usize,
    is_intact: bool,
    has_stop_edge: bool,
    is_ascii: bool,
}

struct ExtractedTerm {
    display: String,
    lower: String,
    char_len: usize,
    first_pos: usize,
    last_pos: usize,
    count: usize,
    is_intact: bool,
    has_stop_edge: bool,
    is_ascii: bool,
}

impl Default for ContextReranker {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ContextReranker {
    pub fn new(store_path: Option<PathBuf>) -> Self {
        Self::with_debounce(store_path, BG_DEFAULT_DEBOUNCE)
    }

    pub fn with_debounce(store_path: Option<PathBuf>, debounce: Duration) -> Self {
        let state = Arc::new(RerankerState {
            inner: Mutex::new(Inner::default()),
            reply_snapshot: RwLock::new(ReplySnapshot::default()),
            notify: Condvar::new(),
            debounce,
        });
        let worker = store_path.and_then(|path| {
            let worker_state = Arc::clone(&state);
            thread::Builder::new()
                .name("RIME context".into())
                .spawn(move || background_worker(worker_state, path))
                .ok()
                .map(|handle| {
                    Arc::new(WorkerGuard {
                        state: Arc::clone(&state),
                        handle: Mutex::new(Some(handle)),
                    })
                })
        });
        Self {
            state,
            _worker: worker,
        }
    }

    #[cfg(test)]
    pub fn update_active_text(&self, text: &str) {
        self.update_active_inner(None, text);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn update_active_for_window(&self, window: (u64, u32), text: &str) {
        self.update_active_inner(Some(window), text);
    }

    fn update_active_inner(&self, window: Option<(u64, u32)>, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            let mut guard = self.state.inner.lock().unwrap();
            if guard.privacy_locked || guard.restricted {
                return;
            }
            clear_active_locked(&mut guard);
            self.state.publish_snapshot_locked(&guard);
            return;
        }
        {
            let guard = self.state.inner.lock().unwrap();
            if guard.privacy_locked
                || guard.restricted
                || (guard.active_window == window && guard.active_text == trimmed)
            {
                return;
            }
        }
        // Perform CPU-heavy n-gram extraction outside the mutex.
        let tail = tail_chars(trimmed, MAX_ACTIVE_SCAN_CHARS);
        let extracted = extract_terms(tail, 6);
        let active_terms = score_active_terms(&extracted, tail.chars().count().max(1));
        let salient_queries = pick_salient_queries(&extracted, 2);

        let mut guard = self.state.inner.lock().unwrap();
        if guard.privacy_locked || guard.restricted {
            return;
        }
        if guard.active_window == window && guard.active_text == trimmed {
            return;
        }
        if window.is_some() && guard.active_window.is_some() && guard.active_window != window {
            guard.bg_scope = guard.bg_scope.wrapping_add(1);
            guard.bg_terms.clear();
            guard.last_queried_terms.clear();
        }

        guard.active_text.clear();
        guard.active_text.push_str(trimmed);
        guard.active_window = window;
        guard.active_terms = active_terms;
        guard.session_cooc_terms =
            compute_session_cooccurrences(&guard.active_terms, &guard.session_commits);

        if salient_queries.is_empty() {
            guard.active_salient_queries.clear();
            guard.bg_terms.clear();
            guard.last_queried_terms.clear();
            guard.bg_pending_generation = None;
            guard.bg_debounce_until = None;
            self.state.publish_snapshot_locked(&guard);
            return;
        }

        let shares_prev = salient_queries
            .iter()
            .any(|q| guard.last_queried_terms.iter().any(|prev| prev == q));
        if !shares_prev {
            guard.bg_terms.clear();
        }
        let queries_changed = guard.active_salient_queries != salient_queries;
        if queries_changed {
            guard.last_queried_terms.clear();
        }
        guard.active_salient_queries = salient_queries;
        if queries_changed || guard.last_queried_terms != guard.active_salient_queries {
            guard.bg_generation = guard.bg_generation.wrapping_add(1);
            let generation = guard.bg_generation;
            guard.bg_pending_generation = Some(generation);
            guard.bg_debounce_until = Some(Instant::now() + self.state.debounce);
            self.state.notify.notify_one();
        }
        self.state.publish_snapshot_locked(&guard);
    }

    pub fn record_commit(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        {
            let guard = self.state.inner.lock().unwrap();
            if guard.privacy_locked || guard.restricted {
                return;
            }
        }
        // Extract commit n-grams outside the lock to minimize contention.
        let scanned = head_chars(trimmed, MAX_COMMIT_SCAN_CHARS);
        let extracted = extract_terms(scanned, 4);
        if extracted.is_empty() {
            return;
        }
        let mut terms = HashMap::with_capacity(extracted.len().min(MAX_COMMIT_TERMS));
        for item in extracted.into_iter().take(MAX_COMMIT_TERMS) {
            terms.insert(
                item.lower,
                CommitTerm {
                    display: item.display,
                    char_len: item.char_len,
                    first_pos: item.first_pos,
                    last_pos: item.last_pos,
                    is_intact: item.is_intact,
                    has_stop_edge: item.has_stop_edge,
                    is_ascii: item.is_ascii,
                },
            );
        }
        let mut guard = self.state.inner.lock().unwrap();
        if guard.privacy_locked || guard.restricted {
            return;
        }
        if guard.session_commits.len() >= MAX_SESSION_COMMITS {
            guard.session_commits.pop_front();
        }
        guard.session_commits.push_back(SessionCommit { terms });
        if !guard.active_terms.is_empty() {
            guard.session_cooc_terms =
                compute_session_cooccurrences(&guard.active_terms, &guard.session_commits);
            self.state.publish_snapshot_locked(&guard);
        }
    }

    pub fn clear_active(&self) {
        let mut guard = self.state.inner.lock().unwrap();
        clear_active_locked(&mut guard);
        self.state.publish_snapshot_locked(&guard);
        self.state.notify.notify_all();
    }

    pub fn set_restricted(&self, restricted: bool) {
        let mut guard = self.state.inner.lock().unwrap();
        if restricted {
            guard.restricted = true;
            clear_active_locked(&mut guard);
            self.state.publish_snapshot_locked(&guard);
            self.state.notify.notify_all();
        } else {
            guard.restricted = false;
            self.state.publish_snapshot_locked(&guard);
        }
    }

    pub fn set_privacy_locked(&self, locked: bool) {
        let mut guard = self.state.inner.lock().unwrap();
        guard.privacy_locked = locked;
        if locked {
            clear_active_locked(&mut guard);
            guard.session_commits.clear();
        }
        self.state.publish_snapshot_locked(&guard);
        self.state.notify.notify_all();
    }

    #[cfg(test)]
    pub fn format_reply(&self) -> String {
        let snap = self.state.reply_snapshot.read().unwrap();
        (*snap.reply).clone()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn format_reply_for_window(&self, window: (u64, u32)) -> String {
        let snap = self.state.reply_snapshot.read().unwrap();
        if let Some(active_window) = snap.window
            && active_window != window
        {
            return "\n".to_owned();
        }
        (*snap.reply).clone()
    }
}

fn clear_active_locked(guard: &mut Inner) {
    guard.active_text.clear();
    guard.active_window = None;
    guard.active_terms.clear();
    guard.active_salient_queries.clear();
    guard.session_cooc_terms.clear();
    guard.bg_terms.clear();
    guard.last_queried_terms.clear();
    guard.bg_pending_generation = None;
    guard.bg_debounce_until = None;
    guard.bg_scope = guard.bg_scope.wrapping_add(1);
    guard.bg_generation = guard.bg_generation.wrapping_add(1);
}

fn background_worker(state: Arc<RerankerState>, store_path: PathBuf) {
    let mut cached_store: Option<MemoryStore> = None;
    loop {
        let (scope, query_terms) = {
            let mut guard = state.inner.lock().unwrap();
            loop {
                if guard.stop {
                    return;
                }
                if guard.privacy_locked {
                    cached_store = None;
                }
                if guard.privacy_locked || guard.restricted {
                    guard.bg_pending_generation = None;
                    guard.bg_debounce_until = None;
                    guard = state.notify.wait(guard).unwrap();
                    continue;
                }
                let Some(_pending_gen) = guard.bg_pending_generation else {
                    guard = state.notify.wait(guard).unwrap();
                    continue;
                };
                let now = Instant::now();
                if let Some(until) = guard.bg_debounce_until
                    && now < until
                {
                    let (next_guard, _) = state.notify.wait_timeout(guard, until - now).unwrap();
                    guard = next_guard;
                    continue;
                }
                guard.bg_pending_generation = None;
                guard.bg_debounce_until = None;
                if guard.active_salient_queries.is_empty() {
                    guard.bg_terms.clear();
                    state.publish_snapshot_locked(&guard);
                    continue;
                }
                if guard.last_queried_terms == guard.active_salient_queries {
                    continue;
                }
                break (guard.bg_scope, guard.active_salient_queries.clone());
            }
        };

        let terms = query_sqlite_cooccurrences(&mut cached_store, &store_path, &query_terms);

        let mut guard = state.inner.lock().unwrap();
        if !guard.stop
            && !guard.privacy_locked
            && !guard.restricted
            && guard.bg_scope == scope
            && guard.active_salient_queries == query_terms
        {
            guard.bg_terms = terms;
            guard.last_queried_terms = query_terms;
            state.publish_snapshot_locked(&guard);
        }
    }
}

fn query_sqlite_cooccurrences(
    cached_store: &mut Option<MemoryStore>,
    store_path: &Path,
    query_terms: &[String],
) -> Vec<(String, u32)> {
    if query_terms.is_empty() || !store_path.join("memory.sqlite3").exists() {
        return Vec::new();
    }
    if cached_store.is_none() {
        match MemoryStore::open(store_path) {
            Ok(store) => *cached_store = Some(store),
            Err(_) => return Vec::new(),
        }
    }
    let Some(store) = cached_store.as_ref() else {
        return Vec::new();
    };

    let mut seen_ids = HashSet::new();
    let mut matched_texts: Vec<(String, Vec<String>)> = Vec::new();
    let mut had_error = false;
    for query in query_terms {
        if query.trim().is_empty() {
            continue;
        }
        let Ok(commits) = store.recall_for_context(query, BG_RECALL_LIMIT) else {
            had_error = true;
            continue;
        };
        for commit in commits {
            if seen_ids.insert(commit.id) {
                matched_texts.push((commit.text, vec![query.to_lowercase()]));
            }
        }
    }
    if had_error {
        *cached_store = None;
    }
    if matched_texts.is_empty() {
        return Vec::new();
    }

    let query_set: HashSet<String> = query_terms.iter().map(|q| q.to_lowercase()).collect();
    let mut scores: HashMap<String, (String, u32, usize)> = HashMap::new();

    for (text, queries) in &matched_texts {
        let scanned = head_chars(text.trim(), MAX_COMMIT_SCAN_CHARS);
        let extracted = extract_terms(scanned, 4);
        let query_positions: Vec<(usize, usize)> = extracted
            .iter()
            .filter(|t| queries.iter().any(|q| q == &t.lower))
            .map(|t| (t.first_pos, t.last_pos + t.char_len))
            .collect();

        for item in extracted {
            if query_set.contains(&item.lower) {
                continue;
            }
            let item_end = item.last_pos + item.char_len;
            // Skip sliding n-grams that straddle the matched query characters unless intact.
            if !item.is_intact
                && query_positions
                    .iter()
                    .any(|&(q_start, q_end)| item.first_pos < q_end && q_start < item_end)
            {
                continue;
            }
            let min_dist = query_positions
                .iter()
                .map(|&(q_start, q_end)| span_distance(item.first_pos, item_end, q_start, q_end))
                .min()
                .unwrap_or(usize::MAX);
            let adjacency = 20u32.saturating_sub(min_dist.min(10) as u32 * 2);
            let intact_bonus = if item.is_intact { 10 } else { 0 };
            let len_bonus =
                if item.is_ascii || item.char_len == 2 || (item.char_len == 4 && item.is_intact) {
                    6
                } else {
                    0
                };
            let stop_penalty = if item.has_stop_edge { 8 } else { 0 };
            let delta = (22u32 + adjacency + intact_bonus + len_bonus).saturating_sub(stop_penalty);
            if delta == 0 {
                continue;
            }
            let entry = scores
                .entry(item.lower)
                .or_insert_with(|| (item.display, 0, 0));
            entry.1 = entry.1.saturating_add(delta);
            entry.2 += 1;
        }
    }

    let mut ranked: Vec<(String, u32)> = scores
        .into_values()
        .map(|(display, score, df)| {
            let freq_bonus = (df.saturating_sub(1).min(5) as u32) * 14;
            (display, score.saturating_add(freq_bonus).clamp(1, 95))
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(BG_MAX_TERMS);
    ranked
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
    )
}

fn is_cjk_boundary_particle(ch: char) -> bool {
    CJK_BOUNDARY_PARTICLES.contains(ch)
}

fn is_cjk_stop_char(ch: char) -> bool {
    CJK_STOP_CHARS.contains(ch)
}

fn is_cjk_stop_term(term: &str) -> bool {
    if term.chars().all(is_cjk_stop_char) {
        return true;
    }
    CJK_STOP_BIGRAMS.contains(&term)
}

fn is_ascii_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn is_valid_ascii_word(word: &str) -> bool {
    let len = word.len();
    if !(2..=24).contains(&len) {
        return false;
    }
    if !word.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if word.starts_with('-') || word.ends_with('-') || word.starts_with('_') || word.ends_with('_')
    {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    !ASCII_STOPWORDS.contains(&lower.as_str())
}

fn head_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

fn tail_chars(text: &str, max_chars: usize) -> &str {
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    let skip = total - max_chars;
    match text.char_indices().nth(skip) {
        Some((idx, _)) => &text[idx..],
        None => text,
    }
}

fn extract_terms(text: &str, max_cjk_len: usize) -> Vec<ExtractedTerm> {
    let chars: Vec<char> = text.chars().collect();
    let mut map: HashMap<String, ExtractedTerm> = HashMap::new();
    let mut i = 0;

    while i < chars.len() {
        if is_cjk(chars[i]) && !is_cjk_boundary_particle(chars[i]) {
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) && !is_cjk_boundary_particle(chars[i]) {
                i += 1;
            }
            let run = &chars[start..i];
            let run_len = run.len();
            if run_len < 2 {
                continue;
            }
            let cap_len = max_cjk_len.min(run_len);
            for len in 2..=cap_len {
                for offset in 0..=(run_len - len) {
                    let slice = &run[offset..offset + len];
                    let term: String = slice.iter().collect();
                    if is_cjk_stop_term(&term) {
                        continue;
                    }
                    let pos = start + offset;
                    let is_intact = len == run_len;
                    let has_stop_edge =
                        is_cjk_stop_char(slice[0]) || is_cjk_stop_char(slice[len - 1]);
                    upsert_term(
                        &mut map,
                        term.clone(),
                        term,
                        len,
                        pos,
                        is_intact,
                        has_stop_edge,
                        false,
                    );
                }
            }
        } else if is_ascii_word_char(chars[i]) {
            let start = i;
            while i < chars.len() && is_ascii_word_char(chars[i]) {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let trimmed = raw.trim_matches(|ch| ch == '-' || ch == '_');
            if is_valid_ascii_word(trimmed) {
                let lower = trimmed.to_ascii_lowercase();
                upsert_term(
                    &mut map,
                    trimmed.to_owned(),
                    lower,
                    trimmed.len(),
                    start,
                    true,
                    false,
                    true,
                );
            }
        } else {
            i += 1;
        }
    }

    let mut out: Vec<ExtractedTerm> = map.into_values().collect();
    out.sort_by(|a, b| {
        b.last_pos
            .cmp(&a.last_pos)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.lower.cmp(&b.lower))
    });
    out
}

#[allow(clippy::too_many_arguments)]
fn upsert_term(
    map: &mut HashMap<String, ExtractedTerm>,
    display: String,
    lower: String,
    char_len: usize,
    pos: usize,
    is_intact: bool,
    has_stop_edge: bool,
    is_ascii: bool,
) {
    if let Some(existing) = map.get_mut(&lower) {
        existing.count += 1;
        existing.first_pos = existing.first_pos.min(pos);
        if pos >= existing.last_pos {
            existing.last_pos = pos;
            existing.display = display;
        }
        existing.is_intact |= is_intact;
        existing.has_stop_edge &= has_stop_edge;
    } else {
        map.insert(
            lower.clone(),
            ExtractedTerm {
                display,
                lower,
                char_len,
                first_pos: pos,
                last_pos: pos,
                count: 1,
                is_intact,
                has_stop_edge,
                is_ascii,
            },
        );
    }
}

fn score_active_terms(extracted: &[ExtractedTerm], total_chars: usize) -> Vec<(String, u32)> {
    let denom = total_chars.max(1) as f32;
    let mut scored: Vec<(String, u32)> = extracted
        .iter()
        .map(|item| {
            let end_pos = (item.last_pos + item.char_len).min(total_chars);
            let recency = (end_pos as f32 / denom).clamp(0.0, 1.0);
            let base = 80u32 + (recency * 45.0).round() as u32;
            let repeat = (item.count.saturating_sub(1).min(3) as u32) * 5;
            let intact = if item.is_intact { 8 } else { 0 };
            let len_bonus = if item.is_ascii {
                4
            } else {
                match item.char_len {
                    2 | 4 => 4,
                    3 => 2,
                    5 | 6 if item.is_intact => 6,
                    _ => 0,
                }
            };
            let stop_penalty = if item.has_stop_edge { 10 } else { 0 };
            let weight = (base + repeat + intact + len_bonus)
                .saturating_sub(stop_penalty)
                .clamp(80, 140);
            (item.display.clone(), weight)
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored
}

fn pick_salient_queries(extracted: &[ExtractedTerm], max_queries: usize) -> Vec<String> {
    if extracted.is_empty() || max_queries == 0 {
        return Vec::new();
    }
    let mut candidates: Vec<&ExtractedTerm> = extracted.iter().collect();
    candidates.sort_by(|a, b| {
        let rank = |t: &ExtractedTerm| -> (u8, u8, usize, usize, usize) {
            let clean_edge = u8::from(!t.has_stop_edge);
            // Prefer 3..=4 char CJK phrases and >= 3 char ASCII words so SQLite hits the FTS5
            // trigram index directly without matching an overly-long clause.
            let len_tier = if t.is_ascii {
                if t.char_len >= 3 { 3 } else { 2 }
            } else {
                match t.char_len {
                    4 => 4,
                    3 => 3,
                    2 => 2,
                    _ => 1,
                }
            };
            let end_pos = t.last_pos + t.char_len;
            (clean_edge, len_tier, end_pos, t.count, t.char_len)
        };
        rank(b).cmp(&rank(a)).then_with(|| a.lower.cmp(&b.lower))
    });

    let mut chosen: Vec<String> = Vec::with_capacity(max_queries);
    let mut chosen_lower: Vec<String> = Vec::with_capacity(max_queries);
    for cand in candidates {
        if chosen.len() >= max_queries {
            break;
        }
        let overlaps = chosen_lower
            .iter()
            .any(|prev| prev.contains(&cand.lower) || cand.lower.contains(prev));
        if overlaps {
            continue;
        }
        chosen.push(cand.display.clone());
        chosen_lower.push(cand.lower.clone());
    }
    chosen
}

fn span_distance(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> usize {
    if a_end <= b_start {
        b_start - a_end
    } else {
        a_start.saturating_sub(b_end)
    }
}

fn compute_session_cooccurrences(
    active_terms: &[(String, u32)],
    commits: &VecDeque<SessionCommit>,
) -> Vec<(String, u32)> {
    if active_terms.is_empty() || commits.is_empty() {
        return Vec::new();
    }
    let active_lower: HashSet<String> =
        active_terms.iter().map(|(t, _)| t.to_lowercase()).collect();
    let total = commits.len().max(1) as f32;
    let mut scores: HashMap<String, (String, u32, usize)> = HashMap::new();

    for (idx, commit) in commits.iter().enumerate() {
        let mut matched_spans: Vec<(usize, usize)> = Vec::new();
        let mut best_match_len = 0usize;
        for (lower, term) in &commit.terms {
            if active_lower.contains(lower) {
                matched_spans.push((term.first_pos, term.last_pos + term.char_len));
                best_match_len = best_match_len.max(term.char_len);
            }
        }
        if matched_spans.is_empty() {
            continue;
        }
        let recency = 1.0 + 0.5 * ((idx + 1) as f32 / total);
        let match_strength = match best_match_len {
            0..=2 => 18u32,
            3 => 28,
            _ => 40,
        };
        for (lower, term) in &commit.terms {
            if active_lower.contains(lower) {
                continue;
            }
            let term_end = term.last_pos + term.char_len;
            // Skip sliding n-grams that overlap matched active characters; they are boundary
            // artifacts glued onto the topic term rather than distinct co-occurring words.
            if !term.is_intact
                && matched_spans
                    .iter()
                    .any(|&(m_start, m_end)| term.first_pos < m_end && m_start < term_end)
            {
                continue;
            }
            let min_dist = matched_spans
                .iter()
                .map(|&(m_start, m_end)| span_distance(term.first_pos, term_end, m_start, m_end))
                .min()
                .unwrap_or(usize::MAX);
            let adjacency = 24u32.saturating_sub(min_dist.min(12) as u32 * 2);
            let intact_bonus = if term.is_intact { 10 } else { 0 };
            let len_bonus = if term.is_ascii || term.char_len == 2 {
                8
            } else if term.char_len == 4 && term.is_intact {
                6
            } else {
                0
            };
            let stop_penalty = if term.has_stop_edge { 8 } else { 0 };
            let base = (match_strength + adjacency + intact_bonus + len_bonus)
                .saturating_sub(stop_penalty);
            if base == 0 {
                continue;
            }
            let delta = (base as f32 * recency).round() as u32;
            let entry = scores
                .entry(lower.clone())
                .or_insert_with(|| (term.display.clone(), 0, 0));
            entry.1 = entry.1.saturating_add(delta);
            entry.2 += 1;
        }
    }

    let mut ranked: Vec<(String, u32)> = scores
        .into_values()
        .map(|(display, score, df)| {
            let freq_bonus = (df.saturating_sub(1).min(5) as u32) * 18;
            (display, score.saturating_add(freq_bonus).clamp(1, 115))
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(MAX_REPLY_TERMS);
    ranked
}

fn format_merged_reply(
    active_terms: &[(String, u32)],
    session_cooc: &[(String, u32)],
    bg_terms: &[(String, u32)],
) -> String {
    let mut cooc_map: HashMap<String, (String, u32)> = HashMap::new();
    for (term, weight) in session_cooc {
        let lower = term.to_lowercase();
        cooc_map.insert(lower, (term.clone(), *weight));
    }
    for (term, weight) in bg_terms {
        let lower = term.to_lowercase();
        cooc_map
            .entry(lower)
            .and_modify(|(_, existing)| {
                *existing = existing.saturating_add(*weight / 2).clamp(1, 135);
            })
            .or_insert_with(|| (term.clone(), *weight));
    }

    let mut active_merged: Vec<(String, u32)> = Vec::with_capacity(active_terms.len());
    let mut active_keys: HashSet<String> = HashSet::with_capacity(active_terms.len());
    for (term, weight) in active_terms {
        let lower = term.to_lowercase();
        let boosted = if let Some((_, cooc_w)) = cooc_map.get(&lower) {
            weight.saturating_add(*cooc_w / 4).clamp(1, 160)
        } else {
            *weight
        };
        active_keys.insert(lower);
        active_merged.push((term.clone(), boosted));
    }
    active_merged.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut cooc_only: Vec<(String, u32)> = cooc_map
        .into_iter()
        .filter(|(lower, _)| !active_keys.contains(lower))
        .map(|(_, entry)| entry)
        .collect();
    cooc_only.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // Guarantee co-occurrence terms are never starved out by long active drafts.
    let cooc_quota = cooc_only.len().min(MAX_REPLY_TERMS / 2);
    let active_take = active_merged.len().min(MAX_REPLY_TERMS - cooc_quota);
    let cooc_take = cooc_only.len().min(MAX_REPLY_TERMS - active_take);

    let mut combined = Vec::with_capacity(active_take + cooc_take);
    combined.extend(active_merged.into_iter().take(active_take));
    combined.extend(cooc_only.into_iter().take(cooc_take));
    combined.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    format_terms_line(&combined)
}

fn is_safe_wire_term(term: &str) -> bool {
    !term.is_empty()
        && term
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace())
}

pub(crate) fn format_terms_line(terms: &[(String, u32)]) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for (term, weight) in terms {
        if count >= MAX_REPLY_TERMS {
            break;
        }
        if *weight == 0 || !is_safe_wire_term(term) {
            continue;
        }
        let weight_str = weight.to_string();
        let sep_len = usize::from(!out.is_empty());
        // Reserve 1 byte for trailing '\n'.
        if out.len() + sep_len + term.len() + 1 + weight_str.len() + 1 > MAX_REPLY_BYTES {
            break;
        }
        if !out.is_empty() {
            out.push('\t');
        }
        out.push_str(term);
        out.push('\t');
        out.push_str(&weight_str);
        count += 1;
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::NewCommit, test_support::ScratchDir, unix_time_ms};
    use anyhow::Result;

    fn parse_reply(reply: &str) -> HashMap<String, u32> {
        assert!(reply.ends_with('\n'));
        assert!(reply.len() <= MAX_REPLY_BYTES);
        let body = reply.strip_suffix('\n').unwrap();
        if body.is_empty() {
            return HashMap::new();
        }
        let parts: Vec<&str> = body.split('\t').collect();
        assert_eq!(parts.len() % 2, 0);
        let mut map = HashMap::new();
        for pair in parts.chunks_exact(2) {
            let weight: u32 = pair[1].parse().expect("integer weight");
            assert!(weight > 0);
            assert!(is_safe_wire_term(pair[0]));
            map.insert(pair[0].to_owned(), weight);
        }
        assert!(map.len() <= MAX_REPLY_TERMS);
        map
    }

    #[test]
    fn extracts_cjk_and_ascii_terms_skipping_pure_stopwords() {
        let reranker = ContextReranker::default();
        reranker.update_active_text("的是我在没有这个 排查命名管道 tokio_runtime 12345 the and");
        let weights = parse_reply(&reranker.format_reply());
        assert!(weights.contains_key("命名管道"));
        assert!(weights.contains_key("管道"));
        assert!(weights.contains_key("排查"));
        assert!(weights.contains_key("tokio_runtime"));
        assert!(!weights.contains_key("的是"));
        assert!(!weights.contains_key("我在"));
        assert!(!weights.contains_key("没有"));
        assert!(!weights.contains_key("这个"));
        assert!(!weights.contains_key("12345"));
        assert!(!weights.contains_key("the"));
        assert!(!weights.contains_key("and"));
        assert!(*weights.get("命名管道").unwrap() >= 80);
    }

    #[test]
    fn session_cooccurrence_promotes_topic_matched_terms_without_cross_bleed() {
        let reranker = ContextReranker::default();
        reranker.record_commit("昨天修复了命名管道超时问题，顺便改了重试逻辑");
        reranker.record_commit("下班顺路去买菜然后逛超市买水果");

        reranker.update_active_text("今天继续排查命名管道");
        let pipe_reply = parse_reply(&reranker.format_reply());
        assert!(
            pipe_reply.contains_key("超时"),
            "expected 超时 in {pipe_reply:?}"
        );
        assert!(
            !pipe_reply.contains_key("超市"),
            "did not expect 超市 in {pipe_reply:?}"
        );

        reranker.update_active_text("晚上顺路去买菜");
        let market_reply = parse_reply(&reranker.format_reply());
        assert!(
            market_reply.contains_key("超市"),
            "expected 超市 in {market_reply:?}"
        );
        assert!(
            !market_reply.contains_key("超时"),
            "did not expect 超时 in {market_reply:?}"
        );
    }

    #[test]
    fn long_active_draft_does_not_starve_cooccurrence_terms() {
        let reranker = ContextReranker::default();
        reranker.record_commit("命名管道超时导致客户端卡死");
        reranker.update_active_text(
            "今天上午梳理架构文档检查队列调度和日志脱敏策略最后再来排查命名管道",
        );
        let reply = parse_reply(&reranker.format_reply());
        assert!(reply.len() <= MAX_REPLY_TERMS);
        assert!(
            reply.contains_key("超时"),
            "co-occurrence term 超时 should survive long active drafts: {reply:?}"
        );
    }

    #[test]
    fn sqlite_background_cooccurrence_refreshes_and_respects_privacy_lock() -> Result<()> {
        let dir = ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let now = unix_time_ms();
        for (idx, text) in [
            "排查命名管道超时导致写入阻塞",
            "修复命名管道超时重试参数",
            "周末去买菜顺便去超市",
        ]
        .into_iter()
        .enumerate()
        {
            store.insert_commit(&NewCommit {
                timestamp_ms: now + idx as u64 * 1000,
                dwell_ms: None,
                app: "editor.exe".into(),
                window_title: "Notes".into(),
                peer_name: None,
                session_id: idx as u64 + 1,
                origin: "RimeIme".into(),
                reason: "EnterCommit".into(),
                text: text.into(),
            })?;
        }
        drop(store);

        let reranker =
            ContextReranker::with_debounce(Some(dir.path().to_owned()), Duration::from_millis(15));
        reranker.update_active_text("调试命名管道");

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut found_timeout = false;
        while Instant::now() < deadline {
            let reply = parse_reply(&reranker.format_reply());
            if reply.contains_key("超时") {
                assert!(!reply.contains_key("超市"));
                found_timeout = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            found_timeout,
            "expected Layer 2 SQLite lookup to boost 超时"
        );

        // Privacy lock must immediately wipe active + cached bg terms and return "\n".
        reranker.set_privacy_locked(true);
        assert_eq!(reranker.format_reply(), "\n");

        // Updates while locked must be ignored.
        reranker.update_active_text("调试命名管道");
        assert_eq!(reranker.format_reply(), "\n");

        // Unlocking must stay empty until fresh active text arrives.
        reranker.set_privacy_locked(false);
        assert_eq!(reranker.format_reply(), "\n");
        Ok(())
    }

    #[test]
    fn restricted_focus_and_clear_active_immediately_empty_reply() {
        let reranker = ContextReranker::default();
        reranker.record_commit("命名管道超时");
        reranker.update_active_for_window((100, 1000), "命名管道");
        assert_ne!(reranker.format_reply_for_window((100, 1000)), "\n");

        // Different foreground window before UIA catches up must never receive prior window terms.
        assert_eq!(reranker.format_reply_for_window((200, 2000)), "\n");

        // Entering a restricted focus immediately clears active state and suppresses updates.
        reranker.set_restricted(true);
        assert_eq!(reranker.format_reply(), "\n");
        reranker.update_active_text("命名管道");
        assert_eq!(reranker.format_reply(), "\n");

        reranker.set_restricted(false);
        assert_eq!(reranker.format_reply(), "\n");
        reranker.update_active_text("命名管道");
        assert_ne!(reranker.format_reply(), "\n");

        reranker.clear_active();
        assert_eq!(reranker.format_reply(), "\n");
    }

    #[test]
    fn privacy_locked_never_creates_or_opens_sqlite_store() -> Result<()> {
        let dir = ScratchDir::new()?;
        let reranker =
            ContextReranker::with_debounce(Some(dir.path().to_owned()), Duration::from_millis(10));
        reranker.set_privacy_locked(true);
        reranker.update_active_text("命名管道");
        thread::sleep(Duration::from_millis(50));
        assert_eq!(reranker.format_reply(), "\n");
        assert!(!dir.path().join("memory.sqlite3").exists());
        Ok(())
    }

    #[test]
    fn format_terms_line_sanitizes_control_chars_and_enforces_caps() {
        let dirty = vec![
            ("bad\tterm".to_owned(), 100),
            ("bad\nterm".to_owned(), 100),
            ("bad\rterm".to_owned(), 100),
            ("bad\0term".to_owned(), 100),
            ("has space".to_owned(), 100),
            ("zero".to_owned(), 0),
            ("合法词".to_owned(), 120),
        ];
        assert_eq!(format_terms_line(&dirty), "合法词\t120\n");

        // Cap at 32 terms.
        let many: Vec<(String, u32)> = (0..50).map(|i| (format!("term{i:02}"), 100 - i)).collect();
        let line = format_terms_line(&many);
        let parsed = parse_reply(&line);
        assert_eq!(parsed.len(), MAX_REPLY_TERMS);

        // Cap at 2048 bytes even with long UTF-8 terms.
        let huge: Vec<(String, u32)> = (0..32)
            .map(|i| (format!("{}{i:02}", "测".repeat(40)), 999))
            .collect();
        let huge_line = format_terms_line(&huge);
        assert!(huge_line.ends_with('\n'));
        assert!(huge_line.len() <= MAX_REPLY_BYTES);
        assert!(!parse_reply(&huge_line).is_empty());
    }

    #[test]
    fn empty_sqlite_match_does_not_retrigger_worker_for_same_queries() {
        let dir = crate::test_support::ScratchDir::new().unwrap();
        let _store = MemoryStore::open(dir.path()).unwrap();
        let reranker =
            ContextReranker::with_debounce(Some(dir.path().to_owned()), Duration::from_millis(5));
        reranker.update_active_for_window((1, 10), "准备讨论量子计算");
        thread::sleep(Duration::from_millis(60));
        let first_gen = reranker.state.inner.lock().unwrap().bg_generation;
        assert!(reranker.state.inner.lock().unwrap().bg_terms.is_empty());
        assert!(
            !reranker
                .state
                .inner
                .lock()
                .unwrap()
                .last_queried_terms
                .is_empty()
        );
        // Same salient queries with additional trailing text must NOT bump bg_generation.
        reranker.update_active_for_window((1, 10), "准备讨论量子计算!");
        let second_gen = reranker.state.inner.lock().unwrap().bg_generation;
        assert_eq!(first_gen, second_gen);
        // Snapshot reflects active window and clears on mismatched window.
        assert!(!reranker.format_reply_for_window((1, 10)).trim().is_empty());
        assert_eq!(reranker.format_reply_for_window((2, 20)), "\n");
    }
}
