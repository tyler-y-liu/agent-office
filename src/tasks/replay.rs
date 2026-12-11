//! `agent-office stats --replay`: the window's past red rings and stall
//! alarms judged again by the rules this build runs, to tell which a rule
//! change would have kept and which it takes away. Each session's transcript
//! is read once, and at each recorded time a copy of what had been read by
//! then is handed to the same code the window runs ([`super::view`],
//! [`super::quiet_counts`], [`super::stuck_at_work`],
//! [`crate::core::working_through_helpers`], [`crate::timer::due`]), so a
//! rule is never written twice. What the window knew besides the transcript
//! (its slots) is not on disk and is made up the simple way: see [`NOT_REPLAYED`].
//!
//! Read-only, and the output names no task and quotes no transcript: only
//! ids, times, repositories, verdicts and the reason a verdict changed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pixtuoid_core::state::ActivityState;
use pixtuoid_core::{AgentId, AgentSlot, SceneState};
use serde::Serialize;

use super::extract::{SubMeta, Tail, Transcript};
use super::trigger::Trigger;
use super::{Entry, Stuck, TaskView, quiet_counts, run_over, stuck_at_work, stuck_limits, view};
use crate::events::{Kind, OfficeEvent};
use crate::fun::stats::StuckMark;
use crate::pipeline::CC_SOURCE;

const DAY: u64 = 24 * 60 * 60;

/// What the window judged by that the records do not keep.
pub const NOT_REPLAYED: [(&str, &str); 4] = [
    (
        "槽位时钟封顶：没有槽位进入当前状态的时间，沉默只按 transcript 最后一行算",
        "slot clock cap: when a slot entered its state is not kept; silence runs from the transcript's last line",
    ),
    (
        "重启：窗口当时是否刚重启、重启回放的时钟都不知道",
        "restarts: whether the window had just restarted, and the replay's clock, are not known",
    ),
    (
        "子代理当时的槽位：一律当在跑（主会话 end_turn 当空闲，否则在跑）",
        "subagent slots then: all taken as running (a lead that ended its turn as idle, else running)",
    ),
    (
        "子代理当时是否收到 SubagentStop、是否已离场：不知道",
        "whether a subagent had its SubagentStop then, or had left: not known",
    ),
];

/// One recorded verdict to judge again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case {
    /// As `stats` lists it, so `stats label` takes it.
    pub id: String,
    /// `spell` (the red ring) or `stall` (the no-progress alarm).
    pub kind: &'static str,
    pub at: u64,
    pub session_id: String,
    pub repo: Option<String>,
    /// A spell's `failing` or `quiet`, and its count.
    pub why: Option<String>,
    pub n: Option<u64>,
    pub label: Option<String>,
}

/// The verdicts of the last `days` up to `now`: the red rings' starts and the
/// stall alarms, newest first.
pub fn cases(
    events: &[OfficeEvent],
    marks: &[StuckMark],
    labels: &BTreeMap<String, String>,
    now: u64,
    days: u64,
) -> Vec<Case> {
    let since = now.saturating_sub(days.saturating_mul(DAY));
    let recent = |at: u64| at >= since && at <= now;
    let mut out: Vec<Case> = marks
        .iter()
        .filter(|m| m.edge == "start" && recent(m.at))
        .map(|m| {
            let id = format!("spell:{}:{}", m.session_id, m.at);
            Case {
                label: labels.get(&id).cloned(),
                id,
                kind: "spell",
                at: m.at,
                session_id: m.session_id.clone(),
                repo: m.repo.clone(),
                why: m.why.clone(),
                n: m.n,
            }
        })
        .collect();
    out.extend(
        events
            .iter()
            .filter(|e| {
                e.kind == Kind::Stuck && e.key.starts_with("timer:stalled:") && recent(e.at)
            })
            .map(|e| Case {
                id: e.id.clone(),
                kind: "stall",
                at: e.at,
                session_id: e.session_id.clone(),
                repo: Path::new(&e.dir)
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned()),
                why: None,
                n: None,
                label: labels.get(&e.id).cloned(),
            }),
    );
    out.sort_by_key(|c| std::cmp::Reverse(c.at));
    out
}

/// What a transcript had said by some time.
#[derive(Debug, Clone, Default)]
pub struct Snap {
    pub transcript: Transcript,
    /// The last line with a time on it read by then; `None` if none was.
    pub last: Option<SystemTime>,
}

fn line_time(line: &str) -> Option<SystemTime> {
    #[derive(serde::Deserialize)]
    struct Ts<'a> {
        #[serde(borrow)]
        timestamp: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_str::<Ts>(line)
        .ok()?
        .timestamp
        .as_deref()
        .and_then(super::extract::parse_timestamp)
}

/// `text` read once, with what had been read by each of `times` (ascending):
/// every line up to the first one timed after it, a line with no time going
/// with the one before.
pub fn snapshots(text: &str, times: &[SystemTime]) -> Vec<Snap> {
    let mut out = Vec::with_capacity(times.len());
    let mut snap = Snap::default();
    for line in text.lines() {
        if out.len() == times.len() {
            break;
        }
        let at = line_time(line);
        if let Some(at) = at {
            while out.len() < times.len() && at > times[out.len()] {
                out.push(snap.clone());
            }
            if out.len() == times.len() {
                break;
            }
        }
        snap.transcript.feed(line);
        if at.is_some() {
            snap.last = at;
        }
    }
    while out.len() < times.len() {
        out.push(snap.clone());
    }
    out
}

/// A recorded time as the moment it was judged at: the record keeps whole
/// seconds, so the end of that second, or a line written in it would be left
/// out and a silence the window saw would read a second short.
fn moment(at: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(at) + Duration::from_millis(999)
}

/// An entry the window would hold for a transcript read up to `at`, its last
/// growth dated by its last line, on the loop clock `now`.
fn entry_of(snap: &Snap, sub: Option<SubMeta>, at: SystemTime, now: Instant) -> Entry {
    let quiet = snap
        .last
        .and_then(|l| at.duration_since(l).ok())
        .unwrap_or_default();
    let mut tail = Tail::new(PathBuf::new());
    tail.modified = snap.last;
    Entry {
        generation: 0,
        tail,
        transcript: snap.transcript.clone(),
        sub,
        trigger: Trigger::default(),
        summary: None,
        outcome: None,
        outcome_in_flight: false,
        outcome_retry_at: None,
        outcome_failures: 0,
        sub_meta_at: now,
        grew_at: now.checked_sub(quiet).unwrap_or(now),
    }
}

fn slot(sid: &str, state: ActivityState, parent: Option<AgentId>, at: SystemTime) -> AgentSlot {
    let mut scene = SceneState::uniform(8);
    let id = AgentId::from_parts(CC_SOURCE, sid);
    pixtuoid_core::Reducer::new().apply(
        &mut scene,
        pixtuoid_core::AgentEvent::SessionStart {
            agent_id: id,
            source: CC_SOURCE.into(),
            session_id: sid.into(),
            cwd: "/repo".into(),
            parent_id: parent,
        },
        at,
        pixtuoid_core::Transport::Hook,
    );
    let mut slot = scene.agents.remove(&id).expect("a started session has a slot");
    slot.state = state;
    slot
}

/// One transcript as of the case's time.
pub struct Read {
    pub session_id: String,
    pub snap: Snap,
    pub sub: Option<SubMeta>,
}

/// The office as the replay makes it up at `at`: the lead idle once its turn
/// ended, else working; each subagent begun by then working under it, last
/// heard from at its last line. With each one's entry, and the ended set the
/// loop computes, on the loop clock `now`.
struct Office {
    scene: SceneState,
    lead: AgentId,
    entries: HashMap<AgentId, Entry>,
    ended: HashSet<AgentId>,
}

fn office(lead: &Read, helpers: &[Read], at: SystemTime, now: Instant) -> Office {
    let mut scene = SceneState::uniform(8);
    let lead_id = AgentId::from_parts(CC_SOURCE, &lead.session_id);
    let is_sub = lead.session_id.starts_with("agent-");
    let state = if !is_sub && lead.snap.transcript.turn_over {
        ActivityState::Idle
    } else {
        ActivityState::Running { item: None }
    };
    let mut s = slot(&lead.session_id, state, None, at);
    s.last_event_at = lead.snap.last.unwrap_or(at);
    scene.agents.insert(lead_id, s);
    let mut entries = HashMap::new();
    entries.insert(lead_id, entry_of(&lead.snap, lead.sub.clone(), at, now));
    for h in helpers.iter().filter(|h| h.snap.last.is_some()) {
        let id = AgentId::from_parts(CC_SOURCE, &h.session_id);
        let mut s = slot(
            &h.session_id,
            ActivityState::Running { item: None },
            Some(lead_id),
            at,
        );
        s.last_event_at = h.snap.last.unwrap_or(at);
        scene.agents.insert(id, s);
        entries.insert(id, entry_of(&h.snap, h.sub.clone(), at, now));
    }
    // As the loop does it, with no slot clock to go by.
    let ended = entries
        .iter()
        .filter(|(_, e)| run_over(e, None, now) && !e.transcript.has_background_work())
        .map(|(id, _)| *id)
        .collect();
    Office {
        scene,
        lead: lead_id,
        entries,
        ended,
    }
}

impl Office {
    fn views(&self, at: SystemTime, now: Instant) -> HashMap<AgentId, TaskView> {
        let long = stuck_limits().quiet_long_call;
        self.entries
            .iter()
            .map(|(id, e)| {
                let working = quiet_counts(&self.scene, *id, at, long, &self.ended);
                (*id, view(e, working, None, now))
            })
            .collect()
    }
}

/// What the rules now say of a case, and why it differs from the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// As `failing:N`, `quiet:N` or `stalled`; `None` when it is not raised.
    pub new: Option<String>,
    /// A short code: `turn_over`, `attempts=N`, `helpers_ended`,
    /// `helpers_busy`, `below_limit`, `other`; `-` when it is kept.
    pub reason: String,
}

fn told(s: Stuck) -> String {
    match s {
        Stuck::Failing(n) => format!("failing:{n}"),
        Stuck::Quiet(m) => format!("quiet:{m}"),
    }
}

/// The red ring at `at` for `lead`, with its subagents `helpers`.
pub fn judge_spell(case: &Case, lead: &Read, helpers: &[Read], at: SystemTime) -> Verdict {
    let now = Instant::now();
    let o = office(lead, helpers, at, now);
    let views = o.views(at, now);
    let slot = &o.scene.agents[&o.lead];
    let v = &views[&o.lead];
    let new = stuck_at_work(slot, Some(v));
    let reason = if new.is_some() {
        "-".to_owned()
    } else {
        let t = &lead.snap.transcript;
        let limits = stuck_limits();
        let idle = matches!(slot.state, ActivityState::Idle);
        let working = quiet_counts(&o.scene, o.lead, at, limits.quiet_long_call, &o.ended);
        match case.why.as_deref() {
            Some("failing") if t.fail_streak < limits.fails => {
                format!("attempts={}", t.fail_streak)
            }
            _ if idle || v.turn_over => "turn_over".to_owned(),
            Some("quiet") if !working => "helpers_busy".to_owned(),
            Some("quiet") => "below_limit".to_owned(),
            _ => "other".to_owned(),
        }
    };
    Verdict {
        new: new.map(told),
        reason,
    }
}

/// The stall alarm at `at` for the lead `lead`, with its subagents `helpers`.
pub fn judge_stall(lead: &Read, helpers: &[Read], at: SystemTime) -> Verdict {
    let now = Instant::now();
    let o = office(lead, helpers, at, now);
    let views: super::TaskViews = Arc::new(o.views(at, now));
    let scene = Arc::new(o.scene);
    let drawn = crate::core::working_through_helpers(&scene, &views, &HashMap::new());
    let stalled = stuck_limits().quiet_long_call;
    let alarms = crate::timer::due(&drawn, &views, at, stalled);
    if alarms.iter().any(|a| a.agent == o.lead && a.is_stall()) {
        return Verdict {
            new: Some("stalled".to_owned()),
            reason: "-".to_owned(),
        };
    }
    let reason = if matches!(drawn.agents[&o.lead].state, ActivityState::Idle) {
        // Before subagents whose run ended stopped counting, any one of them
        // drew its idle lead working.
        if o.ended.iter().any(|id| *id != o.lead) {
            "helpers_ended"
        } else {
            "turn_over"
        }
    } else {
        let written = views.values().filter_map(|v| v.written_at).max();
        match written.and_then(|w| at.duration_since(w).ok()) {
            Some(q) if q < stalled => "below_limit",
            _ => "other",
        }
    };
    Verdict {
        new: None,
        reason: reason.to_owned(),
    }
}

/// One case, judged again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub id: String,
    pub kind: &'static str,
    pub at: u64,
    pub repo: Option<String>,
    /// As recorded: `failing:N`, `quiet:N` or `stalled`.
    pub old: String,
    /// As judged now; `None` when not raised, or not judged.
    pub new: Option<String>,
    /// `kept`, `dropped`, or `unknown` with no transcript to judge by.
    pub verdict: &'static str,
    pub reason: String,
    pub label: Option<String>,
}

fn old_of(case: &Case) -> String {
    match (&case.why, case.n) {
        (Some(why), Some(n)) => format!("{why}:{n}"),
        (Some(why), None) => why.clone(),
        (None, _) => "stalled".to_owned(),
    }
}

/// Every case judged again. `find` names a session's transcript; a lead's
/// subagents are the `subagents/` beside it.
pub fn replay(cases: &[Case], find: impl Fn(&str) -> Option<PathBuf>) -> Vec<Row> {
    // Each transcript is read once, at every time it is asked about.
    let mut wanted: BTreeMap<PathBuf, BTreeSet<u64>> = BTreeMap::new();
    let mut family: HashMap<String, Option<(PathBuf, Vec<PathBuf>)>> = HashMap::new();
    for c in cases {
        let f = family
            .entry(c.session_id.clone())
            .or_insert_with(|| {
                let lead = find(&c.session_id)?;
                let helpers = if c.session_id.starts_with("agent-") {
                    Vec::new()
                } else {
                    helpers_of(&lead)
                };
                Some((lead, helpers))
            })
            .clone();
        if let Some((lead, helpers)) = f {
            for p in std::iter::once(lead).chain(helpers) {
                wanted.entry(p).or_default().insert(c.at);
            }
        }
    }
    let mut read: HashMap<(PathBuf, u64), Snap> = HashMap::new();
    for (path, ats) in wanted {
        let ats: Vec<u64> = ats.into_iter().collect();
        let times: Vec<SystemTime> = ats.iter().map(|a| moment(*a)).collect();
        let text = std::fs::read(&path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        for (at, snap) in ats.into_iter().zip(snapshots(&text, &times)) {
            read.insert((path.clone(), at), snap);
        }
    }
    let as_read = |path: &Path, at: u64| Read {
        session_id: path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        snap: read.get(&(path.to_path_buf(), at)).cloned().unwrap_or_default(),
        sub: super::extract::sub_meta(path),
    };
    cases
        .iter()
        .map(|c| {
            let judged = family[&c.session_id].as_ref().map(|(lead, helpers)| {
                let lead = as_read(lead, c.at);
                let helpers: Vec<Read> = helpers.iter().map(|h| as_read(h, c.at)).collect();
                if lead.snap.last.is_none() {
                    return None;
                }
                Some(match c.kind {
                    "spell" => judge_spell(c, &lead, &helpers, moment(c.at)),
                    _ => judge_stall(&lead, &helpers, moment(c.at)),
                })
            });
            let (new, verdict, reason) = match judged.flatten() {
                Some(v) => {
                    let kept = if v.new.is_some() { "kept" } else { "dropped" };
                    (v.new, kept, v.reason)
                }
                None => (None, "unknown", "no_transcript".to_owned()),
            };
            Row {
                id: c.id.clone(),
                kind: c.kind,
                at: c.at,
                repo: c.repo.clone(),
                old: old_of(c),
                new,
                verdict,
                reason,
                label: c.label.clone(),
            }
        })
        .collect()
}

/// The subagents' transcripts kept beside a lead's.
fn helpers_of(lead: &Path) -> Vec<PathBuf> {
    let dir = lead.with_extension("").join("subagents");
    let Ok(list) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = list
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    out.sort();
    out
}

/// 1 when a verdict its owner called real would be dropped: a rule change
/// that loses one of those needs a second look. One with no transcript to
/// judge by does not count.
pub fn exit_code(rows: &[Row]) -> i32 {
    i32::from(
        rows.iter()
            .any(|r| r.verdict == "dropped" && r.label.as_deref() == Some("real")),
    )
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    /// Per kind: recorded, kept, dropped, unknown.
    pub kinds: BTreeMap<&'static str, [u32; 4]>,
    /// Dropped ones by reason.
    pub reasons: BTreeMap<String, u32>,
    pub dropped_real: u32,
}

pub fn summary(rows: &[Row]) -> Summary {
    let mut s = Summary::default();
    for r in rows {
        let k = s.kinds.entry(r.kind).or_default();
        k[0] += 1;
        match r.verdict {
            "kept" => k[1] += 1,
            "dropped" => {
                k[2] += 1;
                *s.reasons.entry(r.reason.clone()).or_default() += 1;
                s.dropped_real += u32::from(r.label.as_deref() == Some("real"));
            }
            _ => k[3] += 1,
        }
    }
    s
}

pub fn render(rows: &[Row], days: u64) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    line(crate::tr!(
        "最近 {} 天的红圈和「没进展」提醒，按现在的规则重判",
        "The last {} days' red rings and no-progress alarms, judged again by today's rules",
        days
    ));
    line(crate::tr!(
        "没有回放的规则：",
        "Not replayed:"
    ));
    for (zh, en) in NOT_REPLAYED {
        line(format!("  - {}", crate::i18n::t(zh, en)));
    }
    line(String::new());
    for r in rows {
        let c = crate::fun::Clock::now(UNIX_EPOCH + Duration::from_secs(r.at));
        line(format!(
            "{}  {:<5}  {} {:02}:{:02}  {}  {} → {}  {}  {}  {}",
            r.id,
            r.kind,
            c.date(),
            c.hour,
            c.minute,
            r.repo.as_deref().unwrap_or("-"),
            r.old,
            r.new.as_deref().unwrap_or("-"),
            r.verdict,
            r.reason,
            r.label.as_deref().unwrap_or("-"),
        ));
    }
    let s = summary(rows);
    line(String::new());
    for (kind, [all, kept, dropped, unknown]) in &s.kinds {
        line(crate::tr!(
            "{kind}  记录 {all} → 保留 {kept} · 去掉 {dropped} · 无记录 {unknown}",
            "{kind}  recorded {all} → kept {kept} · dropped {dropped} · no transcript {unknown}"
        ));
    }
    if !s.reasons.is_empty() {
        let why = s
            .reasons
            .iter()
            .map(|(k, n)| format!("{k} {n}"))
            .collect::<Vec<_>>()
            .join(" · ");
        line(crate::tr!("去掉的原因  {why}", "Dropped by reason  {why}"));
    }
    if s.dropped_real > 0 {
        line(crate::tr!(
            "其中 {} 条你标过「真卡」",
            "{} of them you labelled real",
            s.dropped_real
        ));
    }
    out
}

/// `agent-office stats --replay`: prints the rows, and returns the exit code
/// ([`exit_code`]).
pub fn cli(
    events: &[OfficeEvent],
    marks: &[StuckMark],
    labels: &BTreeMap<String, String>,
    now: u64,
    days: u64,
    json: bool,
    find: impl Fn(&str) -> Option<PathBuf>,
) -> anyhow::Result<i32> {
    let rows = replay(&cases(events, marks, labels, now, days), find);
    if json {
        let not_replayed: Vec<&str> = NOT_REPLAYED
            .iter()
            .map(|(zh, en)| crate::i18n::t(zh, en))
            .collect();
        let out = serde_json::json!({
            "days": days,
            "not_replayed": not_replayed,
            "rows": rows,
            "summary": summary(&rows),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print!("{}", render(&rows, days));
    }
    Ok(exit_code(&rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-01-01T00:00:00Z.
    const T0: u64 = 1_767_225_600;

    fn ts(secs: u64) -> String {
        let s = secs - T0;
        format!("2026-01-01T{:02}:{:02}:{:02}.000Z", s / 3600, s / 60 % 60, s % 60)
    }
    fn asked(at: u64, text: &str) -> String {
        serde_json::json!({"type":"user","timestamp":ts(at),"message":{"content":text}}).to_string()
    }
    fn called(at: u64, message: &str, ids: &[&str]) -> String {
        let calls: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"type":"tool_use","id":id,"name":"Bash","input":{"command":"x"}}))
            .collect();
        serde_json::json!({"type":"assistant","timestamp":ts(at),
            "message":{"id":message,"stop_reason":"tool_use","content":calls}})
        .to_string()
    }
    fn failed(at: u64, id: &str, text: &str) -> String {
        serde_json::json!({"type":"user","timestamp":ts(at),"message":{"content":[
            {"type":"tool_result","tool_use_id":id,"is_error":true,"content":text}]}})
        .to_string()
    }
    fn said(at: u64, text: &str) -> String {
        serde_json::json!({"type":"assistant","timestamp":ts(at),
            "message":{"id":format!("r{at}"),"stop_reason":"end_turn","content":[{"type":"text","text":text}]}})
        .to_string()
    }

    fn spell(sid: &str, at: u64, why: &str, n: u64, label: Option<&str>) -> Case {
        Case {
            id: format!("spell:{sid}:{at}"),
            kind: "spell",
            at,
            session_id: sid.into(),
            repo: Some("repo".into()),
            why: Some(why.into()),
            n: Some(n),
            label: label.map(str::to_owned),
        }
    }

    /// A session file `sid.jsonl` under a fresh directory holding `lines`.
    fn session(tag: &str, sid: &str, lines: &[String]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ao-replay-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{sid}.jsonl"));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        path
    }

    /// Claude Code writes the results of one message's parallel calls a line
    /// each: three of them failing is one failed attempt, and the red ring
    /// it raised was the bug the attempt rule fixed. Replaying such a ring
    /// that its owner labelled real must show it dropped, say why with the
    /// attempt count, and fail the run, so a rule change that loses a stuck
    /// the owner confirmed cannot pass unnoticed. Three failures in separate
    /// messages stay a ring, or "dropped" would be all the replay ever says.
    #[test]
    fn a_real_ring_from_one_messages_parallel_failures_is_dropped_and_fails_the_run() {
        let sid = "s-parallel";
        let one_message = session(
            "parallel",
            sid,
            &[
                asked(T0, "fix it"),
                called(T0 + 10, "m1", &["a", "b", "c"]),
                failed(T0 + 11, "a", "no"),
                failed(T0 + 12, "b", "no"),
                failed(T0 + 13, "c", "no"),
            ],
        );
        let case = spell(sid, T0 + 14, "failing", 3, Some("real"));
        let rows = replay(std::slice::from_ref(&case), |_| Some(one_message.clone()));
        assert_eq!(rows[0].verdict, "dropped");
        assert_eq!(rows[0].reason, "attempts=1");
        assert_eq!(rows[0].old, "failing:3");
        assert_eq!(exit_code(&rows), 1);

        let sid = "s-separate";
        let separate = session(
            "separate",
            sid,
            &[
                asked(T0, "fix it"),
                called(T0 + 10, "m1", &["a"]),
                failed(T0 + 11, "a", "no"),
                called(T0 + 12, "m2", &["b"]),
                failed(T0 + 13, "b", "no"),
                called(T0 + 14, "m3", &["c"]),
                failed(T0 + 15, "c", "no"),
            ],
        );
        let case = spell(sid, T0 + 16, "failing", 3, Some("real"));
        let rows = replay(std::slice::from_ref(&case), |_| Some(separate.clone()));
        assert_eq!(rows[0].verdict, "kept");
        assert_eq!(rows[0].new.as_deref(), Some("failing:3"));
        assert_eq!(exit_code(&rows), 0);
    }

    /// A ring with no transcript to read cannot be judged: it is not counted
    /// as dropped, so a session whose log is gone does not fail the run.
    #[test]
    fn a_real_ring_with_no_transcript_is_unknown_and_does_not_fail_the_run() {
        let case = spell("gone", T0, "quiet", 6, Some("real"));
        let rows = replay(&[case], |_| None);
        assert_eq!(rows[0].verdict, "unknown");
        assert_eq!(rows[0].reason, "no_transcript");
        assert_eq!(exit_code(&rows), 0);
    }

    /// The replay is run over the owner's own sessions and its output gets
    /// pasted into reports: what the agent was asked, ran or said must never
    /// appear in it, only ids, times and verdicts.
    #[test]
    fn the_output_quotes_nothing_from_the_transcript() {
        let mark = "ZQX-PRIVATE-7731";
        let sid = "s-private";
        let path = session(
            "private",
            sid,
            &[
                asked(T0, &format!("deploy {mark}")),
                called(T0 + 10, "m1", &["a"]),
                failed(T0 + 11, "a", mark),
                said(T0 + 20, &format!("done {mark}")),
            ],
        );
        let cases = [
            spell(sid, T0 + 15, "failing", 3, None),
            spell(sid, T0 + 400, "quiet", 6, Some("fine")),
        ];
        let rows = replay(&cases, |_| Some(path.clone()));
        let text = render(&rows, 7);
        let json = serde_json::to_string(&(&rows, summary(&rows))).unwrap();
        for out in [&text, &json] {
            assert!(!out.contains(mark), "{out}");
            assert!(!out.contains("deploy"), "{out}");
        }
        assert!(text.contains(&cases[0].id), "the id is what `stats label` takes");
    }

    /// Reading a transcript once and copying it at each recorded time is
    /// only a shortcut for reading it afresh up to that time: the verdicts
    /// must be the same, lines without a time included, or the replay judges
    /// something the window never saw.
    #[test]
    fn a_snapshot_judges_as_a_fresh_read_up_to_its_time() {
        let untimed = serde_json::json!({"type":"attachment","attachment":{"type":"queued_command"}})
            .to_string();
        let lines = [
            asked(T0, "go"),
            called(T0 + 10, "m1", &["a"]),
            failed(T0 + 20, "a", "x"),
            called(T0 + 30, "m2", &["b"]),
            failed(T0 + 40, "b", "x"),
            said(T0 + 50, "over"),
            called(T0 + 60, "m3", &["c"]),
            failed(T0 + 70, "c", "x"),
            untimed,
            called(T0 + 80, "m4", &["d"]),
        ];
        let text = lines.join("\n");
        let ats: Vec<u64> = [T0, T0 + 25, T0 + 50, T0 + 55, T0 + 75, T0 + 80, T0 + 900].into();
        let times: Vec<SystemTime> = ats.iter().map(|a| moment(*a)).collect();
        let snaps = snapshots(&text, &times);
        for (at, snap) in ats.iter().zip(&snaps) {
            let mut fresh = Snap::default();
            for line in &lines {
                let t = line_time(line);
                if t.is_some_and(|t| t > moment(*at)) {
                    break;
                }
                fresh.transcript.feed(line);
                fresh.last = t.or(fresh.last);
            }
            assert_eq!(format!("{:?}", snap.transcript), format!("{:?}", fresh.transcript));
            assert_eq!(snap.last, fresh.last);
            let read = |snap: &Snap| Read {
                session_id: "s".into(),
                snap: snap.clone(),
                sub: None,
            };
            for why in ["failing", "quiet"] {
                let case = spell("s", *at, why, 3, None);
                assert_eq!(
                    judge_spell(&case, &read(snap), &[], moment(*at)),
                    judge_spell(&case, &read(&fresh), &[], moment(*at)),
                );
            }
            assert_eq!(
                judge_stall(&read(snap), &[], moment(*at)),
                judge_stall(&read(&fresh), &[], moment(*at)),
            );
        }
        // Not all alike, or the comparison above proves nothing.
        assert_ne!(snaps[1].transcript.fail_streak, snaps[4].transcript.fail_streak);
        assert!(snaps[2].transcript.turn_over && !snaps[5].transcript.turn_over);
    }
}
