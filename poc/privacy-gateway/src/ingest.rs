use std::{
    collections::BTreeSet,
    fs::OpenOptions,
    io::{BufRead, BufReader},
    path::Path,
    sync::LazyLock,
};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    compiler::{Compilation, SessionDiff},
    scrubber::{self, Hit, RuleSource},
    vault::Vault,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedCommit {
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dwell_ms: Option<u64>,
    pub text: String,
    pub origin: String,
    pub reason: String,
    pub session_id: u64,
    pub process_name: String,
    pub window_title: String,
    pub peer_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoalesceReport {
    pub raw_count: usize,
    pub coalesced: Vec<CapturedCommit>,
    pub dropped_noise: usize,
    pub peers: Vec<String>,
}

pub fn read_ndjson_file(path: &Path) -> Result<Vec<CapturedCommit>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.share_mode(0x7); // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    read_ndjson(BufReader::new(options.open(path)?))
}

/// Read commits through the current end of the input, skipping malformed lines.
pub fn read_ndjson(mut reader: impl BufRead) -> Result<Vec<CapturedCommit>> {
    let mut commits = Vec::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        commits.extend(parse_commit(&line));
        line.clear();
    }
    Ok(commits)
}

pub fn parse_ndjson_str(content: &str) -> Vec<CapturedCommit> {
    content
        .lines()
        .filter_map(|line| parse_commit(line.as_bytes()))
        .collect()
}

fn parse_commit(line: &[u8]) -> Option<CapturedCommit> {
    let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
    let record: Value = serde_json::from_slice(line).ok()?;
    let data = &record["data"];
    if record["type"].as_str() != Some("commit") || !data.is_object() {
        return None;
    }
    let context = &data["context"];
    Some(CapturedCommit {
        timestamp_ms: record["timestamp_ms"].as_u64().unwrap_or_default(),
        dwell_ms: data["dwell_ms"].as_u64(),
        text: data["text"].as_str().unwrap_or_default().to_owned(),
        origin: data["origin"].as_str().unwrap_or_default().to_owned(),
        reason: data["reason"].as_str().unwrap_or_default().to_owned(),
        session_id: data["session_id"].as_u64().unwrap_or_default(),
        process_name: context["process_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        window_title: context["window_title"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        peer_name: context["peer_name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
    })
}

pub fn should_coalesce_draft(
    prev_text: &str,
    prev_reason: &str,
    prev_ts_ms: u64,
    next_text: &str,
    next_ts_ms: u64,
) -> bool {
    if prev_reason != "IdleTimeout" || next_ts_ms.saturating_sub(prev_ts_ms) > 120_000 {
        return false;
    }
    if next_text.starts_with(prev_text) || prev_text.starts_with(next_text) {
        return true;
    }

    let prev_len = prev_text.chars().count();
    let next_len = next_text.chars().count();
    prev_len >= 4
        && next_len >= 4
        && prev_text
            .chars()
            .zip(next_text.chars())
            .take_while(|(prev, next)| prev == next)
            .count()
            >= (prev_len * 3).div_ceil(5)
}

static PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{P}\s[:punct:]]*$").unwrap());
static TWO_DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Nd}{2}$").unwrap());

pub fn is_noise_commit(text: &str, reason: &str) -> bool {
    let text = text.trim();
    if PUNCTUATION.is_match(text) || (reason == "IdleTimeout" && text.len() == 1) {
        return true;
    }
    let mut chars = text.chars();
    chars.next() == chars.next() && TWO_DIGITS.is_match(text)
}

/// Coalesce neighboring commits in log order after filtering noise.
pub fn coalesce_commits(commits: Vec<CapturedCommit>) -> CoalesceReport {
    let raw_count = commits.len();
    let mut coalesced: Vec<CapturedCommit> = Vec::new();
    let mut dropped_noise = 0;
    for commit in commits {
        if is_noise_commit(&commit.text, &commit.reason) {
            dropped_noise += 1;
            continue;
        }
        let replaces_draft = coalesced.last().is_some_and(|previous| {
            previous.process_name == commit.process_name
                && previous.session_id == commit.session_id
                && should_coalesce_draft(
                    &previous.text,
                    &previous.reason,
                    previous.timestamp_ms,
                    &commit.text,
                    commit.timestamp_ms,
                )
        });
        if replaces_draft {
            coalesced.pop();
        }
        if let Some(previous) = coalesced.last_mut() {
            if previous.process_name == commit.process_name
                && previous.peer_name == commit.peer_name
                && previous.text == commit.text
                && commit.timestamp_ms.abs_diff(previous.timestamp_ms) <= 10_000
            {
                if replaces_draft {
                    *previous = commit;
                }
                continue;
            }
        }
        coalesced.push(commit);
    }
    let peers: BTreeSet<_> = coalesced
        .iter()
        .filter_map(|commit| commit.peer_name.as_ref())
        .filter(|name| !name.trim().is_empty())
        .cloned()
        .collect();
    CoalesceReport {
        raw_count,
        coalesced,
        dropped_noise,
        peers: peers.into_iter().collect(),
    }
}

pub fn format_dwell_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 if seconds % 60 == 0 => format!("{}m", seconds / 60),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

/// Protect known contact names without creating persistent vault mappings.
/// Combine hits on the original bytes so an overlapping name cannot break a credential mask.
pub fn mask_unregistered_peers(
    vault: &Vault,
    sessions: &mut [String],
    peers: &BTreeSet<&str>,
) -> Result<Vec<SessionDiff>> {
    use aho_corasick::{AhoCorasick, MatchKind};
    use zeroize::Zeroize;

    let redactor = vault.redactor()?;
    let (names, rules): (Vec<_>, Vec<_>) = peers
        .iter()
        .copied()
        .filter(|peer| !peer.trim().is_empty())
        .filter_map(|peer| {
            let protected = redactor.protect(peer);
            if protected.diff.iter().any(|hit| {
                !hit.rule_source.is_secret() && hit.start_byte == 0 && hit.end_byte == peer.len()
            }) {
                return None;
            }
            let rule = protected
                .diff
                .iter()
                .find(|hit| hit.rule_source.is_secret())
                .map_or(RuleSource::EntityPerson, |hit| hit.rule_source);
            Some((peer, rule))
        })
        .unzip();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let matcher = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(names)?;
    let mut audit = Vec::new();
    for (session_index, session) in sessions.iter_mut().enumerate() {
        if !matcher.is_match(session.as_str()) {
            continue;
        }
        let protected = redactor.protect(session);
        let mut hits: Vec<_> = matcher
            .find_iter(session.as_str())
            .filter(|m| {
                let i = protected
                    .diff
                    .partition_point(|hit| hit.end_byte <= m.start());
                !protected
                    .diff
                    .get(i)
                    .is_some_and(|hit| hit.start_byte <= m.start() && m.end() <= hit.end_byte)
            })
            .map(|m| Hit {
                range: m.range(),
                token: scrubber::SECRET.into(),
                rule: rules[m.pattern().as_usize()],
            })
            .collect();
        if hits.is_empty() {
            continue;
        }
        hits.extend(
            session
                .match_indices(scrubber::SECRET)
                .map(|(start, token)| Hit {
                    range: start..start + token.len(),
                    token: token.into(),
                    rule: RuleSource::RegexSecret,
                }),
        );
        hits.extend(protected.diff.iter().map(|h| Hit {
            range: h.start_byte..h.end_byte,
            token: h.masked_token.clone(),
            rule: h.rule_source,
        }));
        let masked = scrubber::apply(session, hits);
        session.zeroize();
        *session = masked.text;
        audit.extend(
            masked
                .diff
                .into_iter()
                .map(|hit| SessionDiff { session_index, hit }),
        );
    }
    Ok(audit)
}

pub fn format_sessions(commits: &[CapturedCommit]) -> Vec<String> {
    let mut sessions: Vec<String> = Vec::new();
    let mut previous_group = None;
    for commit in commits {
        let process = commit.process_name.as_str();
        let label = [
            commit.peer_name.as_deref().unwrap_or_default(),
            commit.window_title.as_str(),
        ]
        .into_iter()
        .find(|label| !label.trim().is_empty())
        .unwrap_or(process);
        let group = (process, label);
        if previous_group != Some(group) {
            let display_process = if process.trim().is_empty() {
                "Unknown process"
            } else {
                process
            };
            let display_label = if label.trim().is_empty() {
                display_process
            } else {
                label
            };
            sessions.push(format!("[{display_process} | {display_label}]"));
            previous_group = Some(group);
        }
        let session = sessions.last_mut().expect("session for the current group");
        session.push_str("\n- ");
        session.push_str(&commit.text);
        if let Some(ms) = commit.dwell_ms.filter(|&ms| ms >= 1000) {
            session.push_str(&format!(" (停留 {})", format_dwell_duration(ms)));
        }
    }
    sessions
}

pub fn render_compilation_markdown(compilation: &Compilation) -> String {
    match compilation {
        Compilation::Daily {
            main_work,
            problems,
            side_tracks,
        } => {
            let mut output = String::from("# 日报\n");
            markdown_list_with_empty(&mut output, "主要做了什么", main_work, "_无。_");
            markdown_list_with_empty(&mut output, "遇到了什么问题", problems, "_无。_");
            markdown_list_with_empty(&mut output, "支线内容", side_tracks, "_无。_");
            output
        }
        Compilation::Weekly {
            summary,
            highlights,
            commitments,
        } => {
            let mut output = format!("# Weekly Report\n\n## Summary\n\n{summary}\n");
            markdown_list(&mut output, "Highlights", highlights);
            markdown_list(&mut output, "Commitments", commitments);
            output
        }
        Compilation::Handoff {
            status,
            next_steps,
            open_questions,
        } => {
            let mut output = format!("# Handoff\n\n## Status\n\n{status}\n");
            markdown_list(&mut output, "Next Steps", next_steps);
            markdown_list(&mut output, "Open Questions", open_questions);
            output
        }
    }
}

fn markdown_list(output: &mut String, heading: &str, items: &[String]) {
    markdown_list_with_empty(output, heading, items, "_None._");
}

fn markdown_list_with_empty(output: &mut String, heading: &str, items: &[String], empty: &str) {
    output.push_str(&format!("\n## {heading}\n\n"));
    if items.is_empty() {
        output.push_str(empty);
        output.push('\n');
    }
    for item in items {
        let text = item.strip_prefix("- ").unwrap_or(item);
        output.push_str("- ");
        output.push_str(&text.replace('\n', "\n  "));
        output.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(timestamp_ms: u64, text: &str, reason: &str) -> CapturedCommit {
        CapturedCommit {
            timestamp_ms,
            dwell_ms: None,
            text: text.into(),
            origin: "Keyboard".into(),
            reason: reason.into(),
            session_id: 1,
            process_name: "Weixin.exe".into(),
            window_title: "微信".into(),
            peer_name: Some("张三".into()),
        }
    }

    #[test]
    fn renders_optional_ndjson_dwell_only_for_whole_seconds() {
        let commits = parse_ndjson_str(concat!(
            r#"{"type":"commit","data":{"text":"一","dwell_ms":65000}}"#,
            "\n",
            r#"{"type":"commit","data":{"text":"二","dwell_ms":999}}"#,
            "\n",
            r#"{"type":"commit","data":{"text":"三"}}"#,
        ));
        assert_eq!(
            commits.iter().map(|c| c.dwell_ms).collect::<Vec<_>>(),
            [Some(65000), Some(999), None]
        );
        assert_eq!(
            format_sessions(&commits),
            ["[Unknown process | Unknown process]\n- 一 (停留 1m05s)\n- 二\n- 三"]
        );
        for (ms, expected) in [
            (45_999, "45s"),
            (60_000, "1m"),
            (3_600_000, "1h00m"),
            (3_719_999, "1h01m"),
        ] {
            assert_eq!(format_dwell_duration(ms), expected);
        }
    }

    #[test]
    fn parses_capture_logs_from_multiple_apps_and_skips_bad_lines() -> Result<()> {
        let log = concat!(
            "\u{feff}",
            r#"{"timestamp_ms":1,"type":"commit","data":{"text":"Update the docs","origin":"Keyboard","reason":"IdleTimeout","session_id":3,"context":{"process_name":"antigravity.exe","window_title":"Editor"}}}"#,
            "\r\n",
            "\n{bad json\n",
            r#"{"timestamp_ms":2,"type":"context","data":{"process_name":"Weixin.exe"}}"#,
            "\n",
            r#"{"timestamp_ms":3,"type":"commit","data":{"text":"收到","origin":"Ocr","reason":"SendClear","session_id":7,"context":{"process_name":"Weixin.exe","window_title":"微信","peer_name":"张三"}}}"#,
            "\n",
            r#"{"timestamp_ms":4,"type":"commit","data":{"text":"开会","context":{"process_name":"dingtalk.exe","peer_name":null}}}"#,
            "\n",
            r#"{"type":"commit","data":{"text":"好"}}"#,
            "\n",
            r#"{"timestamp_ms":5,"type":"commit","data":{"text":"still being writ"#,
        );
        let commits = parse_ndjson_str(log);
        assert_eq!(commits.len(), 4);
        assert_eq!(commits[0].process_name, "antigravity.exe");
        assert_eq!(commits[0].window_title, "Editor");
        assert_eq!(commits[0].peer_name, None);
        assert_eq!(
            commits[1],
            CapturedCommit {
                origin: "Ocr".into(),
                session_id: 7,
                ..commit(3, "收到", "SendClear")
            }
        );
        assert_eq!(commits[2].process_name, "dingtalk.exe");
        assert_eq!(commits[2].peer_name, None);
        assert_eq!(commits[2].session_id, 0);
        assert_eq!(commits[2].reason, "");
        assert_eq!(commits[3].timestamp_ms, 0);
        assert_eq!(commits[3].process_name, "");

        let bytes = [b"\xff\n".as_slice(), log.as_bytes()].concat();
        assert_eq!(read_ndjson(bytes.as_slice())?, commits);
        Ok(())
    }

    #[test]
    fn idle_drafts_coalesce_into_the_latest_send_clear() {
        let final_commit = CapturedCommit {
            origin: "Ocr".into(),
            ..commit(90_000, "明天下午发出清单", "SendClear")
        };
        let report = coalesce_commits(vec![
            commit(10_000, "明天下午开会", "IdleTimeout"),
            commit(30_000, "明天下午开", "IdleTimeout"),
            commit(50_000, "明天下午发出", "IdleTimeout"),
            commit(70_000, "t", "IdleTimeout"),
            final_commit.clone(),
        ]);
        assert_eq!(report.raw_count, 5);
        assert_eq!(report.coalesced, [final_commit]);
        assert_eq!(report.dropped_noise, 1);
        assert_eq!(report.peers, ["张三"]);
    }

    #[test]
    fn draft_matching_observes_time_reason_and_character_prefix() {
        assert!(should_coalesce_draft(
            "a好呀bcd",
            "IdleTimeout",
            10,
            "a好呀bx",
            120_010
        ));
        assert!(!should_coalesce_draft(
            "a好呀bcd",
            "IdleTimeout",
            10,
            "a好呀xy",
            120_010
        ));
        assert!(!should_coalesce_draft(
            "好呀吧",
            "IdleTimeout",
            10,
            "好呀哦",
            11
        ));
        assert!(!should_coalesce_draft(
            "hello",
            "IdleTimeout",
            10,
            "hello world",
            120_011
        ));
        assert!(!should_coalesce_draft(
            "hello",
            "SendClear",
            10,
            "hello world",
            11
        ));
        assert!(should_coalesce_draft(
            "hello",
            "IdleTimeout",
            10,
            "hello world",
            9
        ));
    }

    #[test]
    fn drops_noise_and_preserves_short_messages() {
        for text in [
            "",
            "\t \u{3000}",
            "“ ”",
            "，……?!",
            "t",
            "00",
            " 77 ",
            "９９",
        ] {
            assert!(is_noise_commit(text, "IdleTimeout"), "{text:?}");
        }
        for text in ["好", "嗯", "🙂", "02", "a0", "00好", "000"] {
            assert!(!is_noise_commit(text, "IdleTimeout"), "{text:?}");
        }
        assert!(!is_noise_commit("t", "SendClear"));
        assert!(!is_noise_commit("好", "SendClear"));
        assert!(is_noise_commit("00", "SendClear"));
    }

    #[test]
    fn deduplicates_neighboring_submissions_by_app_peer_text_and_time() {
        let first = commit(1_000, "收到", "SendClear");
        let repeat = CapturedCommit {
            session_id: 2,
            ..commit(11_000, "收到", "SendClear")
        };
        let later = commit(11_001, "收到", "SendClear");
        let out_of_order = commit(500, "收到", "SendClear");
        let other_peer = CapturedCommit {
            peer_name: Some("Alice".into()),
            ..commit(11_002, "收到", "SendClear")
        };
        let other_app = CapturedCommit {
            process_name: "dingtalk.exe".into(),
            ..other_peer.clone()
        };
        let report = coalesce_commits(vec![
            first.clone(),
            repeat,
            later.clone(),
            out_of_order.clone(),
            other_peer.clone(),
            other_app.clone(),
        ]);
        assert_eq!(
            report.coalesced,
            [first, later, out_of_order, other_peer, other_app]
        );
        assert_eq!(report.peers, ["Alice", "张三"]);
        assert_eq!(report.dropped_noise, 0);
    }

    #[test]
    fn a_replaced_draft_can_expose_a_duplicate_submission() {
        let final_commit = commit(3_000, "Send the notes", "SendClear");
        let report = coalesce_commits(vec![
            commit(1_000, "Send the notes", "SendClear"),
            commit(2_000, "Send the", "IdleTimeout"),
            final_commit.clone(),
        ]);
        assert_eq!(report.coalesced, [final_commit]);
    }

    #[test]
    fn drafts_are_only_replaced_within_the_same_adjacent_app_session() {
        let first = commit(1, "Draft", "IdleTimeout");
        let other_session = CapturedCommit {
            session_id: 2,
            ..commit(2, "Draft again", "IdleTimeout")
        };
        let other_app = CapturedCommit {
            process_name: "dingtalk.exe".into(),
            ..commit(3, "Draft again updated", "SendClear")
        };
        let final_commit = CapturedCommit {
            session_id: 2,
            ..commit(4, "Draft again finished", "SendClear")
        };
        let commits = vec![first, other_session, other_app, final_commit];
        assert_eq!(coalesce_commits(commits.clone()).coalesced, commits);
    }

    #[test]
    fn groups_only_contiguous_commits_with_the_same_app_and_label() {
        let editor = CapturedCommit {
            process_name: "antigravity.exe".into(),
            window_title: "Editor".into(),
            peer_name: None,
            ..commit(3, "update docs\nwith examples", "SendClear")
        };
        let dingtalk = CapturedCommit {
            process_name: "dingtalk.exe".into(),
            window_title: " ".into(),
            peer_name: Some(" ".into()),
            ..commit(5, "完成", "SendClear")
        };
        assert_eq!(
            format_sessions(&[
                commit(1, "好", "SendClear"),
                commit(2, "收到", "SendClear"),
                editor,
                commit(4, "谢谢", "SendClear"),
                dingtalk
            ]),
            [
                "[Weixin.exe | 张三]\n- 好\n- 收到",
                "[antigravity.exe | Editor]\n- update docs\nwith examples",
                "[Weixin.exe | 张三]\n- 谢谢",
                "[dingtalk.exe | dingtalk.exe]\n- 完成"
            ]
        );
    }

    #[test]
    fn renders_all_compilation_fields_as_markdown() {
        let daily = Compilation::Daily {
            main_work: vec!["- 审核草稿".into(), "整理反馈\n已附后续说明".into()],
            problems: vec!["导出报错，已定位原因".into()],
            side_tracks: vec![],
        };
        assert_eq!(
            render_compilation_markdown(&daily),
            "# 日报\n\n## 主要做了什么\n\n- 审核草稿\n- 整理反馈\n  已附后续说明\n\n## 遇到了什么问题\n\n- 导出报错，已定位原因\n\n## 支线内容\n\n_无。_\n"
        );

        let weekly = Compilation::Weekly {
            summary: "Weekly detail.".into(),
            highlights: vec!["Released".into()],
            commitments: vec!["Send notes".into()],
        };
        assert_eq!(
            render_compilation_markdown(&weekly),
            "# Weekly Report\n\n## Summary\n\nWeekly detail.\n\n## Highlights\n\n- Released\n\n## Commitments\n\n- Send notes\n"
        );

        let handoff = Compilation::Handoff {
            status: "Reviewed.".into(),
            next_steps: vec!["Send notes".into()],
            open_questions: vec!["Ready?".into()],
        };
        assert_eq!(
            render_compilation_markdown(&handoff),
            "# Handoff\n\n## Status\n\nReviewed.\n\n## Next Steps\n\n- Send notes\n\n## Open Questions\n\n- Ready?\n"
        );
    }
}
