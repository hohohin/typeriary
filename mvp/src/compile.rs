use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use typeriary_poc_privacy_gateway::{
    compiler::{Perspective, PreparedCompilation, SessionDiff},
    gateway::{InferenceBackend, OpenAiCompatBackend},
    ingest::{self, CapturedCommit},
    queue::Queue,
    scrubber::RuleSource,
    vault::{EntityKind, Vault},
};
use zeroize::Zeroizing;

use crate::config::GuiConfig;
use crate::{
    store::{MemoryStore, StoredCompilation, StoredFocusDwell},
    unix_time_ms,
};

const MAX_COMPILE_SESSION_BYTES: usize = 120_000;
const MAX_COMPILE_DWELL_BYTES: usize = 16 * 1024;
const DWELL_OMITTED_NOTE: &str = "\n- …（部分停留记录已省略）";
pub const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileWindow {
    #[default]
    All,
    Today,
    #[serde(rename = "last_7_days", alias = "last7_days")]
    Last7Days,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompileRange {
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct CompileSettings<'a> {
    pub perspective: Perspective,
    pub range: CompileRange,
    pub register_peers: bool,
    pub custom_prompt: Option<&'a str>,
    pub lease_ms: Option<i64>,
}

impl CompileRange {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn for_window(window: CompileWindow, now_ms: u64) -> Self {
        match window {
            CompileWindow::All => Self::all(),
            CompileWindow::Today => Self {
                since_ms: Some(local_midnight_ms(now_ms)),
                until_ms: Some(now_ms),
            },
            CompileWindow::Last7Days => Self {
                since_ms: Some(now_ms.saturating_sub(7 * DAY_MS)),
                until_ms: Some(now_ms),
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn for_window_with_offset(
        window: CompileWindow,
        now_ms: u64,
        utc_offset_ms: i64,
    ) -> Self {
        let since_ms = match window {
            CompileWindow::All => return Self::all(),
            CompileWindow::Today => local_day_start_ms(now_ms, utc_offset_ms),
            CompileWindow::Last7Days => now_ms.saturating_sub(7 * DAY_MS),
        };
        Self {
            since_ms: Some(since_ms),
            until_ms: Some(now_ms),
        }
    }

    /// Explicit endpoints override the corresponding edge of the window.
    pub fn resolve(
        window: CompileWindow,
        since_ms: Option<u64>,
        until_ms: Option<u64>,
    ) -> Result<Self> {
        let defaults = Self::for_window(window, unix_time_ms());
        let range = Self {
            since_ms: since_ms.or(defaults.since_ms),
            until_ms: until_ms.or(defaults.until_ms),
        };
        ensure!(
            !matches!((range.since_ms, range.until_ms), (Some(s), Some(u)) if s > u),
            "since_ms must not exceed until_ms"
        );
        Ok(range)
    }
}

#[cfg(any(test, not(windows)))]
fn local_day_start_ms(now_ms: u64, utc_offset_ms: i64) -> u64 {
    let day = i128::from(DAY_MS);
    let offset = i128::from(utc_offset_ms);
    let local_ms = i128::from(now_ms) + offset;
    let local_midnight = local_ms - local_ms.rem_euclid(day);
    let utc_midnight = local_midnight - offset;
    u64::try_from(utc_midnight.max(0)).unwrap_or(0)
}

/// Computes exact local midnight in Unix milliseconds, accounting for DST transitions on Windows.
#[cfg(windows)]
fn local_midnight_ms(now_ms: u64) -> u64 {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SystemTime) -> i32;
        fn SystemTimeToFileTime(st: *const SystemTime, ft: *mut FileTime) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            tz: *const std::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
        fn TzSpecificLocalTimeToSystemTime(
            tz: *const std::ffi::c_void,
            local: *const SystemTime,
            utc: *mut SystemTime,
        ) -> i32;
    }

    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let Some(ft_ticks) = now_ms
        .checked_mul(10_000)
        .and_then(|t| t.checked_add(EPOCH_DIFF_100NS))
    else {
        return 0;
    };
    let ft = FileTime {
        low: ft_ticks as u32,
        high: (ft_ticks >> 32) as u32,
    };
    let mut utc = SystemTime::default();
    let mut local = SystemTime::default();
    let mut midnight_utc = SystemTime::default();
    let mut out_ft = FileTime::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return now_ms - (now_ms % DAY_MS);
        }
        local.hour = 0;
        local.minute = 0;
        local.second = 0;
        local.milliseconds = 0;
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut midnight_utc) == 0
            || SystemTimeToFileTime(&midnight_utc, &mut out_ft) == 0
        {
            return now_ms - (now_ms % DAY_MS);
        }
    }
    let out_ticks = (u64::from(out_ft.high) << 32) | u64::from(out_ft.low);
    out_ticks.saturating_sub(EPOCH_DIFF_100NS) / 10_000
}

#[cfg(not(windows))]
fn local_midnight_ms(now_ms: u64) -> u64 {
    local_day_start_ms(now_ms, 0)
}

pub fn custom_api_backend(config: &GuiConfig) -> Result<Box<dyn InferenceBackend>> {
    let timeout = Duration::from_secs(config.timeout_secs);
    Ok(Box::new(
        OpenAiCompatBackend::new(
            &config.api_endpoint,
            config.api_key.as_deref(),
            &config.api_model,
            timeout,
            None,
        )?
        .with_prompts(config.prompts.clone()),
    ))
}

fn select_commits_within_budget(
    commits: Vec<CapturedCommit>,
    max_bytes: usize,
) -> Vec<CapturedCommit> {
    let mut selected = Vec::new();
    let mut bytes = 0;
    for commit in commits.into_iter().rev() {
        let size = commit.text.len()
            + commit.process_name.len()
            + commit.window_title.len()
            + commit.peer_name.as_deref().map_or(0, str::len)
            + 32;
        if !selected.is_empty() && bytes + size > max_bytes {
            break;
        }
        bytes += size;
        selected.push(commit);
    }
    selected.reverse();
    selected
}

fn format_focus_dwells(dwells: &[StoredFocusDwell]) -> String {
    let mut groups = BTreeMap::new();
    for dwell in dwells {
        let app = dwell.app.as_str();
        let label = [
            dwell.peer_name.as_deref(),
            Some(dwell.window_title.as_str()),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .unwrap_or(app);
        let (duration, sessions, commits) =
            groups.entry((app, label)).or_insert((0u64, 0usize, 0usize));
        *duration = duration.saturating_add(dwell.duration_ms);
        *sessions += 1;
        *commits = commits.saturating_add(dwell.commit_count);
    }
    let mut entries: Vec<_> = groups.into_iter().collect();
    entries.sort_by_key(|((app, label), (duration, _, _))| {
        (std::cmp::Reverse(*duration), *app, *label)
    });
    let mut summary = String::from("[思考停留汇总]");
    let mut omitted = false;
    let total = entries.len();
    for (idx, ((app, label), (duration, sessions, commits))) in entries.into_iter().enumerate() {
        let mut line = String::new();
        write!(
            line,
            "\n- {app} | {label}: 停留 {}（{sessions} 次聚焦，发送 {commits} 条）",
            ingest::format_dwell_duration(duration)
        )
        .expect("writing to String");
        let reserve = if omitted || idx + 1 < total {
            DWELL_OMITTED_NOTE.len()
        } else {
            0
        };
        if summary.len() + line.len() + reserve <= MAX_COMPILE_DWELL_BYTES {
            summary.push_str(&line);
        } else {
            omitted = true;
        }
    }
    if omitted && summary.len() + DWELL_OMITTED_NOTE.len() <= MAX_COMPILE_DWELL_BYTES {
        summary.push_str(DWELL_OMITTED_NOTE);
    }
    summary
}

pub fn compile_memories_in_range(
    store: &MemoryStore,
    vault: &mut Vault,
    queue: &mut Queue,
    backend: &dyn InferenceBackend,
    options: CompileSettings<'_>,
    audit: impl FnOnce(&[SessionDiff]) -> Result<()>,
) -> Result<StoredCompilation> {
    let CompileSettings {
        perspective,
        range,
        register_peers,
        custom_prompt,
        lease_ms,
    } = options;
    let commits: Vec<CapturedCommit> = store
        .active_commits_in_range(range.since_ms, range.until_ms, None)?
        .into_iter()
        .map(Into::into)
        .collect();
    let commits = select_commits_within_budget(commits, MAX_COMPILE_SESSION_BYTES);
    ensure!(!commits.is_empty(), "no active memories to compile");
    let dwells = store.focus_dwells_in_range(range.since_ms, range.until_ms, None)?;
    let peers: BTreeSet<_> = commits
        .iter()
        .filter_map(|c| c.peer_name.as_deref())
        .chain(dwells.iter().filter_map(|d| d.peer_name.as_deref()))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let mut anonymous_peers = BTreeSet::new();
    if register_peers {
        for &peer in &peers {
            if typeriary_poc_privacy_gateway::vault::contains_reserved_token(peer) {
                anonymous_peers.insert(peer);
                continue;
            }
            let protected = vault.protect(peer)?;
            if protected.diff.iter().any(|hit| hit.rule_source.is_secret()) {
                // Adapter labels can themselves contain credentials. Never register those.
                anonymous_peers.insert(peer);
                continue;
            }
            let already_registered = protected.diff.iter().any(|hit| {
                matches!(
                    hit.rule_source,
                    RuleSource::EntityPerson | RuleSource::EntityProject
                ) && hit.start_byte == 0
                    && hit.end_byte == peer.len()
            });
            if !already_registered {
                vault
                    .register(EntityKind::Person, peer, &[])
                    .context("register captured peer in vault")?;
            }
        }
    } else {
        anonymous_peers = peers;
    }
    let mut sessions = Zeroizing::new(ingest::format_sessions(&commits));
    if !dwells.is_empty() {
        sessions.push(format_focus_dwells(&dwells));
    }
    let mut anonymous_diff = if !anonymous_peers.is_empty() {
        ingest::mask_unregistered_peers(vault, &mut sessions, &anonymous_peers)?
    } else {
        Vec::new()
    };
    let (prepared, mut diff) =
        PreparedCompilation::prepare_with_prompt(vault, perspective, &sessions, custom_prompt)?;
    if !anonymous_diff.is_empty() {
        diff.append(&mut anonymous_diff);
        diff.sort_by_key(|row| (row.session_index, row.hit.start_byte));
    }
    audit(&diff)?;
    // Discard stale RETRY_WAIT jobs from prior outages so recovering runs only this interactive compile.
    let _ = queue.cancel_retry_wait();
    let id = queue.enqueue(&prepared)?;
    if let Some(lease_ms) = lease_ms {
        queue.drain_with_lease(vault, backend, lease_ms)?;
    } else {
        queue.drain(vault, backend)?;
    }
    let Some(report) = queue.result(id, vault)? else {
        let job = queue
            .job(id)?
            .ok_or_else(|| anyhow!("compilation job {id} is missing"))?;
        let reason = job.last_error.as_deref().unwrap_or("result is not ready");
        bail!("compilation job {id} is {:?} ({reason})", job.state);
    };
    store.save_compilation(unix_time_ms(), commits.len(), &report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(timestamp_ms: u64, text: &str) -> CapturedCommit {
        CapturedCommit {
            timestamp_ms,
            dwell_ms: None,
            text: text.into(),
            process_name: "app".into(),
            window_title: "会".into(),
            peer_name: Some("人".into()),
            origin: String::new(),
            reason: String::new(),
            session_id: 1,
        }
    }

    #[test]
    fn keeps_all_commits_in_order_when_they_fit() {
        let commits = vec![commit(1, "a"), commit(2, "b")];
        assert_eq!(select_commits_within_budget(commits.clone(), 84), commits);
    }

    #[test]
    fn keeps_only_the_newest_contiguous_commits_in_order() {
        let commits = vec![
            commit(1, "a"),
            commit(2, "older"),
            commit(3, "c"),
            commit(4, "d"),
        ];
        assert_eq!(
            select_commits_within_budget(commits.clone(), 126),
            commits[2..]
        );
    }

    #[test]
    fn keeps_the_newest_commit_even_if_it_exceeds_the_budget() {
        let latest = commit(2, "latest");
        assert_eq!(
            select_commits_within_budget(vec![commit(1, "a"), latest.clone()], 1),
            [latest]
        );
    }

    #[test]
    fn local_day_and_rolling_windows_include_now_and_saturate_at_epoch() {
        const HOUR_MS: u64 = 3_600_000;
        let now = DAY_MS * 10 + 123;
        assert_eq!(
            CompileRange::for_window_with_offset(CompileWindow::All, now, 8 * HOUR_MS as i64),
            CompileRange::all()
        );
        assert_eq!(
            CompileRange::all(),
            CompileRange {
                since_ms: None,
                until_ms: None
            }
        );
        for (window, now, offset_ms, since) in [
            (CompileWindow::Today, now, 0, 10 * DAY_MS),
            (CompileWindow::Today, DAY_MS, 0, DAY_MS),
            // UTC+8: 00:00:00.123 UTC is 08:00:00.123 local, so local midnight was 8h earlier.
            (CompileWindow::Today, now, 8 * HOUR_MS as i64, 10 * DAY_MS - 8 * HOUR_MS),
            // UTC+8: 23:00:00 UTC on day 9 is 07:00:00 local on day 10 -> same local day!
            (CompileWindow::Today, 10 * DAY_MS - HOUR_MS, 8 * HOUR_MS as i64, 10 * DAY_MS - 8 * HOUR_MS),
            // UTC-5: 01:00:00 UTC on day 10 is 20:00:00 local on day 9 -> local midnight at 05:00 UTC day 9.
            (CompileWindow::Today, 10 * DAY_MS + HOUR_MS, -5 * HOUR_MS as i64, 9 * DAY_MS + 5 * HOUR_MS),
            // Saturation at Unix epoch for positive and negative offsets.
            (CompileWindow::Today, HOUR_MS, 8 * HOUR_MS as i64, 0),
            (CompileWindow::Today, HOUR_MS, -5 * HOUR_MS as i64, 0),
            (CompileWindow::Last7Days, now, 8 * HOUR_MS as i64, 3 * DAY_MS + 123),
            (CompileWindow::Last7Days, 42, -5 * HOUR_MS as i64, 0),
        ] {
            assert_eq!(
                CompileRange::for_window_with_offset(window, now, offset_ms),
                CompileRange {
                    since_ms: Some(since),
                    until_ms: Some(now)
                }
            );
        }
        let today = CompileRange::for_window(CompileWindow::Today, now);
        assert_eq!(today.until_ms, Some(now));
        let since = today.since_ms.unwrap();
        assert!(since <= now && now - since < DAY_MS + HOUR_MS);
    }

    #[test]
    fn format_focus_dwells_caps_output_at_max_bytes() {
        let dwells: Vec<StoredFocusDwell> = (0..500)
            .map(|i| StoredFocusDwell {
                id: i,
                started_at_ms: 0,
                ended_at_ms: 2_000,
                duration_ms: 2_000 + i as u64,
                app: "chat.exe".into(),
                window_title: format!("工作群聊会话窗口-{i:04}-{}", "长标题".repeat(10)),
                peer_name: Some(format!("联系人{i:04}")),
                control_id: i as u64,
                commit_count: 1,
            })
            .collect();
        let summary = format_focus_dwells(&dwells);
        assert!(summary.len() <= MAX_COMPILE_DWELL_BYTES);
        assert!(summary.starts_with("[思考停留汇总]\n"));
        assert!(summary.ends_with(DWELL_OMITTED_NOTE));
        // Longest dwell is retained first.
        assert!(summary.contains("联系人0499"));
    }

    #[test]
    fn unregistered_and_secret_peers_without_dwells_are_masked_and_never_stored_in_vault() -> Result<()> {
        use typeriary_poc_privacy_gateway::gateway::MockBackend;

        // Case 1: register_peers = false without dwells masks peers as [SECRET] and leaves vault empty.
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let mut normal = commit(1000, "跟进版本发布");
        normal.peer_name = Some("合成测试人".into());
        store.insert_commit(&normal.into())?;
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let backend = MockBackend::default();
        let report = compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            CompileSettings {
                perspective: Perspective::Daily,
                range: CompileRange::all(),
                register_peers: false,
                ..Default::default()
            },
            |diff| {
                assert!(diff.iter().any(|d| d.hit.original_span == "合成测试人"
                    && d.hit.masked_token == "[SECRET]"));
                Ok(())
            },
        )?;
        assert!(vault.list_entities()?.is_empty());
        assert!(!report.report_markdown.contains("合成测试人"));
        assert!(report.report_markdown.contains("[SECRET]"));

        // Case 2: register_peers = true without dwells and secret in peer_name keeps [SECRET] and does NOT register in vault.
        let dir2 = crate::test_support::ScratchDir::new()?;
        let mut store2 = MemoryStore::open(dir2.path())?;
        let mut secret_peer = commit(2000, "发送凭证配置");
        secret_peer.peer_name = Some("测试 sk-privateFixture03".into());
        store2.insert_commit(&secret_peer.into())?;
        let mut vault2 = Vault::in_memory(&Vault::generate_key())?;
        let mut queue2 = Queue::in_memory()?;
        let report2 = compile_memories_in_range(
            &store2,
            &mut vault2,
            &mut queue2,
            &backend,
            CompileSettings {
                perspective: Perspective::Daily,
                range: CompileRange::all(),
                register_peers: true,
                ..Default::default()
            },
            |diff| {
                assert!(diff.iter().any(|d| d.hit.masked_token == "[SECRET]"));
                Ok(())
            },
        )?;
        assert!(vault2.list_entities()?.is_empty());
        assert!(!report2.report_markdown.contains("sk-privateFixture03"));
        assert!(!report2.report_markdown.contains("测试 sk-privateFixture03"));
        assert!(report2.report_markdown.contains("[SECRET]"));
        Ok(())
    }

    #[test]
    fn compilation_queues_only_masked_in_range_dwell_totals() -> Result<()> {
        use crate::store::NewFocusDwell;
        use typeriary_poc_privacy_gateway::gateway::MockBackend;
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let mut memory = commit(1000, "周报");
        memory.peer_name = None;
        store.insert_commit(&memory.into())?;
        let queue_path = dir.path().join("queue.sqlite3");
        let mut queue = Queue::open(&queue_path)?;
        let db = rusqlite::Connection::open(queue_path)?;
        let payload = || -> Result<Vec<String>> {
            let json: String = db.query_row(
                "SELECT payload FROM jobs ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            Ok(
                serde_json::from_str::<serde_json::Value>(&json)?["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap().to_owned())
                    .collect(),
            )
        };
        let backend = MockBackend::default();
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let range = CompileRange {
            since_ms: Some(1000),
            until_ms: Some(7000),
        };
        compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            CompileSettings {
                perspective: Perspective::Daily,
                range,
                register_peers: true,
                ..Default::default()
            },
            |_| Ok(()),
        )?;
        assert_eq!(payload()?, ["[app | 会]\n- 周报"]);
        for (end, duration, peer, title, count) in [
            (2000, 1000, Some("合成甲"), "标题一", 0),
            (4000, 2000, Some("合成甲"), "标题二", 2),
            (5000, 1000, None, "sk-testFixture01", 0),
            (6000, 1000, None, "", 0),
            (7000, 1500, Some("测试 sk-privateFixture02"), "", 1),
            (8000, 2000, Some("范围外"), "", 1),
        ] {
            store.insert_focus_dwell(&NewFocusDwell {
                started_at_ms: end - duration,
                ended_at_ms: end,
                duration_ms: duration,
                peer_name: peer.map(str::to_owned),
                app: "chat".into(),
                control_id: 1,
                window_title: title.into(),
                commit_count: count,
            })?;
        }
        for (register, label) in [(false, "[SECRET]"), (true, "[P1]")] {
            compile_memories_in_range(
                &store,
                &mut vault,
                &mut queue,
                &backend,
                CompileSettings {
                    perspective: Perspective::Daily,
                    range,
                    register_peers: register,
                    ..Default::default()
                },
                |diff| {
                    assert!(diff.iter().any(|d| d.session_index == 1
                        && d.hit.original_span == "合成甲"
                        && d.hit.masked_token == label));
                    Ok(())
                },
            )?;
            let sessions = payload()?;
            assert_eq!(sessions.len(), 2);
            let summary = &sessions[1];
            assert!(summary.starts_with("[思考停留汇总]\n"));
            assert!(summary.contains(&format!("- chat | {label}: 停留 3s（2 次聚焦，发送 2 条）")));
            assert!(summary.contains("- chat | [SECRET]: 停留 1s（1 次聚焦，发送 0 条）"));
            assert!(summary.contains("- chat | chat: 停留 1s（1 次聚焦，发送 0 条）"));
            assert!(summary.contains("- chat | [SECRET]: 停留 1s（1 次聚焦，发送 1 条）"));
            for private in [
                "合成甲",
                "sk-testFixture01",
                "sk-privateFixture02",
                "范围外",
                "标题",
            ] {
                assert!(!summary.contains(private));
            }
            assert_eq!(vault.list_entities()?.len(), usize::from(register));
        }
        let err = compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            CompileSettings {
                perspective: Perspective::Daily,
                range: CompileRange {
                    since_ms: Some(8000),
                    until_ms: None,
                },
                register_peers: true,
                ..Default::default()
            },
            |_| panic!("empty commit range reached audit"),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "no active memories to compile");
        Ok(())
    }

    #[test]
    fn only_in_range_commits_reach_registration_audit_and_report() -> Result<()> {
        use typeriary_poc_privacy_gateway::gateway::MockBackend;
        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        for (ts, peer) in [(1, "Outside"), (2, "Inside")] {
            let mut c = commit(ts, &format!("Meet with {peer}"));
            c.peer_name = Some(peer.into());
            store.insert_commit(&c.into())?;
        }
        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        let mut queue = Queue::in_memory()?;
        let backend = MockBackend::default();
        let report = compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            CompileSettings {
                perspective: Perspective::Daily,
                range: CompileRange {
                    since_ms: Some(2),
                    until_ms: Some(2),
                },
                register_peers: true,
                ..Default::default()
            },
            |diff| {
                assert!(diff.iter().any(|row| row.hit.original_span == "Inside"));
                Ok(())
            },
        )?;
        assert_eq!(report.commit_count, 1);
        assert!(report.report_markdown.contains("Inside"));
        assert!(!report.report_markdown.contains("Outside"));
        assert_eq!(vault.list_entities()?.len(), 1);
        assert!(
            compile_memories_in_range(
                &store,
                &mut vault,
                &mut queue,
                &backend,
                CompileSettings {
                    perspective: Perspective::Daily,
                    range: CompileRange {
                        since_ms: Some(3),
                        until_ms: None,
                    },
                    register_peers: true,
                    ..Default::default()
                },
                |_| panic!("unexpected audit")
            )
            .is_err()
        );
        assert_eq!(store.list_compilations(None, 10)?.len(), 1);
        Ok(())
    }

    #[test]
    fn peer_matching_existing_project_and_custom_prompt_are_protected_without_crashing() -> Result<()> {
        use typeriary_poc_privacy_gateway::gateway::{BackendResult, MockBackend};
        struct PromptCapture(std::sync::Mutex<Option<String>>);
        impl InferenceBackend for PromptCapture {
            fn health_check(&self) -> BackendResult<()> {
                Ok(())
            }
            fn compile(
                &self,
                request: &PreparedCompilation,
            ) -> BackendResult<typeriary_poc_privacy_gateway::compiler::Compilation> {
                *self.0.lock().unwrap() = request.custom_prompt().map(str::to_owned);
                MockBackend::default().compile(request)
            }
        }

        let dir = crate::test_support::ScratchDir::new()?;
        let mut store = MemoryStore::open(dir.path())?;
        let mut c = commit(1000, "跟进星辰平台-hotfix2分支并同步张总");
        c.peer_name = Some(" 星辰平台 ".into());
        store.insert_commit(&c.into())?;

        let mut vault = Vault::in_memory(&Vault::generate_key())?;
        vault.register(EntityKind::Project, "星辰平台", &[])?;
        vault.register(EntityKind::Person, "张总", &[])?;
        let mut queue = Queue::in_memory()?;
        let backend = PromptCapture(std::sync::Mutex::new(None));

        let report = compile_memories_in_range(
            &store,
            &mut vault,
            &mut queue,
            &backend,
            CompileSettings {
                perspective: Perspective::Daily,
                range: CompileRange::all(),
                register_peers: true,
                custom_prompt: Some("重点关注星辰平台与张总的结论，不要泄露 sk-secretTest1234"),
                lease_ms: None,
            },
            |_| Ok(()),
        )?;
        let seen_prompt = backend.0.lock().unwrap().clone().unwrap();
        assert!(seen_prompt.contains("[PROJ_1]"));
        assert!(seen_prompt.contains("[P1]"));
        assert!(seen_prompt.contains("[SECRET]"));
        assert!(!seen_prompt.contains("星辰平台"));
        assert!(!seen_prompt.contains("张总"));
        assert!(!seen_prompt.contains("sk-secretTest1234"));
        // Rehydrated report must keep 星辰平台 intact (not clobbered by STRONG_PASSWORD_TOKEN on [PROJ_1]-hotfix2).
        assert!(report.report_markdown.contains("星辰平台-hotfix2"));
        assert!(report.report_markdown.contains("张总"));
        Ok(())
    }
}
