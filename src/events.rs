//! What the window tells an owner who is away about each dispatched task: that
//! it waits for them, is stuck, or ended a turn, and the alarms on the time of
//! any task in a role. One JSON line each in `events.jsonl`, with what it was
//! decided from in `watch-state.json`.
//!
//! The window restarts often, so an event is on disk before the state that
//! remembers it: a crash between the two reads the event back, and neither
//! repeats it nor forgets it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::{Ask, LedgerRow, Outcome, StoppedBy, WaitKind};
use crate::timer::Alarm;

/// How long a state holds before it is told: shorter ones are the session
/// passing through.
const WAITING_AFTER: u64 = 3;
const STUCK_AFTER: u64 = 10;
const RESULT_AFTER: u64 = 5;
/// How much longer a result waits for its summary, which may find that it is
/// really a question.
const SUMMARY_WAIT: u64 = 30;
/// How long a state is left before coming back to it is news.
const AGAIN_AFTER: u64 = 30;
const STUCK_AGAIN_AFTER: u64 = 60;
/// States remembered per turn; each is one thing it was told for.
const MARKS: usize = 200;

/// The most of one event's text, in UTF-16 units: what Telegram counts.
const TEXT_UNITS: usize = 3000;

/// The journal is kept this long, and events as long after they were written,
/// so a failure younger than this still has its event on disk if it was told.
const FAILURE_DAYS: u64 = 30;

/// Marks the key of a `问：` paragraph, or of a reply its summary calls a
/// question: told once a turn, however often the agent repeats it.
const QUESTION: &str = "question:";
const DONE: &str = "done:";
/// Marks the key of a reply that only its host says needs someone.
const ATTENTION: &str = "attention:";
/// Marks the key of a reply that may not be its turn's last word.
const UNSURE: &str = "unsure:";
const QUEUE_FAILED: &str = "queue:";
const SAY_FAILED: &str = "say:";
/// Marks the key of an alarm on its time, which its state does not change.
const TIMER: &str = "timer:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Waiting,
    Stuck,
    Result,
}

/// One line of `events.jsonl`. `host`, `role` and `dir` are the ledger's, so
/// the event names the dispatch even when the figure's own directory differs.
/// A task that is not on the ledger has its figure's, and no turn (zero): it
/// cannot be answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeEvent {
    pub v: u32,
    /// Only ever grows, across restarts too: a reader's place in the file.
    pub seq: u64,
    /// The same for the same event however often it is worked out again.
    pub id: String,
    pub at: u64,
    pub kind: Kind,
    /// Only on a result.
    pub outcome: Option<Outcome>,
    pub by: Option<StoppedBy>,
    pub session_id: String,
    #[serde(rename = "ref")]
    pub task_ref: u64,
    pub turn: u64,
    pub host: String,
    pub role: String,
    pub dir: String,
    pub task: String,
    pub text: String,
    pub ask: Option<Ask>,
    /// With `turn_key`, what it takes to remember this event from its line
    /// alone.
    pub key: String,
    #[serde(default)]
    pub turn_key: Option<String>,
}

impl OfficeEvent {
    /// Whether it is about a message or the time, and not about what the
    /// session is doing.
    fn is_aside(&self) -> bool {
        [QUEUE_FAILED, SAY_FAILED, TIMER]
            .iter()
            .any(|of| self.key.starts_with(of))
    }
}

/// What a task is doing. `key` is what makes two of them the same: wording
/// that changes by itself, such as a clock, must not be in it. It is of the
/// whole reply, and `text` is no more of that than is ever told: a reply can
/// be megabytes, and this is kept and compared every second.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "lowercase")]
pub enum Phase {
    /// Not known now, which is not a change: nothing is decided from it.
    #[default]
    Unknown,
    Working,
    Waiting {
        key: String,
        wait: WaitKind,
        text: String,
        ask: Option<Ask>,
    },
    Stuck {
        key: String,
        text: String,
    },
    Finished {
        key: String,
        outcome: Outcome,
        by: Option<StoppedBy>,
        text: String,
    },
}

impl Phase {
    /// Waiting on an answer in words. `id` is the question's fingerprint.
    pub fn question(id: &str, text: &str) -> Self {
        Self::Waiting {
            key: format!("{QUESTION}{id}"),
            wait: WaitKind::Reply,
            text: cut(text, TEXT_UNITS),
            ask: None,
        }
    }

    /// Waiting on someone, for no reason it gave. `id` is its last reply's
    /// fingerprint.
    pub fn attention(id: &str, text: &str) -> Self {
        Self::Waiting {
            key: format!("{ATTENTION}{id}"),
            wait: WaitKind::Reply,
            text: cut(text, TEXT_UNITS),
            ask: None,
        }
    }

    /// It may have more to say, and nothing will tell. `id` is its last
    /// reply's fingerprint. Told, that reply is not told again as a result.
    pub fn unsure(id: &str, text: &str) -> Self {
        Self::Waiting {
            key: format!("{UNSURE}{id}"),
            wait: WaitKind::Reply,
            text: cut(text, TEXT_UNITS),
            ask: None,
        }
    }

    /// A turn that is over. `id` is its reply's fingerprint: a later reply in
    /// the same turn is another result.
    pub fn done(id: &str, text: &str) -> Self {
        Self::Finished {
            key: format!("{DONE}{id}"),
            outcome: Outcome::Done,
            by: None,
            text: cut_start(text, TEXT_UNITS),
        }
    }

    pub fn stopped(by: StoppedBy, text: &str) -> Self {
        Self::Finished {
            key: "stopped".into(),
            outcome: Outcome::Stopped,
            by: Some(by),
            text: cut_start(text, TEXT_UNITS),
        }
    }

    pub fn failed(text: &str) -> Self {
        Self::Finished {
            key: "failed".into(),
            outcome: Outcome::Failed,
            by: None,
            text: cut_start(text.trim_end(), TEXT_UNITS),
        }
    }

    /// `None` for the two that are never told.
    fn told_as(&self) -> Option<(Kind, &str)> {
        match self {
            Self::Unknown | Self::Working => None,
            Self::Waiting { key, .. } => Some((Kind::Waiting, key)),
            Self::Stuck { key, .. } => Some((Kind::Stuck, key)),
            Self::Finished { key, .. } => Some((Kind::Result, key)),
        }
    }

    fn same_as(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
            && self.told_as() == other.told_as()
    }

    fn text(&self) -> &str {
        match self {
            Self::Unknown | Self::Working => "",
            Self::Waiting { text, .. } | Self::Stuck { text, .. } | Self::Finished { text, .. } => {
                text
            }
        }
    }
}

/// The session's process when it was last looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Process {
    At {
        pid: i32,
        working: bool,
    },
    /// Mid-turn with none: it has crashed and may be coming back.
    Lost,
    Ended,
}

/// One look at one task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    /// Which turn it is on; `None` when that could not be read, which leaves
    /// it on the turn it was.
    pub turn_key: Option<String>,
    pub phase: Phase,
    /// When `phase` began, in unix seconds, if the host recorded it.
    pub since: Option<u64>,
    /// A summary that may make a question of this result is still coming.
    pub summarizing: bool,
    /// Waiting with its process gone, as a session is after eight idle hours.
    pub asleep: bool,
    /// `None` when the host keeps no process to come back.
    pub process: Option<Process>,
    /// When an operation last did anything to the session: a process that
    /// changed after that did not crash.
    pub last_op: u64,
}

/// Something a session was told for, until its next turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    kind: Kind,
    key: String,
    /// When it was first seen in some other state. Kept across a restart: an
    /// owner who answered just before one must hear of the next wait.
    left: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Counts {
    waiting: u64,
    stuck: u64,
    result: u64,
}

impl Counts {
    fn of(&mut self, kind: Kind) -> &mut u64 {
        match kind {
            Kind::Waiting => &mut self.waiting,
            Kind::Stuck => &mut self.stuck,
            Kind::Result => &mut self.result,
        }
    }
}

/// What one session has been told for, and how it was last known to be.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tracked {
    pub turn: u64,
    turn_key: Option<String>,
    /// The last one known, so a task still says what it waits for while its
    /// host cannot be asked.
    pub phase: Phase,
    pub since: u64,
    marks: Vec<Mark>,
    sent: Counts,
    /// Until its first settled state: one that began before this moment is
    /// where the task already was, not news.
    baseline: Option<u64>,
    /// The process last seen mid-turn, and when.
    ran: Option<(i32, u64)>,
    lost: bool,
    /// It crashed this turn and came back by itself.
    recovered: bool,
    /// The state now and when it began to hold. Not kept: a state has to hold
    /// again after a restart, since nobody saw it meanwhile.
    #[serde(skip)]
    held: Option<(Phase, u64)>,
    /// It waits or has ended, has for long enough, and whatever there was to
    /// tell of that is told. Sending it a message before then starts another
    /// turn, and what this one came to is never told.
    #[serde(skip)]
    pub settled: bool,
}

impl Tracked {
    /// Move to `key`'s turn. `false` when it names an earlier one, which is a
    /// stale read: everything else in it is stale too.
    fn enter_turn(&mut self, key: Option<&str>) -> bool {
        self.turn = self.turn.max(1);
        let Some(key) = key else { return true };
        if let Some(had) = &self.turn_key {
            if had == key {
                return true;
            }
            if let (Ok(had), Ok(key)) = (had.parse::<u64>(), key.parse::<u64>())
                && key < had
            {
                return false;
            }
            self.start_turn(self.turn + 1);
        }
        self.turn_key = Some(key.to_owned());
        true
    }

    fn start_turn(&mut self, turn: u64) {
        self.turn = turn;
        self.marks.clear();
        self.sent = Counts::default();
        (self.ran, self.lost, self.recovered) = (None, false, false);
        self.held = None;
    }

    fn watch_process(&mut self, process: Process, last_op: u64, now: u64) {
        let touched = self.ran.is_some_and(|(_, at)| last_op >= at);
        match process {
            Process::At { pid, working } => {
                let came_back = self.lost || self.ran.is_some_and(|(ran, _)| ran != pid);
                self.recovered |= came_back && !touched;
                self.lost = false;
                self.ran = working.then(|| match self.ran {
                    // Its first sighting: rewriting the time would rewrite the
                    // file every second it works.
                    Some((ran, at)) if ran == pid && !touched => (pid, at),
                    _ => (pid, now),
                });
            }
            Process::Lost => self.lost = self.ran.is_some() && !touched,
            Process::Ended => (self.ran, self.lost) = (None, false),
        }
    }

    /// What to say about its state, with what else its owner must know.
    pub fn text(&self) -> String {
        let text = self.phase.text();
        let cut = |most| match self.phase {
            // A report says what it came to at its end.
            Phase::Finished { .. } => cut_start(text, most),
            _ => cut(text, most),
        };
        if !self.recovered {
            return cut(TEXT_UNITS);
        }
        let note = crate::i18n::t(
            "进程异常退出后自动恢复，命令可能重复执行",
            "its process crashed and came back by itself; commands may have run twice",
        );
        if text.is_empty() {
            return note.to_owned();
        }
        let room = TEXT_UNITS.saturating_sub(units(note) + 2);
        format!("{}\n\n{note}", cut(room))
    }

    /// As if `event` had just been written.
    fn replay(&mut self, event: &OfficeEvent) {
        let Some(n) = event
            .id
            .rsplit(':')
            .next()
            .and_then(|n| n.parse::<u64>().ok())
        else {
            return;
        };
        if event.turn != self.turn {
            self.start_turn(event.turn);
            self.turn_key = None;
        }
        if event.turn_key.is_some() {
            self.turn_key.clone_from(&event.turn_key);
        }
        let sent = self.sent.of(event.kind);
        *sent = n.max(*sent);
        self.mark(event.kind, &event.key);
        self.since = event.at;
        self.baseline = None;
        let (key, text) = (event.key.clone(), event.text.clone());
        self.phase = match (event.kind, event.outcome) {
            (Kind::Waiting, _) => Phase::Waiting {
                wait: if event.key.starts_with(QUESTION) {
                    WaitKind::Reply
                } else {
                    WaitKind::Prompt
                },
                ask: event.ask.clone(),
                key,
                text,
            },
            (Kind::Stuck, _) => Phase::Stuck { key, text },
            (Kind::Result, outcome) => Phase::Finished {
                outcome: outcome.unwrap_or(Outcome::Done),
                by: event.by,
                key,
                text,
            },
        };
    }

    /// `obs`'s phase, or what this turn was already told for when `obs` only
    /// knows less about it than it did then. Neither the end of an idle
    /// process nor a restart of the window is news.
    fn settle(&mut self, obs: &Observation) -> Phase {
        let told = match &obs.phase {
            // Only a summary said that this very reply asks something, and
            // there is none without a figure, or just after a restart.
            Phase::Finished { key, text, .. } => key
                .strip_prefix(DONE)
                .map(|id| Phase::question(id, text))
                // Its start was kept then, and only its end is here.
                .map(|asked| match self.phase.same_as(&asked) {
                    true => self.phase.clone(),
                    false => asked,
                })
                .filter(|asked| {
                    asked
                        .told_as()
                        .is_some_and(|(k, key)| self.was_told(k, key))
                }),
            // What the prompt was for went with the process.
            Phase::Waiting { key, .. } if obs.asleep && key.starts_with(ATTENTION) => {
                Some(self.phase.clone()).filter(|before| match before {
                    Phase::Waiting {
                        key,
                        wait: WaitKind::Prompt,
                        ..
                    } => self.was_told(Kind::Waiting, key),
                    _ => false,
                })
            }
            _ => None,
        };
        told.unwrap_or_else(|| obs.phase.clone())
    }

    /// Whether turn `turn_key` was told for the reply or question `id`, in
    /// whichever way it was seen then.
    pub fn heard(&self, turn_key: Option<&str>, id: &str) -> bool {
        let of = |m: &Mark| m.key.split_once(':').is_some_and(|(_, had)| had == id);
        self.turn_key.as_deref() == turn_key && self.marks.iter().any(of)
    }

    /// Whether the turn `turn_key` was last known to have been stopped, or to
    /// have crashed: whatever it had said by then is not what it came to.
    pub fn cut_off(&self, turn_key: Option<&str>) -> bool {
        let Phase::Finished { outcome, .. } = &self.phase else {
            return false;
        };
        self.turn_key.as_deref() == turn_key && *outcome != Outcome::Done
    }

    fn was_told(&self, kind: Kind, key: &str) -> bool {
        self.marks.iter().any(|m| m.kind == kind && m.key == key)
    }

    fn mark(&mut self, kind: Kind, key: &str) {
        if let Some(mark) = self.find(kind, key) {
            mark.left = None;
            return;
        }
        if self.marks.len() == MARKS {
            self.marks.remove(0);
        }
        self.marks.push(Mark {
            kind,
            key: key.to_owned(),
            left: None,
        });
    }

    fn find(&mut self, kind: Kind, key: &str) -> Option<&mut Mark> {
        self.marks
            .iter_mut()
            .find(|m| m.kind == kind && m.key == key)
    }
}

/// How long the state `key` is left before it is news again; `None` is never,
/// within one turn.
fn again_after(kind: Kind, key: &str) -> Option<u64> {
    match kind {
        Kind::Waiting if key.starts_with(QUESTION) || key.starts_with(UNSURE) => None,
        Kind::Result if key.starts_with(DONE) => None,
        Kind::Waiting | Kind::Result => Some(AGAIN_AFTER),
        Kind::Stuck => Some(STUCK_AGAIN_AFTER),
    }
}

/// Take in one look at `row`'s session. The events have no `seq` yet: they
/// get one as they are written.
pub fn advance(
    row: &LedgerRow,
    old: &mut Tracked,
    obs: &Observation,
    now: u64,
) -> Vec<OfficeEvent> {
    old.settled = false;
    if !old.enter_turn(obs.turn_key.as_deref()) {
        old.held = None;
        return Vec::new();
    }
    if let Some(process) = obs.process {
        old.watch_process(process, obs.last_op, now);
    }
    let phase = old.settle(obs);
    if phase == Phase::Unknown {
        old.held = None;
        return Vec::new();
    }
    if !old.phase.same_as(&phase) {
        old.since = obs.since.unwrap_or(now);
        old.phase = phase.clone();
    } else if !matches!(phase, Phase::Stuck { .. }) {
        // How long it has been stuck is worded by the minute.
        old.phase = phase.clone();
    }
    let began = match &old.held {
        Some((before, at)) if before.same_as(&phase) => *at,
        _ => {
            old.held = Some((phase.clone(), now));
            now
        }
    };
    let told_as = phase.told_as();
    for mark in &mut old.marks {
        if Some((mark.kind, mark.key.as_str())) != told_as {
            mark.left.get_or_insert(now);
        }
    }
    let after = match told_as {
        None | Some((Kind::Waiting, _)) => WAITING_AFTER,
        Some((Kind::Stuck, _)) => STUCK_AFTER,
        Some((Kind::Result, _)) if obs.summarizing => RESULT_AFTER + SUMMARY_WAIT,
        Some((Kind::Result, _)) => RESULT_AFTER,
    };
    let mut news = false;
    if let Some((kind, key)) = told_as {
        let unsure = key.strip_prefix(DONE).map(|id| format!("{UNSURE}{id}"));
        let unsure = unsure.is_some_and(|key| old.was_told(Kind::Waiting, &key));
        news = match old.find(kind, key) {
            None => !unsure,
            Some(mark) => {
                let again = again_after(kind, key)
                    .zip(mark.left)
                    .is_some_and(|(after, left)| now.saturating_sub(left) >= after);
                if !again {
                    mark.left = None;
                }
                again
            }
        };
    }
    if now.saturating_sub(began) < after {
        return Vec::new();
    }
    old.settled = matches!(told_as, Some((Kind::Waiting | Kind::Result, _)));
    let was_so = old
        .baseline
        .take()
        .is_some_and(|b| obs.since.unwrap_or(row.at) < b);
    let Some((kind, key)) = told_as.filter(|_| news) else {
        return Vec::new();
    };
    old.mark(kind, key);
    if was_so {
        return Vec::new();
    }
    let n = old.sent.of(kind);
    *n += 1;
    let word = match kind {
        Kind::Waiting => "waiting",
        Kind::Stuck => "stuck",
        Kind::Result => "result",
    };
    let id = format!("{}:t{}:{word}:{n}", row.session_id, old.turn);
    let mut event = event(row, old, kind, id, key, old.text(), now);
    if let Phase::Waiting { ask, .. } = &phase {
        event.ask.clone_from(ask);
    }
    if let Phase::Finished { outcome, by, .. } = &phase {
        (event.outcome, event.by) = (Some(*outcome), *by);
    }
    vec![event]
}

fn event(
    row: &LedgerRow,
    tracked: &Tracked,
    kind: Kind,
    id: String,
    key: &str,
    text: String,
    now: u64,
) -> OfficeEvent {
    OfficeEvent {
        v: 2,
        seq: 0,
        id,
        at: now,
        kind,
        outcome: None,
        by: None,
        session_id: row.session_id.clone(),
        task_ref: row.task_ref,
        turn: tracked.turn.max(1),
        host: row.host.clone(),
        role: row.role.clone(),
        dir: row.dir.clone(),
        task: row.task.clone(),
        text,
        ask: None,
        key: key.to_owned(),
        turn_key: tracked.turn_key.clone(),
    }
}

fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s` within `most` UTF-16 units, its start kept.
fn cut(s: &str, most: usize) -> String {
    if units(s) <= most {
        return s.to_owned();
    }
    let mut left = most.saturating_sub(1);
    let kept: String = s
        .chars()
        .take_while(|c| {
            let fits = c.len_utf16() <= left;
            left = left.saturating_sub(c.len_utf16());
            fits
        })
        .collect();
    kept + "…"
}

/// `s` within `most` UTF-16 units, its end kept.
fn cut_start(s: &str, most: usize) -> String {
    if units(s) <= most {
        return s.to_owned();
    }
    let mut over = units(s) + 1 - most;
    let from = s.char_indices().find(|(_, c)| {
        let cut = over == 0;
        over = over.saturating_sub(c.len_utf16());
        cut
    });
    format!("…{}", from.map_or("", |(i, _)| &s[i..]))
}

/// A message that did not reach its session, or may not have: one that was
/// queued, or a `say` that stopped its session first.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub op_id: String,
    pub queued: bool,
    /// How it ended; `None` when it was cut off part way.
    pub receipt: Option<Value>,
    pub at: u64,
}

impl Failure {
    fn key(&self) -> String {
        let what = if self.queued {
            QUEUE_FAILED
        } else {
            SAY_FAILED
        };
        format!("{what}{}", self.op_id)
    }

    /// The outcome and what to do come first: the message is what gets cut.
    fn text(&self, message: Option<&str>) -> String {
        let receipt = self.receipt.clone().unwrap_or_default();
        // Only what its receipt says outright, which is apart from whether it
        // may be tried again. One cut off part way has none.
        let sent = receipt.get("sent");
        let unsent = sent == Some(&Value::Bool(false));
        let outcome = match (unsent, self.queued) {
            (true, true) => crate::i18n::t("排队的消息没有送到", "The queued message was not sent"),
            (true, false) => crate::i18n::t("续聊失败，消息没有送到", "The reply was not sent"),
            (false, true) => crate::i18n::t(
                "不确定排队的消息有没有送到",
                "The queued message may or may not have been sent",
            ),
            (false, false) => crate::i18n::t(
                "续聊失败，不确定消息有没有送到",
                "The reply failed; it may or may not have been sent",
            ),
        };
        // Nothing here may invite sending again what may have arrived.
        let next = match receipt["code"].as_str().filter(|_| unsent) {
            // Something newer came, or it waited too long. Only the words of
            // the reason tell the two apart, so this has to fit both.
            Some("stale") => crate::i18n::t(
                "下一步：先看会话现在的状态和最新消息，再决定要不要重新发送。",
                "Next: look at the session and its latest messages, then decide whether to send it again.",
            ),
            Some("resumes_agents") => crate::i18n::t(
                "下一步：之前的子代理会先恢复，再由它尝试停掉，期间可能把命令再跑一遍。确认接受这个风险后再重新发送。",
                "Next: earlier subagents come back first and may run commands again before they are stopped. Send it again only if you accept that.",
            ),
            _ if unsent && receipt["retry"] == "new_op" => {
                crate::i18n::t("下一步：可以重新发送。", "Next: you can send it again.")
            }
            _ => crate::i18n::t(
                "下一步：先看会话现在的状态，不要直接重发。",
                "Next: look at the session first; do not just send it again.",
            ),
        };
        let mut text = outcome.to_owned();
        // The reason in a receipt from before `sent` may say that it was not,
        // which the line above cannot say without it.
        if let Some(why) = receipt["error"].as_str().filter(|_| sent.is_some()) {
            text += &format!("\n{}", cut(why, 500));
        }
        text += &format!("\n{next}");
        let Some(message) = message else {
            return text;
        };
        let title = crate::i18n::t("原文：", "Message: ");
        let room = TEXT_UNITS.saturating_sub(units(&text) + units(title) + 1);
        format!("{text}\n{title}{}", cut(message, room))
    }
}

/// What is known about one task in one step.
#[derive(Debug, Clone)]
pub struct Look {
    pub row: LedgerRow,
    pub obs: Observation,
    pub failures: Vec<Failure>,
    pub alarms: Vec<Alarm>,
    /// Not on the ledger: only its alarms are told, and there is no turn of
    /// it to answer.
    pub stray: bool,
    /// Queued messages that have not ended, by operation, and their texts
    /// where they can still be read: the file is gone once they end.
    pub queued: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    v: u32,
    /// Every event up to this one is in what follows.
    seq: u64,
    /// The [`Tracked::baseline`] of a task seen for the first time.
    baseline: u64,
    sessions: BTreeMap<String, Tracked>,
    /// Texts of queued messages that have not ended, by operation.
    queued: BTreeMap<String, String>,
}

/// The two files. Only the window writes them.
#[derive(Debug)]
pub struct Log {
    events: PathBuf,
    state: PathBuf,
    saved: Saved,
    /// `saved` as it is on disk, and the messages whose texts are in it.
    written: String,
    /// It may not be what `written` is.
    unwritten: bool,
    written_texts: HashSet<String>,
    ids: HashSet<String>,
    /// A write failed part way, so the files have to be read again.
    broken: bool,
    /// How often the state was put together.
    #[cfg(test)]
    wrote: usize,
}

impl Log {
    /// `cutover` is when this office took over from one that kept other
    /// events: what its tasks were already doing then is not news.
    pub fn open(dir: &Path, cutover: Option<u64>, now: u64) -> io::Result<Self> {
        let (events, state) = (dir.join("events.jsonl"), dir.join("watch-state.json"));
        let lines: Vec<Value> = crate::store::read_jsonl(&events)?;
        let mut written = String::new();
        let mut lost = false;
        let mut saved = match std::fs::read(&state) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(saved) => {
                    written = String::from_utf8_lossy(&bytes).into_owned();
                    saved
                }
                Err(e) => {
                    let backup = dir.join(format!("watch-state.bad-{now}.json"));
                    std::fs::rename(&state, &backup)?;
                    eprintln!(
                        "agent-office: {} 读不了，已改名为 {}，从已有事件恢复：{e}",
                        state.display(),
                        backup.display()
                    );
                    lost = true;
                    Saved::default()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Saved {
                baseline: cutover.unwrap_or(0),
                ..Saved::default()
            },
            Err(e) => return Err(e),
        };
        saved.v = 1;
        let known = saved.seq;
        let mut ids = HashSet::new();
        for line in lines {
            let seq = line["seq"].as_u64().unwrap_or(0);
            saved.seq = saved.seq.max(seq);
            if let Some(id) = line["id"].as_str() {
                ids.insert(id.to_owned());
            }
            if seq <= known {
                continue;
            }
            match serde_json::from_value::<OfficeEvent>(line) {
                Ok(event) => {
                    if !event.is_aside() {
                        saved
                            .sessions
                            .entry(event.session_id.clone())
                            .or_default()
                            .replay(&event);
                    }
                }
                Err(e) => eprintln!("agent-office: 有一条事件读不了：{e}"),
            }
        }
        if lost {
            // What the events cannot tell is told by nobody: better to miss
            // one change than to push every old result again.
            saved.baseline = now;
            for tracked in saved.sessions.values_mut() {
                tracked.baseline = Some(now);
            }
        }
        Ok(Self {
            events,
            state,
            unwritten: true,
            written_texts: HashSet::new(),
            saved,
            written,
            ids,
            broken: false,
            #[cfg(test)]
            wrote: 0,
        })
    }

    pub fn tracked(&self, session_id: &str) -> Option<&Tracked> {
        self.saved.sessions.get(session_id)
    }

    /// Take in one look at every task on the ledger, and at the alarms of the
    /// ones off it, and write what is new.
    /// After an error nothing has changed: the next step works it out again.
    pub fn step(&mut self, looks: &[Look], now_ms: u64) -> io::Result<()> {
        let now = now_ms / 1000;
        self.written_texts.clear();
        if self.broken {
            *self = Self::open(
                self.events.parent().unwrap_or(Path::new(".")),
                Some(self.saved.baseline),
                now,
            )?;
        }
        let mut next = self.saved.clone();
        let mut fresh = Vec::new();
        let mut open = BTreeSet::new();
        for look in looks {
            if look.stray {
                let untracked = Tracked::default();
                let told = self.alarms(look, &untracked, now);
                fresh.extend(told.map(|e| OfficeEvent { turn: 0, ..e }));
                continue;
            }
            let baseline = Some(next.baseline).filter(|b| *b > 0);
            let tracked = next
                .sessions
                .entry(look.row.session_id.clone())
                .or_insert_with(|| Tracked {
                    baseline,
                    ..Tracked::default()
                });
            fresh.extend(advance(&look.row, tracked, &look.obs, now));
            for failure in &look.failures {
                let key = failure.key();
                let id = format!("{}:{key}", look.row.session_id);
                if failure.at + FAILURE_DAYS * 24 * 60 * 60 <= now || self.ids.contains(&id) {
                    continue;
                }
                let message = next.queued.get(&failure.op_id).map(String::as_str);
                let text = failure.text(message);
                fresh.push(event(&look.row, tracked, Kind::Stuck, id, &key, text, now));
            }
            fresh.extend(self.alarms(look, tracked, now));
            for (op_id, text) in &look.queued {
                open.insert(op_id.clone());
                if let Some(text) = text {
                    next.queued.insert(op_id.clone(), text.clone());
                }
            }
        }
        let known: HashSet<&str> = looks.iter().map(|l| l.row.session_id.as_str()).collect();
        next.sessions.retain(|id, _| known.contains(id.as_str()));
        next.queued.retain(|op_id, _| open.contains(op_id));
        for event in &mut fresh {
            next.seq = now_ms.max(next.seq + 1);
            event.seq = next.seq;
        }
        if let Err(e) = crate::store::append_jsonl(&self.events, &fresh, true) {
            // It may be on disk all the same.
            self.broken = true;
            return Err(e);
        }
        self.ids.extend(fresh.into_iter().map(|e| e.id));
        if next != self.saved {
            self.saved = next;
            self.unwritten = true;
        }
        if self.unwritten {
            self.write_state()?;
        }
        self.written_texts = self.saved.queued.keys().cloned().collect();
        Ok(())
    }

    /// `look`'s alarms that no event has told yet.
    fn alarms(
        &self,
        look: &Look,
        tracked: &Tracked,
        now: u64,
    ) -> impl Iterator<Item = OfficeEvent> {
        look.alarms.iter().filter_map(move |alarm| {
            let key = format!("{TIMER}{}", alarm.key);
            let id = format!("{}:{key}", look.row.session_id);
            let text = alarm.text.clone();
            (!self.ids.contains(&id))
                .then(|| event(&look.row, tracked, Kind::Stuck, id, &key, text, now))
        })
    }

    fn write_state(&mut self) -> io::Result<()> {
        #[cfg(test)]
        {
            self.wrote += 1;
        }
        let body = serde_json::to_string(&self.saved).map_err(io::Error::other)?;
        if body != self.written {
            let tmp = self.state.with_extension("json.tmp");
            crate::atomic::write_private(&self.state, &tmp, body.as_bytes())?;
            self.written = body;
        }
        self.unwritten = false;
        Ok(())
    }

    /// Whether the last step got all of it to disk, the text of the queued
    /// message `op_id` too. It has to be before that is sent: its own file
    /// goes as it ends, and what did not arrive has to be quoted, if need be
    /// by the next window.
    pub fn has_text(&self, op_id: &str) -> bool {
        self.written_texts.contains(op_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic::tests::scratch;

    const T0: u64 = 1_800_000_000;

    fn row() -> LedgerRow {
        LedgerRow {
            task_ref: 17,
            at: T0,
            ..LedgerRow::new("sid", "claude", "backend", "/abs", "写接口")
        }
    }

    fn at(turn: u64, phase: Phase) -> Observation {
        Observation {
            turn_key: Some(turn.to_string()),
            phase,
            ..Observation::default()
        }
    }

    fn input(key: &str) -> Phase {
        Phase::Waiting {
            key: key.into(),
            wait: WaitKind::Prompt,
            text: "等你确认".into(),
            ask: None,
        }
    }

    fn stuck(key: &str, text: &str) -> Phase {
        Phase::Stuck {
            key: key.into(),
            text: text.into(),
        }
    }

    /// The window as its restarts see it: only the two files outlive one.
    struct Window {
        dir: PathBuf,
        log: Log,
        now: u64,
    }

    impl Drop for Window {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }

    impl Window {
        fn new(name: &str) -> Self {
            Self::upgraded(name, None)
        }

        fn upgraded(name: &str, cutover: Option<u64>) -> Self {
            let dir = scratch(&format!("events-{name}"));
            let log = Log::open(&dir, cutover, T0).unwrap();
            Self { dir, log, now: T0 }
        }

        fn restart(&mut self) {
            self.log = Log::open(&self.dir, None, self.now).unwrap();
        }

        fn look(&mut self, obs: &Observation) {
            self.look_with(obs, Vec::new(), BTreeMap::new());
        }

        fn look_with(
            &mut self,
            obs: &Observation,
            failures: Vec<Failure>,
            queued: BTreeMap<String, Option<String>>,
        ) {
            let look = Look {
                row: row(),
                obs: obs.clone(),
                failures,
                alarms: Vec::new(),
                stray: false,
                queued,
            };
            self.log.step(&[look], self.now * 1000).unwrap();
        }

        /// `obs` for `secs` seconds, looked at every second as the window does.
        fn hold(&mut self, obs: &Observation, secs: u64) {
            for _ in 0..secs {
                self.look(obs);
                self.now += 1;
            }
        }

        fn events(&self) -> Vec<OfficeEvent> {
            let events: Vec<OfficeEvent> =
                crate::store::read_jsonl(&self.dir.join("events.jsonl")).unwrap();
            let ids: HashSet<&str> = events.iter().map(|e| e.id.as_str()).collect();
            assert_eq!(ids.len(), events.len(), "an id was written twice");
            assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
            events
        }

        fn ids(&self) -> Vec<String> {
            self.events()
                .iter()
                .map(|e| e.id.replace("sid:", ""))
                .collect()
        }
    }

    /// A session taken up again is the same session: what the first turn was
    /// told for must not swallow the second turn's result, question or stall,
    /// or an owner who replied once never hears from it again.
    #[test]
    fn every_turn_tells_its_own_result_wait_and_stall() {
        let mut w = Window::new("turns");
        for turn in 1..=3 {
            w.hold(&at(turn, Phase::Working), 10);
            w.hold(&at(turn, stuck("quiet", "5 分钟没动静")), 15);
            w.hold(&at(turn, Phase::question("q", "问：继续吗")), 5);
            // The same words as the turn before, which is still an answer.
            w.hold(&at(turn, Phase::done("r", "改好了")), 10);
        }
        let want: Vec<String> = (1..=3)
            .flat_map(|t| ["stuck", "waiting", "result"].map(|k| format!("t{t}:{k}:1")))
            .collect();
        assert_eq!(w.ids(), want);
        let last = w.events().pop().unwrap();
        assert_eq!((last.turn, last.outcome), (3, Some(Outcome::Done)));
        assert_eq!(last.text, "改好了");
    }

    /// The replay the owner was promised: three turns and three real waits
    /// are six messages. An hour on the clock, twenty flips between working
    /// and waiting and three restarts add none, and what began while the
    /// window was down is told once when it is back.
    #[test]
    fn a_long_day_tells_each_thing_once() {
        let mut w = Window::new("day");
        let working = at(1, Phase::Working);
        // Past the hour, where `59m` turns into `1h00m`.
        for m in 55..75 {
            let text = format!("{m} 分钟没动静");
            w.hold(&at(1, stuck("quiet", &text)), 60);
        }
        assert_eq!(w.ids(), ["t1:stuck:1"]);
        for _ in 0..20 {
            w.hold(&working, 5);
            w.hold(&at(1, input("input:a")), 5);
        }
        assert_eq!(w.ids()[1..], ["t1:waiting:1"]);
        for _ in 0..3 {
            w.restart();
            w.look(&at(1, Phase::Unknown));
            w.hold(&at(1, input("input:a")), 20);
        }
        assert_eq!(w.ids().len(), 2, "{:?}", w.ids());
        // Answered, and asked again once it has gone on for a while.
        for _ in 0..2 {
            w.hold(&working, 31);
            w.hold(&at(1, input("input:a")), 5);
        }
        assert_eq!(w.ids()[2..], ["t1:waiting:2", "t1:waiting:3"]);
        w.hold(&at(1, Phase::done("r1", "一")), 10);

        w.hold(&at(2, Phase::Working), 10);
        w.now += 600;
        w.restart();
        w.hold(&at(2, Phase::done("r2", "二")), 10);
        w.restart();
        w.hold(&at(2, Phase::done("r2", "二")), 10);
        w.hold(&at(3, Phase::Working), 10);
        w.now += 600;
        w.restart();
        w.hold(&at(3, Phase::question("q", "问：三")), 10);
        w.restart();
        w.hold(&at(3, Phase::question("q", "问：三")), 10);
        w.hold(&at(3, Phase::done("r3", "三")), 10);
        assert_eq!(
            w.ids()[4..],
            ["t1:result:1", "t2:result:1", "t3:waiting:1", "t3:result:1"]
        );
    }

    /// Someone who answered within half a minute is not asked again for the
    /// same thing, but a new question is asked at once: one way spams, the
    /// other leaves the agent waiting for good.
    #[test]
    fn a_wait_is_new_after_half_a_minute_away_or_with_another_question() {
        let mut w = Window::new("again");
        let (a, b) = (at(1, input("ask:a")), at(1, input("ask:b")));
        let working = at(1, Phase::Working);
        w.hold(&a, 2);
        w.hold(&working, 5);
        assert_eq!(w.ids().len(), 0, "a prompt answered at once is not news");
        w.hold(&a, 5);
        w.hold(&b, 5);
        w.hold(&a, 5);
        assert_eq!(w.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        w.hold(&working, 29);
        w.hold(&a, 5);
        assert_eq!(w.ids().len(), 2);
        // Not knowing for a while is not going away.
        w.hold(&at(1, Phase::Unknown), 100);
        w.hold(&a, 5);
        assert_eq!(w.ids().len(), 2);
        w.hold(&working, 30);
        w.hold(&a, 5);
        assert_eq!(w.ids().len(), 3);
        // Answered just before a restart and asked again after it: forgetting
        // when it was left would lose this one.
        w.hold(&working, 10);
        w.restart();
        w.now += 25;
        w.hold(&a, 5);
        assert_eq!(w.ids().len(), 4);
    }

    /// An agent repeats its question each time a subagent reports back, which
    /// can be minutes apart. It is one question until its words change.
    #[test]
    fn a_repeated_question_is_told_once_and_a_changed_one_again() {
        let mut w = Window::new("question");
        let a = at(1, Phase::question("a", "问：红还是蓝"));
        w.hold(&a, 5);
        for _ in 0..3 {
            w.hold(&at(1, Phase::Working), 120);
            w.hold(&a, 5);
        }
        assert_eq!(w.ids(), ["t1:waiting:1"]);
        w.hold(&at(1, Phase::question("b", "问：大还是小")), 5);
        w.hold(&at(1, Phase::Working), 120);
        w.hold(&a, 5);
        assert_eq!(w.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        // A question ends the turn, and is told instead of its result.
        assert!(w.events().iter().all(|e| e.kind == Kind::Waiting));
    }

    /// The clock in "5 minutes quiet" moves by itself. Told by its words, one
    /// stall was a message a minute.
    #[test]
    fn a_stall_is_told_by_its_kind_and_again_after_a_minute_of_work() {
        let mut w = Window::new("stuck");
        w.hold(&at(1, stuck("quiet", "5 分钟没动静")), 9);
        w.hold(&at(1, Phase::Working), 5);
        assert!(w.ids().is_empty(), "a moment's stall is not news");
        w.hold(&at(1, stuck("quiet", "5 分钟没动静")), 60);
        w.hold(&at(1, stuck("quiet", "6 分钟没动静")), 60);
        assert_eq!(w.events()[0].text, "5 分钟没动静");
        assert_eq!(w.ids(), ["t1:stuck:1"]);
        w.hold(&at(1, stuck("failing", "连续失败 3 次")), 15);
        assert_eq!(w.ids().len(), 2);
        w.hold(&at(1, Phase::Working), 59);
        w.hold(&at(1, stuck("failing", "连续失败 4 次")), 15);
        assert_eq!(w.ids().len(), 2);
        w.hold(&at(1, Phase::Working), 60);
        w.hold(&at(1, stuck("failing", "连续失败 4 次")), 15);
        assert_eq!(w.ids().len(), 3);
    }

    /// A subagent can report after the turn's result was told. What the agent
    /// then adds is news; the same reply, read again, is not.
    #[test]
    fn a_later_reply_in_the_same_turn_is_another_result() {
        let mut w = Window::new("reply");
        w.hold(&at(1, Phase::done("a", "先这样")), 10);
        w.hold(&at(1, Phase::Working), 100);
        w.hold(&at(1, Phase::done("a", "先这样")), 10);
        assert_eq!(w.ids(), ["t1:result:1"]);
        w.hold(&at(1, Phase::done("b", "子代理也做完了")), 10);
        assert_eq!(w.ids(), ["t1:result:1", "t1:result:2"]);
    }

    /// A summary can turn a result into a question, so it gets its chance.
    /// One that never comes must not keep the result from its owner.
    #[test]
    fn a_result_waits_for_its_summary_but_not_for_ever() {
        let mut waiting = at(1, Phase::done("a", "要不要合并？"));
        waiting.summarizing = true;
        let mut w = Window::new("summary");
        w.hold(&waiting, 30);
        w.hold(&at(1, Phase::question("a", "要不要合并？")), 5);
        assert_eq!(w.ids(), ["t1:waiting:1"]);

        let mut w = Window::new("no-summary");
        w.hold(&waiting, 35);
        assert!(w.ids().is_empty());
        w.hold(&waiting, 1);
        assert_eq!(w.ids(), ["t1:result:1"]);
    }

    /// Not being able to tell is not an ending, and a read from before the
    /// turn it names must not bring an old result back.
    #[test]
    fn an_unknown_or_stale_look_changes_nothing() {
        let mut w = Window::new("unknown");
        w.hold(&at(5, Phase::question("q", "问：哪个")), 5);
        let before = std::fs::read(w.dir.join("watch-state.json")).unwrap();
        w.hold(&at(5, Phase::Unknown), 300);
        w.hold(&at(4, Phase::done("old", "旧的")), 300);
        assert_eq!(
            std::fs::read(w.dir.join("watch-state.json")).unwrap(),
            before
        );
        assert_eq!(w.ids(), ["t1:waiting:1"]);
        let tracked = w.log.tracked("sid").unwrap();
        assert_eq!(tracked.text(), "问：哪个");
        assert_eq!(tracked.turn, 1);
        // A turn that cannot be read is the one it was on, not a new one.
        let mut unread = at(5, Phase::question("q", "问：哪个"));
        unread.turn_key = None;
        w.hold(&unread, 10);
        assert_eq!(w.ids().len(), 1);
    }

    /// The window is killed wherever it happens to be. Before the event is
    /// written it must still be told, after that never again, and the next
    /// question must not be taken for it.
    #[test]
    fn a_crash_between_the_two_writes_neither_repeats_nor_loses_an_event() {
        let (a, b) = (at(1, input("ask:a")), at(1, input("ask:b")));
        let mut w = Window::new("crash");
        let state = w.dir.join("watch-state.json");
        w.hold(&a, 3);
        w.restart();
        assert!(w.ids().is_empty());
        let before = std::fs::read(&state).unwrap();
        w.hold(&a, 5);
        assert_eq!(w.ids(), ["t1:waiting:1"]);
        // Killed after the event and before the state.
        std::fs::write(&state, &before).unwrap();
        w.restart();
        w.hold(&a, 5);
        assert_eq!(w.ids(), ["t1:waiting:1"]);
        std::fs::write(&state, &before).unwrap();
        w.restart();
        w.hold(&b, 5);
        assert_eq!(w.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        assert_eq!(w.events()[1].key, "ask:b");
        // Killed after both.
        w.restart();
        w.hold(&b, 5);
        assert_eq!(w.ids().len(), 2);
        // The first write of all, with no state yet to go back to.
        std::fs::remove_file(&state).unwrap();
        w.restart();
        w.hold(&b, 5);
        assert_eq!(w.ids().len(), 2);
    }

    /// A reader keeps one number: an event below it is never read, so a clock
    /// set back, or a restart, must not write one.
    #[test]
    fn seq_only_grows_across_restarts_and_a_clock_set_back() {
        let mut w = Window::new("seq");
        w.hold(&at(1, Phase::done("a", "一")), 10);
        let first = w.events()[0].seq;
        assert!(first >= T0 * 1000);
        w.now -= 5000;
        w.restart();
        w.hold(&at(2, Phase::done("a", "二")), 10);
        let seqs: Vec<u64> = w.events().iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [first, first + 1]);
    }

    /// Upgrading once pushed seven old results. What a task was already doing
    /// stays quiet; whatever it does after that does not.
    #[test]
    fn the_first_start_keeps_quiet_about_what_was_already_so() {
        let mut old = at(1, Phase::done("a", "旧结果"));
        old.since = Some(T0 - 100);
        let mut w = Window::upgraded("cutover", Some(T0));
        w.hold(&at(1, Phase::Unknown), 5);
        w.hold(&old, 20);
        w.restart();
        w.hold(&old, 20);
        assert!(w.ids().is_empty(), "{:?}", w.ids());
        let mut stopped = at(1, Phase::stopped(StoppedBy::Local, ""));
        stopped.since = old.since; // stopping writes nothing to the transcript
        w.hold(&stopped, 10);
        assert_eq!(w.ids(), ["t1:result:1"]);

        // Began after the switch, before the new window's first look.
        let mut fresh = at(1, Phase::question("q", "问：新的"));
        fresh.since = Some(T0 + 1);
        let mut w = Window::upgraded("cutover-new", Some(T0));
        w.hold(&fresh, 10);
        assert_eq!(w.ids(), ["t1:waiting:1"]);
    }

    /// Losing the state must cost at most one missed change. Starting over
    /// would push every old result again.
    #[test]
    fn a_broken_state_file_is_kept_aside_and_rebuilt_from_the_events() {
        let mut w = Window::new("broken");
        w.hold(&at(1, Phase::done("a", "一")), 10);
        w.hold(&at(2, Phase::question("q", "问：二")), 10);
        let state = w.dir.join("watch-state.json");
        std::fs::write(&state, "{\"v\":1,\"se").unwrap();
        w.now += 100;
        let broken_at = w.now;
        w.restart();
        let kept = w.dir.join(format!("watch-state.bad-{broken_at}.json"));
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "{\"v\":1,\"se");
        let tracked = w.log.tracked("sid").unwrap();
        assert_eq!((tracked.turn, tracked.text()), (2, "问：二".to_owned()));
        let mut missed = at(3, Phase::done("c", "三"));
        missed.since = Some(broken_at - 50);
        w.hold(&missed, 10);
        assert_eq!(w.ids().len(), 2, "what is so now is only the baseline");
        w.hold(&at(4, Phase::done("d", "四")), 10);
        assert_eq!(w.ids().last().unwrap(), "t4:result:1");
    }

    /// A failed write must be tried again and not be taken for a told event.
    #[test]
    fn an_event_that_could_not_be_written_is_told_later() {
        let mut w = Window::new("disk");
        let events = w.dir.join("events.jsonl");
        std::fs::create_dir(&events).unwrap();
        let look = Look {
            row: row(),
            obs: at(1, Phase::done("a", "一")),
            failures: Vec::new(),
            alarms: Vec::new(),
            stray: false,
            queued: BTreeMap::new(),
        };
        let failed = (0..10).any(|i| {
            w.log
                .step(std::slice::from_ref(&look), (T0 + i) * 1000)
                .is_err()
        });
        assert!(failed);
        std::fs::remove_dir(&events).unwrap();
        w.now += 20;
        w.hold(&look.obs, 10);
        assert_eq!(w.ids(), ["t1:result:1"]);

        // Written all the same, and only the sync failed.
        let line = std::fs::read(&events).unwrap();
        let mut w = Window::new("disk-sync");
        let events = w.dir.join("events.jsonl");
        std::fs::create_dir(&events).unwrap();
        let failed = (0..10).any(|i| {
            w.log
                .step(std::slice::from_ref(&look), (T0 + i) * 1000)
                .is_err()
        });
        assert!(failed);
        std::fs::remove_dir(&events).unwrap();
        std::fs::write(&events, line).unwrap();
        w.now += 20;
        w.hold(&look.obs, 10);
        assert_eq!(w.ids(), ["t1:result:1"]);
    }

    /// The window restarts with every update, and an alarm stays due for
    /// hours: told again each time, it would be muted. It must not pass for
    /// the task's state either, or its result would look like old news.
    #[test]
    fn an_alarm_is_told_once_across_restarts_and_leaves_the_state_alone() {
        let mut w = Window::new("timer");
        let alarm = |key: &str| Alarm {
            agent: pixtuoid_core::AgentId::from_parts("claude-code", "sid"),
            key: key.into(),
            text: "跑了很久".into(),
        };
        let look = |key: &str| Look {
            row: row(),
            obs: at(1, Phase::Working),
            failures: Vec::new(),
            alarms: vec![alarm(key)],
            stray: false,
            queued: BTreeMap::new(),
        };
        w.log.step(&[look("over:1:1")], T0 * 1000).unwrap();
        // The state is older than the event, as after a crash.
        std::fs::remove_file(w.dir.join("watch-state.json")).unwrap();
        w.log = Log::open(&w.dir, None, T0 + 1).unwrap();
        let state = w.log.tracked(&row().session_id).map(|t| t.phase.clone());
        assert!(!matches!(state, Some(Phase::Stuck { .. })), "{state:?}");
        w.log.step(&[look("over:1:1")], (T0 + 2) * 1000).unwrap();
        let told = || crate::store::read_jsonl::<OfficeEvent>(&w.dir.join("events.jsonl")).unwrap();
        assert_eq!(told().len(), 1, "told again after a restart");
        assert_eq!(
            (told()[0].kind, told()[0].text.as_str()),
            (Kind::Stuck, "跑了很久")
        );
        w.log.step(&[look("over:1:2")], (T0 + 3) * 1000).unwrap();
        assert_eq!(told().len(), 2, "two hours more is news");
    }

    /// Commands may have run twice, and the owner has to know before taking
    /// the result as it is. Our own stop and restart is no crash, and a crash
    /// alone is not worth a message.
    #[test]
    fn a_session_that_came_back_by_itself_says_so_in_its_next_event() {
        let seen = |phase: Phase, process: Process| Observation {
            process: Some(process),
            ..at(1, phase)
        };
        let run = |pid| seen(Phase::Working, Process::At { pid, working: true });
        let done = |pid| {
            let process = Process::At {
                pid,
                working: false,
            };
            seen(Phase::done("a", "改好了"), process)
        };
        let mut w = Window::new("recovered");
        w.hold(&run(10), 5);
        w.hold(&seen(Phase::Unknown, Process::Lost), 13);
        w.restart();
        w.hold(&run(11), 20);
        assert!(w.ids().is_empty(), "coming back is not told by itself");
        assert!(w.log.tracked("sid").unwrap().text().contains("自动恢复"));
        w.hold(&done(11), 10);
        let event = w.events().pop().unwrap();
        assert!(event.text.starts_with("改好了\n"), "{}", event.text);
        assert!(event.text.contains("命令可能重复执行"));
        // The next turn is a clean one.
        w.hold(&at(2, Phase::done("b", "第二轮")), 10);
        assert_eq!(w.events().pop().unwrap().text, "第二轮");

        // Too quick for anyone to see it without a process.
        let mut w = Window::new("recovered-fast");
        w.hold(&run(10), 5);
        w.hold(&done(11), 10);
        assert!(w.events()[0].text.contains("自动恢复"));

        let mut w = Window::new("resumed");
        w.hold(&run(10), 5);
        let mut ours = done(11);
        ours.last_op = w.now;
        w.hold(&ours, 10);
        assert_eq!(w.events()[0].text, "改好了");
    }

    /// However long it was in the state before, each has to hold for itself.
    /// Counted from the first one, a result is told at the moment a turn
    /// pauses, and every passing prompt is a message.
    #[test]
    fn each_state_has_to_hold_for_its_own_time() {
        for (i, (phase, after)) in [
            (input("ask:a"), WAITING_AFTER),
            (stuck("quiet", "5 分钟没动静"), STUCK_AFTER),
            (Phase::done("a", "好"), RESULT_AFTER),
        ]
        .into_iter()
        .enumerate()
        {
            let mut w = Window::new(&format!("own-time-{i}"));
            for before in [Phase::Working, Phase::question("other", "问：别的")] {
                let told = w.ids().len();
                w.hold(&at(1, before), 100);
                let more = w.ids().len() - told;
                w.hold(&at(1, phase.clone()), after);
                assert_eq!(w.ids().len(), told + more, "{phase:?} was told early");
            }
            w.hold(&at(1, phase.clone()), 1);
            assert_eq!(w.events().pop().unwrap().key, phase.told_as().unwrap().1);
        }
    }

    /// A session left waiting ends its process after eight hours, and what
    /// it knows of its own prompt with it. Told again, its owner is woken by
    /// nothing; a question that did come in between must still be told.
    #[test]
    fn a_process_that_ends_while_waiting_is_no_news() {
        let gone = |phase: Phase| Observation {
            asleep: true,
            ..at(1, phase)
        };
        let mut w = Window::new("asleep");
        w.hold(&at(1, input("input:permission prompt:Bash")), 5);
        w.now += 8 * 60 * 60;
        for _ in 0..3 {
            w.hold(&gone(Phase::attention("r", "需要你处理")), 60);
            let tracked = w.log.tracked("sid").unwrap();
            assert_eq!(tracked.text(), "等你确认");
            w.restart();
        }
        assert_eq!(w.ids(), ["t1:waiting:1"]);
        w.hold(&gone(Phase::question("q", "问：换一种做法吗")), 5);
        assert_eq!(w.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        // With a process, the same words are the host's, and news.
        let mut w = Window::new("awake");
        w.hold(&at(1, input("input:permission prompt:Bash")), 5);
        w.hold(&at(1, Phase::attention("r", "需要你处理")), 5);
        assert_eq!(w.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        // So is a wait of a turn that was never told of the one before.
        let mut w = Window::new("asleep-next");
        w.hold(&at(1, input("input:permission prompt:Bash")), 5);
        let next = Observation {
            turn_key: Some("2".into()),
            ..gone(Phase::attention("r", "需要你处理"))
        };
        w.hold(&next, 5);
        assert_eq!(w.ids(), ["t1:waiting:1", "t2:waiting:1"]);
        assert_eq!(w.events()[1].key, "attention:r", "and not turn 1's prompt");
    }

    /// Only the summary can tell that some replies ask something. It is gone
    /// with the figure, and for a moment after a restart. Taken for a result
    /// then, the question is told twice, the second time as done.
    #[test]
    fn a_reply_told_as_a_question_never_becomes_a_result() {
        let mut w = Window::new("summary-gone");
        w.hold(&at(1, Phase::question("a", "要不要合并？")), 5);
        for _ in 0..3 {
            w.hold(&at(1, Phase::done("a", "要不要合并？")), 60);
            assert!(matches!(
                w.log.tracked("sid").unwrap().phase,
                Phase::Waiting { .. }
            ));
            w.restart();
        }
        assert_eq!(w.ids(), ["t1:waiting:1"]);
        w.hold(&at(1, Phase::done("b", "合并好了")), 10);
        w.hold(&at(2, Phase::done("a", "要不要合并？")), 10);
        assert_eq!(w.ids()[1..], ["t1:result:1", "t2:result:1"]);
    }

    /// Each ending asks something else of the owner, and one that reads as
    /// "done" hides work that was cut off.
    #[test]
    fn each_ending_says_what_it_was_and_who_stopped_it() {
        use StoppedBy::{Local, Remote};
        let ends = [
            (Phase::done("a", "好"), "done", None),
            (Phase::stopped(Remote, ""), "stopped", Some("remote")),
            (Phase::stopped(Local, ""), "stopped", Some("local")),
            (Phase::failed("异常"), "failed", None),
        ];
        for (i, (phase, outcome, by)) in ends.into_iter().enumerate() {
            let mut w = Window::new(&format!("end-{i}"));
            w.hold(&at(1, phase), 10);
            let wire = serde_json::to_value(&w.events()[0]).unwrap();
            assert_eq!(wire["kind"], "result");
            assert_eq!(wire["outcome"], outcome);
            assert_eq!(wire["by"], Value::from(by));
        }
    }

    /// Hermes and the watcher read these fields by name. One missing sends
    /// the owner's answer to another task, or to none.
    #[test]
    fn every_event_names_the_dispatch_and_turn_it_came_from() {
        let ask = Ask {
            id: "ask-1".into(),
            questions: vec![],
        };
        let mut w = Window::new("wire");
        w.hold(
            &at(
                1,
                Phase::Waiting {
                    key: "ask:ask-1".into(),
                    wait: WaitKind::Prompt,
                    text: "用哪种颜色？".into(),
                    ask: Some(ask.clone()),
                },
            ),
            5,
        );
        w.hold(&at(1, stuck("failing", "连续失败 3 次")), 15);
        w.hold(&at(1, Phase::done("a", "好")), 10);
        let text = std::fs::read_to_string(w.dir.join("events.jsonl")).unwrap();
        let wire: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let kinds: Vec<&str> = wire.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["waiting", "stuck", "result"]);
        for e in &wire {
            assert_eq!(e["v"], 2);
            assert!(e["seq"].as_u64().unwrap() >= T0 * 1000);
            assert!(e["at"].as_u64().unwrap() >= T0);
            assert_eq!((&e["session_id"], &e["ref"]), (&"sid".into(), &17.into()));
            assert_eq!(
                (&e["host"], &e["role"]),
                (&"claude".into(), &"backend".into())
            );
            assert_eq!((&e["dir"], &e["task"]), (&"/abs".into(), &"写接口".into()));
            assert_eq!(e["turn"], 1);
            assert!(!e["text"].as_str().unwrap().is_empty());
            assert_eq!(e["outcome"].is_null(), e["kind"] != "result");
        }
        assert_eq!(wire[0]["ask"], serde_json::to_value(ask).unwrap());
    }

    /// Two sessions at once, one of them off the ledger by the next step: the
    /// other's memory must not go with it.
    #[test]
    fn tasks_are_told_apart_and_one_gone_takes_only_its_own_memory() {
        let dir = scratch("events-two");
        let mut log = Log::open(&dir, None, T0).unwrap();
        let look = |sid: &str| Look {
            row: LedgerRow {
                session_id: sid.into(),
                ..row()
            },
            obs: at(1, Phase::done("same", "好")),
            failures: Vec::new(),
            alarms: Vec::new(),
            stray: false,
            queued: BTreeMap::new(),
        };
        for i in 0..10 {
            log.step(&[look("a"), look("b")], (T0 + i) * 1000).unwrap();
        }
        for i in 10..20 {
            log.step(&[look("b")], (T0 + i) * 1000).unwrap();
        }
        let events: Vec<OfficeEvent> = crate::store::read_jsonl(&dir.join("events.jsonl")).unwrap();
        let ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["a:t1:result:1", "b:t1:result:1"]);
        assert!(events[0].seq < events[1].seq);
        assert!(log.tracked("a").is_none() && log.tracked("b").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn failed(code: &str, retry: &str) -> Failure {
        Failure {
            op_id: "op-1".into(),
            queued: true,
            receipt: Some(serde_json::json!({
                "ok": false, "code": code, "retry": retry, "error": "后来有了新消息",
                "sent": false,
            })),
            at: T0,
        }
    }

    /// Its sender was told "queued" and has gone. Not telling them leaves them
    /// sure it arrived; telling them twice reads as two lost messages. The
    /// text is deleted with the queue entry, so it has to be remembered, or
    /// they cannot even see what to send again.
    #[test]
    fn a_queued_message_that_failed_is_told_once_with_its_text() {
        let mut w = Window::new("queue");
        let unknown = at(1, Phase::Unknown);
        let body = format!("选蓝色{}", "😀".repeat(4000));
        let waiting = BTreeMap::from([("op-1".to_owned(), Some(body))]);
        w.look_with(&unknown, Vec::new(), waiting);
        assert!(w.log.has_text("op-1"));
        // Sent by a process that outlived this window.
        w.restart();
        let gone = BTreeMap::from([("op-1".to_owned(), None)]);
        w.look_with(&unknown, Vec::new(), gone);
        let state = w.dir.join("watch-state.json");
        let before = std::fs::read(&state).unwrap();
        let failure = failed("stale", "new_op");
        w.look_with(&unknown, vec![failure.clone()], BTreeMap::new());
        let told = w.events();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].id, "sid:queue:op-1");
        assert_eq!(
            (told[0].kind, told[0].key.as_str()),
            (Kind::Stuck, "queue:op-1")
        );
        let order = ["没有送到", "后来有了新消息", "下一步", "原文：选蓝色"];
        let places: Vec<usize> = order
            .iter()
            .map(|part| told[0].text.find(part).expect(part))
            .collect();
        assert!(places.is_sorted(), "{}", told[0].text);
        let n = units(&told[0].text);
        assert!((TEXT_UNITS - 2..=TEXT_UNITS).contains(&n), "{n}");
        // Killed before the state was written, then restarted twice more.
        std::fs::write(&state, before).unwrap();
        for _ in 0..3 {
            w.restart();
            w.look_with(&unknown, vec![failure.clone()], BTreeMap::new());
        }
        assert_eq!(w.events().len(), 1);
        // Both are kept for 30 days, so past that nothing says it was told.
        std::fs::remove_file(w.dir.join("events.jsonl")).unwrap();
        w.now += 30 * 24 * 60 * 60;
        w.restart();
        w.look_with(&unknown, vec![failure], BTreeMap::new());
        assert!(w.events().is_empty());
        let saved = std::fs::read_to_string(&state).unwrap();
        assert!(
            !saved.contains("选蓝色"),
            "it is kept no longer than needed"
        );
    }

    /// "Not sent" invites sending it again. Said of one that may have arrived,
    /// the agent gets it twice. And a failed message says nothing about what
    /// the session is doing: its question is still there to answer.
    #[test]
    fn a_failure_says_if_it_may_have_arrived_and_leaves_the_question_alone() {
        let mut w = Window::new("failure");
        let question = at(1, Phase::question("q", "问：红还是蓝"));
        w.hold(&question, 5);
        let cut_off = Failure {
            receipt: None,
            ..failed("", "")
        };
        let risky = Failure {
            op_id: "op-2".into(),
            ..failed("resumes_agents", "new_op")
        };
        let mut say = Failure {
            op_id: "op-3".into(),
            queued: false,
            ..failed("wake_failed", "check")
        };
        say.receipt.as_mut().unwrap()["sent"] = Value::Null;
        w.look_with(&question, vec![cut_off, risky, say], BTreeMap::new());
        let texts: Vec<String> = w.events()[1..].iter().map(|e| e.text.clone()).collect();
        assert!(
            texts[0].starts_with("不确定排队的消息有没有送到"),
            "{}",
            texts[0]
        );
        assert!(texts[0].contains("不要直接重发"));
        assert!(texts[1].contains("没有送到") && texts[1].contains("子代理会先恢复"));
        assert!(texts[2].starts_with("续聊失败，不确定"), "{}", texts[2]);
        w.restart();
        w.hold(&question, 40);
        assert_eq!(w.events().len(), 4);
        assert_eq!(w.log.tracked("sid").unwrap().text(), "问：红还是蓝");
        let english = crate::i18n::with(crate::i18n::Lang::En, || {
            failed("stale", "new_op").text(Some("blue"))
        });
        assert!(english.starts_with("The queued message was not sent"));
        assert!(english.ends_with("Message: blue"));
    }

    /// Whether it was sent and whether to try again are two answers. Taken for
    /// one another, the first line says "may have been sent" above a reason
    /// that says it was not, and its owner believes neither; or it invites
    /// sending twice what did arrive.
    #[test]
    fn a_failure_goes_only_by_what_its_receipt_says_was_sent() {
        let (unsent, unsure) = ("没有送到", "不确定");
        let (again, look) = ("可以重新发送", "先看会话现在的状态，不要直接重发");
        let no = Some(Value::Bool(false));
        let cases = [
            ("busy", "new_op", no.clone(), unsent, again),
            // Seen of a stop that did nothing: not sent, but look first.
            ("stop_timeout", "check", no.clone(), unsent, look),
            ("identity", "never", no.clone(), unsent, look),
            (
                "stale",
                "new_op",
                no.clone(),
                unsent,
                "现在的状态和最新消息",
            ),
            ("resumes_agents", "new_op", no, unsent, "接受这个风险"),
            ("wake_failed", "check", Some(Value::Null), unsure, look),
            ("copy_running", "check", Some(Value::Null), unsure, look),
            // Whatever else it says, it does not say that it was not sent.
            ("busy", "new_op", Some(Value::Null), unsure, look),
            ("stale", "new_op", None, unsure, look),
            ("resumes_agents", "new_op", None, unsure, look),
            ("busy", "new_op", Some("false".into()), unsure, look),
            ("busy", "new_op", Some(0.into()), unsure, look),
        ];
        for (code, retry, sent, first, next) in cases {
            for queued in [true, false] {
                let mut failure = Failure {
                    queued,
                    ..failed(code, retry)
                };
                let receipt = failure.receipt.as_mut().unwrap();
                receipt["error"] = "原因写在这里".into();
                match &sent {
                    Some(sent) => receipt["sent"] = sent.clone(),
                    None => drop(receipt.as_object_mut().unwrap().remove("sent")),
                }
                let text = failure.text(Some("选蓝色"));
                let what = format!("{code} {retry} {sent:?} {queued}: {text}");
                let line = text.lines().next().unwrap();
                // "有没有送到" holds "没有送到", so neither word alone tells.
                assert_eq!(line.ends_with("有没有送到"), first == unsure, "{what}");
                assert_eq!(text.contains(unsure), first == unsure, "{what}");
                assert_eq!(text.contains("有没有送到"), first == unsure, "{what}");
                assert!(line.ends_with(unsent), "{what}");
                assert_eq!(text.contains("重新发送"), next != look, "{what}");
                assert!(text.contains(next), "{what}");
                // Words from before the field could contradict the line.
                assert_eq!(text.contains("原因写在这里"), sent.is_some(), "{what}");
                assert!(text.ends_with("原文：选蓝色"), "{what}");
            }
        }
        // Begun and cut off: there is no receipt to go by.
        let cut_off = Failure {
            receipt: None,
            ..failed("", "")
        };
        let text = cut_off.text(Some("选蓝色"));
        assert!(text.starts_with(unsure) && text.contains(look), "{text}");
        crate::i18n::with(crate::i18n::Lang::En, || {
            let text = failed("stop_timeout", "check").text(None);
            assert!(text.starts_with("The queued message was not sent"));
            assert!(text.contains("do not just send it again"), "{text}");
        });
    }

    /// A message can be stale for being overtaken, or for waiting a month. Told
    /// to read a newer message there is not, its owner looks for one in vain.
    #[test]
    fn what_to_do_about_a_stale_message_fits_both_reasons() {
        for why in [
            "没有送到：排队之后有了新消息或新问题。看过再决定要不要重发",
            "没有送到：这条消息已经排队超过 30 天，不再发给 DSH。看过再决定要不要重发",
        ] {
            let mut failure = failed("stale", "new_op");
            failure.receipt.as_mut().unwrap()["error"] = why.into();
            let text = failure.text(Some("选蓝色"));
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(
                lines,
                [
                    "排队的消息没有送到",
                    why,
                    "下一步：先看会话现在的状态和最新消息，再决定要不要重新发送。",
                    "原文：选蓝色",
                ]
            );
            // The same step for both, so it names neither reason.
            assert!(!lines[2].contains("新问题") && !lines[2].contains("30 天"));
        }
        crate::i18n::with(crate::i18n::Lang::En, || {
            let text = failed("stale", "new_op").text(None);
            assert!(text.contains("look at the session and its latest messages"));
            assert!(!text.contains("newer"), "{text}");
        });
    }

    /// A reply can be megabytes. Kept whole it was copied and written out
    /// every second for as long as the task was there. What tells two apart is
    /// still all of it: these differ only in what is cut.
    #[test]
    fn a_huge_reply_is_kept_short_and_still_told_from_another() {
        let mut w = Window::new("huge");
        let reply = |mark: &str| {
            format!(
                "开头{}{mark}{}结论",
                "长".repeat(400_000),
                "长".repeat(400_000)
            )
        };
        let [a, b] = ["甲", "乙"].map(|m| reply(m));
        let key = |text: &str| crate::claude_state::Text::new(text).key;
        w.hold(&at(1, Phase::done(&key(&a), &a)), 10);
        w.hold(&at(1, Phase::done(&key(&b), &b)), 10);
        w.hold(&at(1, Phase::question(&key(&a), &a)), 10);
        w.hold(&at(1, Phase::attention(&key(&b), &b)), 10);
        let told = w.events();
        assert_eq!(told.len(), 4, "each is another one");
        assert!(told.iter().all(|e| units(&e.text) <= TEXT_UNITS));
        assert!(told[0].text.starts_with('…') && told[0].text.ends_with("结论"));
        assert!(told[2].text.starts_with("开头") && told[2].text.ends_with('…'));
        for phase in [
            Phase::done("k", &a),
            Phase::question("k", &a),
            Phase::attention("k", &a),
            Phase::stopped(StoppedBy::Local, &a),
            Phase::failed(&a),
        ] {
            assert!(units(phase.text()) <= TEXT_UNITS, "{:?}", phase.told_as());
        }
        let state = w.dir.join("watch-state.json");
        assert!(std::fs::metadata(&state).unwrap().len() < 20_000);
        // Nothing new: it is not even put together again.
        let wrote = w.log.wrote;
        w.hold(&at(1, Phase::attention(&key(&b), &b)), 60);
        assert_eq!(w.log.wrote, wrote);
        // A write that failed is still tried again, with nothing new since.
        let tmp = w.dir.join("watch-state.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        let look = Look {
            row: row(),
            obs: at(2, Phase::Working),
            failures: Vec::new(),
            alarms: Vec::new(),
            stray: false,
            queued: BTreeMap::new(),
        };
        assert!(
            w.log
                .step(std::slice::from_ref(&look), w.now * 1000)
                .is_err()
        );
        assert!(
            w.log
                .step(std::slice::from_ref(&look), w.now * 1000)
                .is_err()
        );
        std::fs::remove_dir(&tmp).unwrap();
        w.log
            .step(std::slice::from_ref(&look), w.now * 1000)
            .unwrap();
        w.restart();
        assert_eq!(w.log.tracked("sid").unwrap().turn, 2);
    }

    /// A long report ends with what it came to, a question starts with what
    /// it asks: cutting the wrong end pushes a message that says nothing.
    #[test]
    fn long_text_is_cut_where_it_matters_least_and_never_inside_a_character() {
        for (phase, start, end) in [
            (Phase::done("a", ""), "…", "结论"),
            (Phase::question("a", ""), "开头", "…"),
        ] {
            let mut t = Tracked {
                phase,
                ..Tracked::default()
            };
            let long = format!("开头{}结论", "😀".repeat(3000));
            match &mut t.phase {
                Phase::Finished { text, .. } | Phase::Waiting { text, .. } => *text = long,
                other => panic!("{other:?}"),
            }
            for recovered in [false, true] {
                t.recovered = recovered;
                let text = t.text();
                assert!(units(&text) <= TEXT_UNITS, "{}", units(&text));
                let body = text.split("\n\n").next().unwrap();
                assert!(body.starts_with(start) && body.ends_with(end));
            }
        }
    }
}
