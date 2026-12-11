//! `agent-office stats`: what the records on disk say about the last days.
//! Dispatches and how they ended, how long tasks waited on their owner, the
//! time alarms, and the window's stuck verdicts set against what each session
//! did next. Read-only: nothing here changes a record.
//!
//! "What it did next" is read from the session's transcript: whether the
//! owner wrote first, or the agent moved on by itself, or neither. That is
//! not the same as whether the verdict was right (an owner may step in only
//! because they were told), so it is reported as it is, not as a score.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;

use crate::events::{Kind, OfficeEvent};
use crate::fun::stats::StuckMark;
use crate::store::{LedgerRow, Outcome};

const DAY: u64 = 24 * 60 * 60;

/// How far before an alarm a typed prompt still counts as the owner stepping
/// in first: the ring and the stall are judged on silence that may already
/// have been broken by the owner just before the record was written.
const OWNER_FIRST: u64 = 30;

/// Who acted first after `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Next {
    /// The owner wrote, this many seconds later.
    Owner(u64),
    /// The agent wrote again by itself, this many seconds later.
    Agent(u64),
    /// Nothing was written after it.
    Nothing,
    /// No transcript to read (not a Claude Code session, or gone).
    Unknown,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub owner: u32,
    pub agent: u32,
    pub nothing: u32,
    pub unknown: u32,
}

impl Tally {
    fn add(&mut self, next: Next) {
        match next {
            Next::Owner(_) => self.owner += 1,
            Next::Agent(_) => self.agent += 1,
            Next::Nothing => self.nothing += 1,
            Next::Unknown => self.unknown += 1,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub days: u64,
    pub since: u64,
    pub dispatched: u32,
    pub by_host: BTreeMap<String, u32>,
    pub by_role: BTreeMap<String, u32>,
    pub done: u32,
    pub stopped: u32,
    pub failed: u32,
    pub open: u32,
    /// Times a task was told to be waiting on its owner.
    pub waits: u32,
    /// Of those, the owner's answer time where the transcript shows one.
    pub answer_median_min: Option<u64>,
    pub answered: u32,
    /// "Has run N hours" alarms.
    pub over: u32,
    /// "Nothing new for N minutes" alarms, and who acted first after each.
    pub stalled: u32,
    pub stalled_next: Tally,
    /// Messages that did not, or may not, reach their session.
    pub undelivered: u32,
    /// The window's stuck spells (the red ring).
    pub stuck: u32,
    pub stuck_failing: u32,
    pub stuck_quiet: u32,
    pub stuck_median_min: Option<u64>,
    pub stuck_next: Tally,
    /// Stalls and spells to check by hand, newest first, with any label.
    pub items: Vec<Item>,
    /// Of `items`, how they were labelled.
    pub real: u32,
    pub fine: u32,
    pub unlabeled: u32,
}

/// The most items a report lists: the page shows them one by one.
const ITEMS: usize = 50;

/// One alarm or spell, for its owner to say whether it was right.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    /// What a label is filed under: the event id of a stall, or
    /// `spell:<session>:<start>` for a spell.
    pub id: String,
    /// `stall` (the no-progress alarm) or `spell` (the red ring).
    pub kind: &'static str,
    pub at: u64,
    pub session_id: String,
    pub repo: Option<String>,
    pub task: Option<String>,
    /// A spell's `failing` or `quiet`.
    pub why: Option<String>,
    /// A spell's length, once it ended.
    pub minutes: Option<u64>,
    pub next: Next,
    /// `real` (it was stuck) or `fine` (it was not), as its owner said.
    pub label: Option<String>,
}

pub const LABELS: [&str; 2] = ["real", "fine"];

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct LabelRow {
    pub id: String,
    /// `real`, `fine`, or `clear` to take one back.
    pub label: String,
    pub at: u64,
}

/// The label in force for each id: the last one written.
pub fn labels(rows: &[LabelRow]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for row in rows {
        if LABELS.contains(&row.label.as_str()) {
            out.insert(row.id.clone(), row.label.clone());
        } else {
            out.remove(&row.id);
        }
    }
    out
}

fn repo_of(dir: &str) -> Option<String> {
    std::path::Path::new(dir)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
}

/// The report for the `days` up to `now` from these records. `next` says who
/// acted first in a session after a time, counting a prompt the owner typed
/// up to the given seconds before it as theirs.
pub fn build(
    events: &[OfficeEvent],
    ledger: &[LedgerRow],
    marks: &[StuckMark],
    labels: &BTreeMap<String, String>,
    now: u64,
    days: u64,
    mut next: impl FnMut(&str, u64, u64) -> Next,
) -> Report {
    let since = now.saturating_sub(days.saturating_mul(DAY));
    let mut r = Report {
        days,
        since,
        ..Report::default()
    };
    let recent = |at: u64| at >= since && at <= now;
    let mut last_result: BTreeMap<&str, (u64, Outcome)> = BTreeMap::new();
    let mut answers = Vec::new();
    for e in events.iter().filter(|e| recent(e.at)) {
        match e.kind {
            Kind::Waiting => r.waits += 1,
            Kind::Result => {
                if let Some(o) = e.outcome {
                    last_result.insert(&e.session_id, (e.at, o));
                }
            }
            Kind::Stuck if e.key.starts_with("timer:stalled:") => {
                r.stalled += 1;
                let n = next(&e.session_id, e.at, OWNER_FIRST);
                r.stalled_next.add(n);
                r.items.push(Item {
                    id: e.id.clone(),
                    kind: "stall",
                    at: e.at,
                    session_id: e.session_id.clone(),
                    repo: repo_of(&e.dir),
                    task: Some(e.task.clone()).filter(|t| !t.is_empty()),
                    why: None,
                    minutes: None,
                    next: n,
                    label: labels.get(&e.id).cloned(),
                });
            }
            Kind::Stuck if e.key.starts_with("timer:") => r.over += 1,
            Kind::Stuck if e.key.starts_with("queue:") || e.key.starts_with("say:") => {
                r.undelivered += 1;
            }
            Kind::Stuck => {}
        }
        if e.kind == Kind::Waiting
            && let Next::Owner(secs) = next(&e.session_id, e.at, 0)
        {
            r.answered += 1;
            answers.push(secs);
        }
    }
    r.answer_median_min = median(answers);
    // A row from before dispatch times were kept has none: it counts only
    // when the whole record is asked for.
    for row in ledger
        .iter()
        .filter(|row| recent(row.at) || (row.at == 0 && days >= 3650))
    {
        r.dispatched += 1;
        *r.by_host.entry(row.host.clone()).or_default() += 1;
        let role = if row.role.is_empty() { "-" } else { &row.role };
        *r.by_role.entry(role.to_owned()).or_default() += 1;
        // A result from before this dispatch belongs to an earlier one in
        // the same session (a resume), not to this.
        let result = last_result
            .get(row.session_id.as_str())
            .filter(|(at, _)| *at >= row.at)
            .map(|(_, o)| *o);
        match result {
            Some(Outcome::Done) => r.done += 1,
            Some(Outcome::Stopped) => r.stopped += 1,
            Some(Outcome::Failed) => r.failed += 1,
            None => r.open += 1,
        }
    }
    let mut lengths = Vec::new();
    for (i, m) in marks.iter().enumerate() {
        if m.edge != "start" || !recent(m.at) {
            continue;
        }
        r.stuck += 1;
        match m.why.as_deref() {
            Some("failing") => r.stuck_failing += 1,
            Some("quiet") => r.stuck_quiet += 1,
            _ => {}
        }
        // Up to the session's next start: an end after it is a later spell's.
        let end = marks[i + 1..]
            .iter()
            .find(|e| e.session_id == m.session_id)
            .filter(|e| e.edge == "end");
        let length = end.map(|end| end.at.saturating_sub(m.at));
        lengths.extend(length);
        let n = next(&m.session_id, m.at, OWNER_FIRST);
        r.stuck_next.add(n);
        let id = format!("spell:{}:{}", m.session_id, m.at);
        let row = ledger.iter().find(|row| row.session_id == m.session_id);
        r.items.push(Item {
            label: labels.get(&id).cloned(),
            id,
            kind: "spell",
            at: m.at,
            session_id: m.session_id.clone(),
            repo: m.repo.clone(),
            task: row.map(|row| row.task.clone()),
            why: m.why.clone(),
            minutes: length.map(|s| s / 60),
            next: n,
        });
    }
    r.stuck_median_min = median(lengths);
    r.items.sort_by_key(|i| std::cmp::Reverse(i.at));
    for item in &r.items {
        match item.label.as_deref() {
            Some("real") => r.real += 1,
            Some("fine") => r.fine += 1,
            _ => r.unlabeled += 1,
        }
    }
    r.items.truncate(ITEMS);
    r
}

fn median(mut secs: Vec<u64>) -> Option<u64> {
    if secs.is_empty() {
        return None;
    }
    secs.sort_unstable();
    Some(secs[secs.len() / 2] / 60)
}

/// Who wrote first in a Claude Code transcript after `at` (unix seconds).
/// The owner's lines are typed prompts: not tool results, not meta lines, not
/// the notices Claude Code writes as the user (`<task-notification>` and the
/// like).
/// A subagent (`agent-…`) keeps its log under its lead's session, which the
/// stuck log does not name: most red rings so far were subagents'.
fn subagent_transcript(projects: &std::path::Path, sid: &str) -> Option<std::path::PathBuf> {
    if !sid.starts_with("agent-") || !crate::store::valid_id(sid) {
        return None;
    }
    let name = format!("{sid}.jsonl");
    for project in std::fs::read_dir(projects).ok()?.flatten() {
        let Ok(sessions) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for session in sessions.flatten() {
            let path = session.path().join("subagents").join(&name);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// A prompt typed in the `lookback` seconds up to `at` counts as the owner
/// first, `Owner(0)`.
pub fn next_in(transcript: &str, at: u64, lookback: u64) -> Next {
    let mut before = false;
    for line in transcript.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(t) = v["timestamp"]
            .as_str()
            .and_then(crate::tasks::extract::parse_timestamp)
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
        else {
            continue;
        };
        if t <= at {
            before |= at - t < lookback && v["type"] == "user" && typed(&v);
            continue;
        }
        if before {
            return Next::Owner(0);
        }
        match v["type"].as_str() {
            Some("assistant") => return Next::Agent(t - at),
            Some("user") if typed(&v) => return Next::Owner(t - at),
            _ => {}
        }
    }
    if before { Next::Owner(0) } else { Next::Nothing }
}

fn typed(v: &Value) -> bool {
    if v["isMeta"] == true || !v["toolUseResult"].is_null() {
        return false;
    }
    let real = |s: &str| !s.trim_start().starts_with('<');
    match &v["message"]["content"] {
        Value::String(s) => real(s),
        Value::Array(parts) => parts
            .iter()
            .any(|p| p["type"] == "text" && p["text"].as_str().is_some_and(real)),
        _ => false,
    }
}

pub fn render(r: &Report) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    let map = |m: &BTreeMap<String, u32>| {
        m.iter()
            .map(|(k, n)| format!("{k} {n}"))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let min =
        |m: Option<u64>| m.map_or_else(|| "-".to_owned(), |m| crate::tr!("{m} 分钟", "{m} min"));
    let tally = |t: &Tally| {
        crate::tr!(
            "你先插手 {} · 它自己接着动 {} · 之后没动静 {} · 没有记录 {}",
            "you first {} · agent moved on {} · nothing after {} · no transcript {}",
            t.owner,
            t.agent,
            t.nothing,
            t.unknown
        )
    };
    line(crate::tr!("最近 {} 天", "Last {} days", r.days));
    line(String::new());
    line(crate::tr!("派活  {} 个", "Dispatched  {}", r.dispatched));
    if r.dispatched > 0 {
        line(crate::tr!("  按工具：{}", "  by host: {}", map(&r.by_host)));
        line(crate::tr!("  按角色：{}", "  by role: {}", map(&r.by_role)));
        line(crate::tr!(
            "  做完 {} · 停了 {} · 失败 {} · 还没结果 {}",
            "  done {} · stopped {} · failed {} · no result yet {}",
            r.done,
            r.stopped,
            r.failed,
            r.open
        ));
    }
    line(crate::tr!(
        "等你  {} 次，看得到回复的 {} 次，中位数 {}",
        "Waited on you  {} times; {} answers found, median {}",
        r.waits,
        r.answered,
        min(r.answer_median_min)
    ));
    line(crate::tr!(
        "提醒  跑太久 {} · 没进展 {} · 消息没送到 {}",
        "Alarms  long-running {} · no progress {} · undelivered {}",
        r.over,
        r.stalled,
        r.undelivered
    ));
    if r.stalled > 0 {
        line(format!("  {}", tally(&r.stalled_next)));
    }
    line(crate::tr!(
        "卡住（红圈）  {} 次：连续失败 {} · 没动静 {}；中位时长 {}",
        "Stuck (red ring)  {}: failing {} · quiet {}; median length {}",
        r.stuck,
        r.stuck_failing,
        r.stuck_quiet,
        min(r.stuck_median_min)
    ));
    if r.stuck > 0 {
        line(format!("  {}", tally(&r.stuck_next)));
    }
    if r.real + r.fine + r.unlabeled > 0 {
        line(crate::tr!(
            "你的判断  真卡 {} · 没卡 {} · 还没看 {}（agent-office stats label <id> real|fine）",
            "Your verdicts  stuck {} · fine {} · not yet {} (agent-office stats label <id> real|fine)",
            r.real,
            r.fine,
            r.unlabeled
        ));
    }
    out
}

/// `agent-office stats [--days N] [--json] [--replay]`.
pub fn cli(args: &[&str]) -> Result<()> {
    if args.first() == Some(&"label") {
        return label_cli(&args[1..]);
    }
    let mut days = 7;
    let mut json = false;
    let mut replay = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--json" => json = true,
            "--replay" => replay = true,
            "--days" => {
                days = it
                    .next()
                    .and_then(|n| n.parse().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        anyhow::anyhow!(crate::tr!(
                            "--days 要跟一个正整数",
                            "--days needs a whole number above zero"
                        ))
                    })?;
            }
            other => anyhow::bail!(crate::tr!(
                "不认识 {other}：用法 agent-office stats [--days N] [--json] [--replay]",
                "unknown {other}: usage agent-office stats [--days N] [--json] [--replay]"
            )),
        }
    }
    let dir = crate::store::state_dir();
    let events = crate::store::read_jsonl(&dir.join("events.jsonl"))?;
    let ledger = crate::store::read_jsonl(&dir.join("dispatched.jsonl"))?;
    let marks = match stuck_log() {
        Some(p) => crate::store::read_jsonl(&p)?,
        None => Vec::new(),
    };
    let now = now();
    let labels = labels(&crate::store::read_jsonl(&label_log()?)?);
    if replay {
        let find = |sid: &str| match crate::claude_cli::find_transcript(sid).ok().flatten() {
            Some(p) => Some(p),
            None => subagent_transcript(&crate::tasks::projects_root()?, sid),
        };
        let code = crate::tasks::replay::cli(&events, &marks, &labels, now, days, json, find)?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    let mut cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    let report = build(&events, &ledger, &marks, &labels, now, days, |sid, at, lookback| {
        let text = cache.entry(sid.to_owned()).or_insert_with(|| {
            let path = match crate::claude_cli::find_transcript(sid).ok().flatten() {
                Some(p) => p,
                None => subagent_transcript(&crate::tasks::projects_root()?, sid)?,
            };
            std::fs::read_to_string(path).ok()
        });
        text.as_deref().map_or(Next::Unknown, |t| next_in(t, at, lookback))
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report));
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn label_log() -> Result<PathBuf> {
    std::env::home_dir()
        .map(|h| h.join(".config/agent-office/labels.jsonl"))
        .ok_or_else(|| anyhow::anyhow!("no home directory"))
}

/// Whether `id` names a stall event or a spell: what the page sends is
/// filed as it is, so nothing else may get in.
pub fn label_id_ok(id: &str) -> bool {
    id.len() <= 300
        && !id.chars().any(char::is_control)
        && (id.starts_with("spell:") || id.contains(":timer:stalled:"))
}

/// `agent-office stats label <id> real|fine|clear`.
fn label_cli(args: &[&str]) -> Result<()> {
    let [id, label] = args else {
        anyhow::bail!(crate::tr!(
            "用法：agent-office stats label <id> real|fine|clear",
            "usage: agent-office stats label <id> real|fine|clear"
        ));
    };
    if !label_id_ok(id) || !(LABELS.contains(label) || *label == "clear") {
        anyhow::bail!(crate::tr!("不认识的 id 或标签", "unknown id or label"));
    }
    let row = LabelRow {
        id: (*id).to_owned(),
        label: (*label).to_owned(),
        at: now(),
    };
    crate::store::append_jsonl(&label_log()?, &[row], true)?;
    println!("{}", serde_json::json!({ "ok": true }));
    Ok(())
}

fn stuck_log() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".config/agent-office/stuck.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn event(kind: Kind, key: &str, sid: &str, at: u64) -> OfficeEvent {
        serde_json::from_value(serde_json::json!({
            "v": 2, "seq": at, "id": format!("{sid}:{key}"), "at": at,
            "kind": kind, "outcome": null, "by": null, "session_id": sid,
            "ref": 1, "turn": 1, "host": "claude", "role": "pm", "dir": "/r",
            "task": "t", "text": "", "ask": null, "key": key
        }))
        .unwrap()
    }

    fn mark(sid: &str, edge: &str, why: Option<&str>, at: u64) -> StuckMark {
        StuckMark {
            at,
            session_id: sid.into(),
            source: "claude".into(),
            repo: None,
            edge: edge.into(),
            why: why.map(Into::into),
            n: None,
        }
    }

    /// Every time alarm, and every message that failed, used to be filed as
    /// "stuck": 31 of 33 that week. Counted apart, the long-running reminder
    /// cannot pass for a stuck agent again, and only the no-progress alarm is
    /// checked against what happened next.
    #[test]
    fn time_alarms_and_failed_messages_are_not_counted_as_stuck() {
        let events = [
            event(Kind::Stuck, "timer:over:1:1", "a", NOW - 60),
            event(Kind::Stuck, "timer:over:1:2", "a", NOW - 50),
            event(Kind::Stuck, "timer:stalled:9", "a", NOW - 40),
            event(Kind::Stuck, "queue:op-1", "a", NOW - 30),
        ];
        let mut asked = Vec::new();
        let r = build(&events, &[], &[], &BTreeMap::new(), NOW, 7, |sid, at, _| {
            asked.push((sid.to_owned(), at));
            Next::Agent(5)
        });
        assert_eq!((r.over, r.stalled, r.undelivered, r.stuck), (2, 1, 1, 0));
        assert_eq!(
            asked,
            [("a".to_owned(), NOW - 40)],
            "only the stall is looked into"
        );
        assert_eq!(r.stalled_next.agent, 1);
    }

    /// A spell's length is up to its own session's end, not another's, and a
    /// spell older than the window is left out.
    #[test]
    fn a_spell_ends_at_its_own_sessions_end() {
        let marks = [
            mark("old", "start", Some("quiet"), NOW - 30 * DAY),
            mark("a", "start", Some("quiet"), NOW - 3600),
            mark("b", "start", Some("failing"), NOW - 3000),
            mark("b", "end", None, NOW - 2900),
            mark("a", "end", None, NOW - 3600 + 20 * 60),
        ];
        let r = build(&[], &[], &marks, &BTreeMap::new(), NOW, 7, |_, _, _| {
            Next::Owner(60)
        });
        assert_eq!((r.stuck, r.stuck_quiet, r.stuck_failing), (2, 1, 1));
        // 20 and 1 minutes: the upper middle of two is 20.
        assert_eq!(r.stuck_median_min, Some(20));
        assert_eq!(r.stuck_next.owner, 2);
    }

    /// A spell the log never closed (an old office quit mid-spell) must not
    /// borrow the end of the session's next spell, or its length runs to
    /// hours and skews the median.
    #[test]
    fn an_unclosed_spell_does_not_take_the_next_spells_end() {
        let marks = [
            mark("a", "start", Some("quiet"), NOW - 5 * 3600),
            mark("a", "start", Some("quiet"), NOW - 600),
            mark("a", "end", None, NOW - 300),
        ];
        let r = build(&[], &[], &marks, &BTreeMap::new(), NOW, 7, |_, _, _| {
            Next::Unknown
        });
        assert_eq!(r.stuck, 2);
        assert_eq!(r.stuck_median_min, Some(5));
        let open = r.items.iter().find(|i| i.at == NOW - 5 * 3600).unwrap();
        assert_eq!(open.minutes, None);
    }

    /// A dispatch counts by its last result; one with none is still open.
    #[test]
    fn dispatches_count_by_their_last_result() {
        let row = |sid: &str| LedgerRow {
            at: NOW - 100,
            ..LedgerRow::new(sid, "claude", "pm", "/r", "t")
        };
        let mut stopped = event(Kind::Result, "s", "a", NOW - 90);
        stopped.outcome = Some(Outcome::Stopped);
        let mut done = event(Kind::Result, "d", "a", NOW - 80);
        done.outcome = Some(Outcome::Done);
        let r = build(
            &[stopped, done],
            &[row("a"), row("b")],
            &[],
            &BTreeMap::new(),
            NOW,
            7,
            |_, _, _| Next::Unknown,
        );
        assert_eq!((r.dispatched, r.done, r.stopped, r.open), (2, 1, 0, 1));
    }

    /// Resuming a finished session dispatches into it again: the old
    /// result is the earlier task's, so the new one is still open.
    #[test]
    fn a_result_before_the_dispatch_is_not_its_result() {
        let row = LedgerRow {
            at: NOW - 100,
            ..LedgerRow::new("a", "claude", "pm", "/r", "t")
        };
        let mut done = event(Kind::Result, "d", "a", NOW - 200);
        done.outcome = Some(Outcome::Done);
        let r = build(&[done], &[row], &[], &BTreeMap::new(), NOW, 7, |_, _, _| {
            Next::Unknown
        });
        assert_eq!((r.done, r.open), (0, 1));
    }

    /// A verdict can be changed or taken back: the last one written holds,
    /// and the counts follow it, or a misclick would skew the report for good.
    #[test]
    fn the_last_label_holds_and_counts_follow_it() {
        let row = |id: &str, label: &str, at| LabelRow {
            id: id.into(),
            label: label.into(),
            at,
        };
        let stall = "a:timer:stalled:9";
        let spell = format!("spell:a:{}", NOW - 600);
        let held = labels(&[
            row(stall, "fine", 1),
            row(stall, "real", 2),
            row(&spell, "real", 3),
            row(&spell, "clear", 4),
        ]);
        assert_eq!(held.get(stall).map(String::as_str), Some("real"));
        assert!(!held.contains_key(&spell), "cleared");
        let events = [event(Kind::Stuck, "timer:stalled:9", "a", NOW - 900)];
        let marks = [mark("a", "start", Some("quiet"), NOW - 600)];
        let r = build(&events, &[], &marks, &held, NOW, 7, |_, _, _| Next::Agent(30));
        let got: Vec<_> = r
            .items
            .iter()
            .map(|i| (i.kind, i.label.as_deref()))
            .collect();
        assert_eq!(
            got,
            [("spell", None), ("stall", Some("real"))],
            "newest first"
        );
        assert_eq!(r.items[0].id, spell, "the id the page labels it by");
        assert_eq!((r.real, r.fine, r.unlabeled), (1, 0, 1));
    }

    /// The page's id is filed as sent, so only a stall's or a spell's may be.
    /// Subagents' logs sit under their lead's session; without finding
    /// them every subagent red ring reads as "no record".
    #[test]
    fn a_subagents_log_is_found_under_its_lead() {
        let dir = std::env::temp_dir().join(format!("agent-office-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("-w-shop").join("lead-1").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("-w-shop").join("lead-1.jsonl"), "").unwrap();
        std::fs::write(sub.join("agent-a1.jsonl"), "").unwrap();
        assert_eq!(
            subagent_transcript(&dir, "agent-a1"),
            Some(sub.join("agent-a1.jsonl"))
        );
        assert_eq!(subagent_transcript(&dir, "agent-zz"), None);
        assert_eq!(
            subagent_transcript(&dir, "lead-1"),
            None,
            "only subagent ids"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_stall_and_spell_ids_can_be_labelled() {
        assert!(label_id_ok("a:timer:stalled:9"));
        assert!(label_id_ok("spell:a:1"));
        for bad in [
            "a:timer:over:1:1",
            "anything",
            "spell:a\n{\"x\":1}",
            &"spell:".repeat(60),
        ] {
            assert!(!label_id_ok(bad), "{bad}");
        }
    }

    /// Only what the owner typed is theirs. Tool results and the notices
    /// Claude Code writes in the user's name come back unasked; counted as
    /// the owner, every busy agent would look rescued.
    #[test]
    fn only_typed_prompts_count_as_the_owner() {
        let at = 1_800_000_000;
        let iso = |s: u64| {
            let t = s - at;
            format!("2027-01-15T08:00:{t:02}.000Z")
        };
        // 2027-01-15T08:00:00Z is 1_800_000_000.
        let line = |s: u64, body: &str| format!(r#"{{"timestamp":"{}",{body}}}"#, iso(s));
        let transcript = [
            line(at, r#""type":"assistant""#),
            line(at + 1, r#""type":"user","toolUseResult":{},"message":{"content":[{"type":"tool_result"}]}"#),
            line(at + 2, r#""type":"user","message":{"content":"<task-notification>done</task-notification>"}"#),
            line(at + 3, r#""type":"user","isMeta":true,"message":{"content":"x"}"#),
            line(at + 4, r#""type":"user","message":{"content":[{"type":"text","text":"keep going"}]}"#),
        ]
        .join("\n");
        assert_eq!(next_in(&transcript, at, 0), Next::Owner(4));
        assert_eq!(next_in(&transcript, at + 4, 0), Next::Nothing);
        let agent = format!("{transcript}\n{}", line(at + 9, r#""type":"assistant""#));
        assert_eq!(next_in(&agent, at - 1, 0), Next::Agent(1));
    }

    /// The ring and the stall are raised on silence measured up to when the
    /// record is written, so the owner may already have typed a few seconds
    /// before it. Read from after the alarm only, that rescue showed up as
    /// "it moved on by itself" (its reply to the prompt) and made the alarm
    /// look needless. A prompt a minute before is an earlier exchange and is
    /// still judged by who moves after. A wait for the owner's reply is not an
    /// alarm: a prompt before it is not its answer, so its count must not move.
    #[test]
    fn a_prompt_just_before_an_alarm_counts_as_the_owner_stepping_in() {
        let at = 1_800_000_000;
        // 2027-01-15T08:00:00Z is 1_800_000_000.
        let line = |s: u64, body: &str| {
            let t = s - (at - 3600);
            format!(
                r#"{{"timestamp":"2027-01-15T{:02}:{:02}:{:02}.000Z",{body}}}"#,
                7 + t / 3600,
                t % 3600 / 60,
                t % 60
            )
        };
        let typed = r#""type":"user","message":{"content":"try the other port"}"#;
        let run = |prompt_at: u64| {
            let transcript = [
                line(prompt_at, typed),
                line(at + 10, r#""type":"assistant""#),
            ]
            .join("\n");
            let events = [
                event(Kind::Stuck, "timer:stalled:9", "a", at),
                event(Kind::Waiting, "wait:1", "a", at),
            ];
            let marks = [mark("a", "start", Some("quiet"), at)];
            build(
                &events,
                &[],
                &marks,
                &BTreeMap::new(),
                at + 60,
                7,
                |_, t, lookback| next_in(&transcript, t, lookback),
            )
        };
        let r = run(at - 5);
        assert_eq!(r.stalled_next.owner, 1, "stall: owner first");
        assert_eq!(r.stuck_next.owner, 1, "ring: owner first");
        assert!(r.items.iter().all(|i| i.next == Next::Owner(0)));
        assert_eq!((r.waits, r.answered), (1, 0), "the wait was not answered");
        let r = run(at - 60);
        assert_eq!((r.stalled_next.owner, r.stalled_next.agent), (0, 1));
        assert_eq!((r.stuck_next.owner, r.stuck_next.agent), (0, 1));
        assert_eq!((r.waits, r.answered), (1, 0));
    }
}
