//! The office as one JSON file in the state directory, for the remote bridge
//! (`remote/bridge.mjs`) to carry to the web page. Written only when what it
//! says changes, so the bridge uploads news, not the panel's ticking clock.
//!
//! [`Office`] keeps it, off the window's thread: it asks `claude` about its
//! sessions, reads what the hosts recorded, tells what is new
//! ([`crate::events`]) and has queued messages sent. The window only leaves
//! what it sees there and takes the latest answer back.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pixtuoid_core::{ActivityState, AgentId, AgentSlot, SceneState};
use serde::Serialize;
use serde_json::Value;

use crate::claude_cli::{self, Field, Session, Transcripts};
use crate::claude_state::{self, Known, Takes, Text, Turn, Wait};
use crate::control::{self, BlockedBy, Code, CursorEnd, Other};
use crate::events::{Failure, Log, Look, Observation, Phase, Process, Tracked};
use crate::panel::{self, Group};
use crate::store::{
    Action, Ask, LedgerRow, OpKind, OpPhase, OpRow, OpRun, OpState, Outcome, RunState, SessionOps,
    StoppedBy, Store, Task, TaskGroup, WaitKind,
};
use crate::tasks::extract::{KEEP_REPLY, Tail, TodoState, Transcript};
use crate::tasks::{Stuck, TaskView, TaskViews, stuck_at_work};
use crate::timer::Alarm;

/// How often the snapshot is rewritten when nothing changed; the bridge takes
/// a file older than three of these for an office that is not running.
pub const HEARTBEAT: Duration = Duration::from_secs(30);

/// How often `claude` is asked: more while a task or a wait depends on it.
const POLL_OFTEN: Duration = Duration::from_secs(10);
const POLL_SELDOM: Duration = Duration::from_secs(60);
const POLL_TIMEOUT: Duration = Duration::from_secs(5);
/// An answer older than this changes nothing any more.
const POLL_STALE: Duration = Duration::from_secs(30);

const TICK: Duration = Duration::from_secs(1);
/// The window looks every second. One that has not for this long is stuck or
/// gone, and its snapshot must not be kept looking alive.
const WINDOW_GONE: Duration = Duration::from_secs(15);

/// The most archived tasks a snapshot lists.
const ARCHIVED_MAX: usize = 50;
/// How often an archived conversation is checked for having gone on.
const ARCHIVED_EVERY: Duration = Duration::from_secs(60);
/// How long one is still followed after it was archived: ending a task stops
/// it first, and an answer about that can take a while to come.
const ARCHIVED_AFTER: u64 = 60;

/// How long a delivery is expected to take. Past it only the waiting is said
/// to be over: stopping it could cut off a stop or a wake part way.
const DELIVER_WAIT: Duration = Duration::from_secs(120);
/// How often a message is tried again: one that looks ready, and one whose
/// session looks the same as when it last had to wait.
const DELIVER_READY: Duration = Duration::from_secs(10);
const DELIVER_AGAIN: Duration = Duration::from_secs(60);

// ── what the window sees ─────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Agent {
    /// The host's own session id: what `--resume` and the transcript take.
    pub session_id: String,
    /// Set on a subagent: its parent's session id, so the page can file it
    /// under the session that dispatched it instead of offering it a chat.
    pub parent: Option<String>,
    pub source: String,
    pub label: String,
    pub cwd: String,
    pub group: TaskGroup,
    /// The panel's chip, its clock cut off: the page counts from `since`.
    pub status: String,
    /// When the current state began, in unix seconds.
    pub since: u64,
    pub role: Option<&'static str>,
    pub line: Option<String>,
    pub outcome: Option<String>,
    pub todos: Vec<Todo>,
    /// Its task's number, when it was dispatched and has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Todo {
    pub state: &'static str,
    pub text: String,
}

/// How many of each were left out.
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Truncated {
    pub agents: usize,
    pub ended: usize,
    pub archived: usize,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Snapshot {
    pub agents: Vec<Agent>,
    pub tasks: Vec<Task>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncated>,
}

/// What the hooks last said a session is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Hook {
    Idle,
    Running,
    Waiting(Option<String>),
}

/// What the window knows about one top-level session and no file says.
#[derive(Debug, Clone)]
struct Fact {
    hook: Hook,
    hook_at: SystemTime,
    stuck: Option<Stuck>,
    group: TaskGroup,
    claude: bool,
    /// The reply its summary calls a question, on one line.
    asks: Option<String>,
    summarizing: bool,
    alarms: Vec<Alarm>,
    /// What its alarms are told of it by when it is not on the ledger: only
    /// a session in a role, as that is a task.
    stray: Option<LedgerRow>,
}

/// What the window saw at one moment.
#[derive(Debug, Clone)]
pub struct Seen {
    at: Instant,
    agents: Vec<Agent>,
    facts: HashMap<String, Fact>,
    waiting: bool,
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn unix_ms(t: SystemTime) -> u64 {
    let ms = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

fn task_group(g: Group) -> TaskGroup {
    match g {
        Group::Waiting => TaskGroup::Waiting,
        Group::Stuck => TaskGroup::Stuck,
        Group::Done => TaskGroup::Done,
        Group::Working => TaskGroup::Working,
        Group::Idle => TaskGroup::Idle,
    }
}

/// `status` without the time at its end (`5s`, `12m`, `1h09m`, `3h`): the
/// page counts for itself, and a changing clock is not a changed office.
fn strip_clock(status: &str) -> String {
    let status = status.trim_end();
    match status.rsplit_once(' ') {
        Some((head, tail)) if clock_token(tail) => head.to_owned(),
        _ => status.to_owned(),
    }
}

fn clock_token(s: &str) -> bool {
    let count = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match s.split_once('h') {
        Some((h, "")) => count(h),
        Some((h, m)) => count(h) && m.strip_suffix('m').is_some_and(count),
        None => s.strip_suffix(['s', 'm']).is_some_and(count),
    }
}

/// What the window leaves for [`Office`]. `raw` is the scene as the hooks have
/// it, `scene` the same as the panel lists it.
pub fn seen(
    raw: &SceneState,
    scene: &SceneState,
    views: &TaskViews,
    read: &HashMap<AgentId, SystemTime>,
    alarms: &[Alarm],
    now: SystemTime,
) -> Seen {
    let mut facts = HashMap::new();
    for slot in raw.agents.values() {
        // A subagent can carry its parent's session id.
        if slot.parent_id.is_none() && slot.exiting_at.is_none() {
            let live = scene.agents.get(&slot.agent_id).unwrap_or(slot);
            let mut fact = fact(slot, live, views.get(&slot.agent_id), now);
            let of = |a: &&Alarm| a.agent == slot.agent_id;
            fact.alarms = alarms.iter().filter(of).cloned().collect();
            let view = views.get(&slot.agent_id);
            fact.stray = view.and_then(|v| v.role).map(|role| {
                let host = if fact.claude { "claude" } else { &slot.source };
                let dir = slot.cwd.display().to_string();
                let task = view.and_then(|v| v.line.as_deref()).unwrap_or_default();
                LedgerRow::new(&slot.session_id, host, role.post().id, &dir, task)
            });
            facts.insert(slot.session_id.to_string(), fact);
        }
    }
    let agents = agents(scene, views, read, now);
    Seen {
        at: Instant::now(),
        waiting: agents.iter().any(|a| a.group == TaskGroup::Waiting),
        agents,
        facts,
    }
}

fn fact(raw: &AgentSlot, live: &AgentSlot, view: Option<&TaskView>, now: SystemTime) -> Fact {
    Fact {
        hook: match &raw.state {
            ActivityState::Idle => Hook::Idle,
            ActivityState::Running { .. } => Hook::Running,
            ActivityState::RequiresAction { reason } => {
                Hook::Waiting(reason.as_deref().map(str::to_owned))
            }
        },
        hook_at: raw.last_event_at.max(raw.state_started_at),
        stuck: stuck_at_work(live, view),
        group: task_group(Group::of(live, view, now, false)),
        claude: &*raw.source == crate::pipeline::CC_SOURCE,
        asks: view
            .filter(|v| v.summary_asks())
            .and_then(|v| v.reply.clone()),
        summarizing: view.is_some_and(|v| v.summarizing),
        alarms: Vec::new(),
        stray: None,
    }
}

/// A task not on the ledger, as one opened on the Mac is not: the page shows
/// it but may not act on it, and its push has no number to answer by.
fn stray(row: &LedgerRow, alarms: &[Alarm]) -> Look {
    let note = crate::i18n::t(
        "这个任务没有编号，手机上只能看，要处理请回 Mac",
        "This task has no number: you can only look at it from here. Go back to the Mac to act on it",
    );
    let alarms = alarms.iter().map(|a| Alarm {
        text: format!("{}\n{note}", a.text),
        ..a.clone()
    });
    Look {
        row: row.clone(),
        obs: Observation::default(),
        failures: Vec::new(),
        alarms: alarms.collect(),
        stray: true,
        queued: BTreeMap::new(),
    }
}

fn agents(
    scene: &SceneState,
    views: &TaskViews,
    seen: &HashMap<AgentId, SystemTime>,
    now: SystemTime,
) -> Vec<Agent> {
    let mut agents: Vec<Agent> = scene
        .agents
        .values()
        .map(|slot| {
            let view = views.get(&slot.agent_id);
            let read = panel::read_since_idle(slot, seen);
            let (status, _) = panel::status(slot, view, read, now);
            let group = Group::of(slot, view, now, read);
            Agent {
                session_id: slot.session_id.to_string(),
                parent: slot
                    .parent_id
                    .and_then(|p| scene.agents.get(&p))
                    .map(|p| p.session_id.to_string()),
                source: slot.source.to_string(),
                label: slot.label.text().to_string(),
                cwd: slot.cwd.display().to_string(),
                group: task_group(group),
                status: strip_clock(&status),
                since: unix(slot.state_started_at),
                role: view.and_then(|v| v.role).map(|r| r.post().id),
                line: view.and_then(|v| v.line.clone()),
                outcome: view.and_then(|v| v.outcome.clone()),
                todos: view
                    .map(|v| {
                        v.todos
                            .iter()
                            .map(|(s, text)| Todo {
                                state: match s {
                                    TodoState::Pending => "pending",
                                    TodoState::Doing => "doing",
                                    TodoState::Done => "done",
                                },
                                text: text.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                task_ref: None,
                background: view.is_some_and(|v| v.background),
                ask: view
                    .filter(|_| group == Group::Waiting)
                    .and_then(|v| v.ask.clone()),
            }
        })
        .collect();
    // A stable order, so an unchanged office writes the same bytes.
    agents.sort_by(|a, b| a.session_id.cmp(&b.session_id).then(a.label.cmp(&b.label)));
    agents
}

// ── what `claude` says, put into the scene ───────────────────────────────

/// What one session is drawn as.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pose {
    /// Waiting on a prompt, for this.
    Prompt(String),
    /// Its turn ended on a question to you.
    Asks,
    /// Waiting on nothing, at work or not.
    Working,
    Resting,
}

/// What `claude` said, as the window draws it.
#[derive(Debug, Default, PartialEq)]
pub struct Calibration {
    /// When it was asked: whatever a hook said later is newer.
    at: Option<SystemTime>,
    /// With when each last wrote anything.
    poses: HashMap<String, (Pose, Option<SystemTime>)>,
}

/// `scene` with each Claude session waiting on you, or not, as `claude` says.
/// The hooks say when a wait starts but not always when it ends, and after a
/// restart they have not said anything.
pub fn calibrate(scene: &Arc<SceneState>, cal: &Calibration, now: SystemTime) -> Arc<SceneState> {
    let Some(at) = cal.at.filter(|at| fresh(*at, now)) else {
        return Arc::clone(scene);
    };
    let mut changed: Vec<(AgentId, ActivityState, SystemTime)> = Vec::new();
    for slot in scene.agents.values() {
        if &*slot.source != crate::pipeline::CC_SOURCE
            || slot.parent_id.is_some()
            || slot.exiting_at.is_some()
            || at <= slot.last_event_at.max(slot.state_started_at)
        {
            continue;
        }
        let Some((pose, wrote)) = cal.poses.get(&*slot.session_id) else {
            continue;
        };
        let waits = matches!(slot.state, ActivityState::RequiresAction { .. });
        let state = match pose {
            // Its subagent's prompt is its own too, and already counted.
            Pose::Prompt(_) if waits || child_waits(scene, slot.agent_id) => continue,
            Pose::Prompt(reason) => ActivityState::RequiresAction {
                reason: Some(reason.as_str().into()),
            },
            Pose::Asks if slot.state != ActivityState::Idle => ActivityState::Idle,
            Pose::Resting if waits => ActivityState::Idle,
            Pose::Working if waits => ActivityState::Running { item: None },
            Pose::Asks | Pose::Resting | Pose::Working => continue,
        };
        // It wrote nothing while it waited, so that is when the wait began.
        let since = match pose {
            Pose::Working => slot.state_started_at,
            _ => wrote.unwrap_or(slot.state_started_at),
        };
        changed.push((slot.agent_id, state, since));
    }
    if changed.is_empty() {
        return Arc::clone(scene);
    }
    let mut drawn = (**scene).clone();
    for (id, state, since) in changed {
        if let Some(slot) = drawn.agents.get_mut(&id) {
            (slot.state, slot.state_started_at) = (state, since);
        }
    }
    Arc::new(drawn)
}

fn child_waits(scene: &SceneState, parent: AgentId) -> bool {
    scene.agents.values().any(|s| {
        s.parent_id == Some(parent) && matches!(s.state, ActivityState::RequiresAction { .. })
    })
}

fn fresh(at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(at).map_or(true, |age| age <= POLL_STALE)
}

fn pose(phase: &claude_state::Phase, session: &Session, turn: &Turn) -> Option<Pose> {
    Some(match phase {
        claude_state::Phase::Unknown => return None,
        claude_state::Phase::Waiting(Wait::Input) => {
            Pose::Prompt(match (&turn.ask, &session.waiting_for) {
                (Some(ask), _) if !ask.questions.is_empty() => ask.questions[0].question.clone(),
                (_, Field::Is(what)) if what.contains("permission") => "permission".into(),
                // The panel words these two reasons itself.
                _ => "waiting for your input".into(),
            })
        }
        claude_state::Phase::Waiting(Wait::Attention(text)) => Pose::Prompt(crate::tr!(
            "需要你处理：{}",
            "Needs you: {}",
            crate::text::one_line(&text.text)
        )),
        claude_state::Phase::Waiting(Wait::Question(_)) => Pose::Asks,
        claude_state::Phase::Working => Pose::Working,
        claude_state::Phase::TurnDone
        | claude_state::Phase::Stopped
        | claude_state::Phase::Crashed => Pose::Resting,
    })
}

// ── each host's session, as one look ─────────────────────────────────────

/// Whether a message could be sent to a session now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Free {
    Yes,
    /// Not yet: it can be queued.
    Later,
    /// Nor queued: it is not known whether there is a session.
    No,
}

/// One session as its host has it now.
#[derive(Debug, Clone, PartialEq)]
struct Live {
    obs: Observation,
    run: RunState,
    background: bool,
    free: Free,
    stoppable: bool,
    /// Waiting with its process gone. A message stops it first, as a redirect
    /// does, so both are offered.
    asleep: bool,
    /// Whether a stop could go on to a redirect. With no process to ask, a
    /// command may still be at work that the stop would leave behind.
    redirectable: bool,
    /// It is in no state that will ever be told, so there is nothing to wait
    /// for before it is sent a message.
    silent: bool,
    /// The fingerprint of its last reply, all of it, or empty when there is
    /// none. `None` where its delivery could not check one.
    reply: Option<String>,
    /// Whether ending it can be offered: never for one open on the Mac.
    closable: bool,
    /// At work, which holds up the sessions related to it.
    busy: bool,
}

impl Live {
    fn unknown() -> Self {
        Self {
            obs: Observation::default(),
            run: RunState::Unknown,
            background: false,
            free: Free::No,
            stoppable: false,
            asleep: false,
            redirectable: false,
            silent: false,
            reply: None,
            closable: false,
            busy: false,
        }
    }
}

/// Everything a Claude session is judged from.
struct ClaudeLook<'a> {
    session: &'a Session,
    turn: &'a Turn,
    phase: claude_state::Phase,
    polled: SystemTime,
    fact: Option<&'a Fact>,
    ops: &'a SessionOps,
    /// The session's own rows.
    rows: &'a [&'a OpRow],
}

/// What made a session `stopped`.
#[derive(Debug, PartialEq, Eq)]
enum StopCause<'a> {
    Remote,
    Local,
    /// A `say`, to wake it again with the message, which then failed. It was
    /// like this before.
    Say(&'a crate::store::StopSnapshot),
}

fn stop_cause<'a>(look: &ClaudeLook<'a>) -> StopCause<'a> {
    let last = look
        .rows
        .iter()
        .rev()
        .find_map(|r| Some((*r, r.before.as_ref()?)));
    let Some((begin, before)) = last.filter(|_| look.ops.before_stop.is_some()) else {
        return StopCause::Local;
    };
    let (_, over) = span(look.rows, look.ops, &begin.op_id);
    let spoke = look
        .turn
        .turn_key
        .as_deref()
        .and_then(|k| k.parse::<u64>().ok());
    if spoke.is_some_and(|ms| ms / 1000 > over) {
        // Someone took it up again since, and it was stopped after that.
        return StopCause::Local;
    }
    match begin.kind {
        OpKind::Say => StopCause::Say(before),
        _ => StopCause::Remote,
    }
}

/// When an operation began and was over. One cut off part way may have gone
/// on for a while after its last word.
fn span(rows: &[&OpRow], ops: &SessionOps, op_id: &str) -> (u64, u64) {
    let times = || rows.iter().filter(|r| r.op_id == op_id).map(|r| r.at);
    let grace = if ops.unfinished.iter().any(|id| id == op_id) {
        60
    } else {
        0
    };
    (
        times().min().unwrap_or(0),
        times().max().unwrap_or(0) + grace,
    )
}

fn last_op(rows: &[&OpRow]) -> u64 {
    rows.iter()
        .filter(|r| r.phase != OpPhase::Queued)
        .map(|r| r.at)
        .max()
        .unwrap_or(0)
}

fn is(field: &Field<String>, value: &str) -> bool {
    matches!(field, Field::Is(v) if v == value)
}

/// All of its last reply, as the delivery compares it.
fn reply_key(turn: &Turn) -> String {
    turn.reply.as_ref().map_or(String::new(), |r| r.key.clone())
}

fn attention(text: &claude_state::Text) -> Phase {
    let needs = crate::i18n::t("需要你处理", "Needs you");
    Phase::attention(&text.key, &format!("{needs}\n{}", text.text))
}

fn working(fact: Option<&Fact>) -> Phase {
    match fact.and_then(|f| f.stuck) {
        Some(stuck) => Phase::Stuck {
            key: match stuck {
                Stuck::Failing(_) => "failing",
                Stuck::Quiet(_) => "quiet",
            }
            .into(),
            text: stuck.describe(),
        },
        None => Phase::Working,
    }
}

/// A turn that ended on `reply`, unless its summary calls that a question.
fn finished(key: &str, reply: &str, fact: Option<&Fact>) -> Phase {
    // The window's copy may be of the reply before this one, which this one
    // can end like. It has the whole of any but a long one.
    let same = |said: &str| {
        let line = crate::text::one_line(reply);
        line == said || (said.chars().count() == KEEP_REPLY && line.ends_with(said))
    };
    if fact.and_then(|f| f.asks.as_deref()).is_some_and(same) {
        Phase::question(key, reply)
    } else {
        Phase::done(key, reply)
    }
}

fn claude_live(look: &ClaudeLook) -> Live {
    let ClaudeLook {
        session,
        turn,
        fact,
        ..
    } = *look;
    let background_kind = session.kind == "background";
    let wrote = turn.last_write.map(|ms| ms / 1000);
    let reply = turn.reply.as_ref();
    let said = reply.map_or("", |r| r.text.as_str());
    let hook_newer = |f: &&Fact| f.hook_at > look.polled;
    let contradicted = fact.filter(hook_newer).is_some_and(|f| {
        let cli_waits = look.phase == claude_state::Phase::Waiting(Wait::Input);
        cli_waits != matches!(f.hook, Hook::Waiting(_))
            // A prompt, unlike the rest, is nowhere but in the hook.
            && (cli_waits || !matches!(look.phase, claude_state::Phase::Waiting(_)))
    });
    let mut since = wrote;
    let last_op = last_op(look.rows);
    let phase = match &look.phase {
        _ if contradicted => Phase::Unknown,
        claude_state::Phase::Unknown => Phase::Unknown,
        claude_state::Phase::Working => {
            since = turn
                .turn_key
                .as_deref()
                .and_then(|k| k.parse::<u64>().ok())
                .map(|ms| ms / 1000);
            working(fact)
        }
        claude_state::Phase::Waiting(Wait::Input) => input(session, turn),
        claude_state::Phase::Waiting(Wait::Question(q)) => Phase::question(&q.key, &q.text),
        claude_state::Phase::Waiting(Wait::Attention(text)) => attention(text),
        claude_state::Phase::TurnDone => match reply {
            Some(reply) => finished(&reply.key, &reply.text, fact),
            None if turn.ended == Known::Yes && turn.turn_key.is_some() => Phase::done("", ""),
            None => Phase::Unknown,
        },
        claude_state::Phase::Crashed => Phase::failed(&crate::tr!(
            "进程异常退出，没有自动恢复。\n{}",
            "Its process crashed and did not come back.\n{}",
            said
        )),
        claude_state::Phase::Stopped => match stop_cause(look) {
            StopCause::Remote => {
                since = since.max(Some(last_op));
                Phase::stopped(StoppedBy::Remote, said)
            }
            StopCause::Local => Phase::stopped(StoppedBy::Local, said),
            StopCause::Say(before) => match (&turn.question, reply) {
                (Some(q), _) if turn.ended == Known::Yes => Phase::question(&q.key, &q.text),
                (_, Some(reply)) if before.state.as_deref() == Some("blocked") => attention(reply),
                _ => Phase::Unknown,
            },
        },
    };
    let mid = is(&session.state, "working") || is(&session.state, "blocked");
    let over = is(&session.state, "done") || is(&session.state, "stopped");
    let process = match &session.pid {
        Field::Is(pid) => Some(Process::At {
            pid: *pid,
            working: is(&session.state, "working"),
        }),
        Field::Missing if is(&session.state, "working") => Some(Process::Lost),
        Field::Missing if over => Some(Process::Ended),
        _ => None,
    };
    let free = match claude_state::takes(session, turn) {
        _ if !background_kind || contradicted => Free::Later,
        Takes::Now => Free::Yes,
        // Typed into its running process, which is left as it is.
        Takes::Background if claude_state::types_in(session, turn) => Free::Yes,
        Takes::Background => Free::Later,
        Takes::Busy | Takes::Waiting => Free::Later,
    };
    let asleep = session.pid == Field::Missing && is(&session.state, "blocked");
    let run = match (&look.phase, &session.pid) {
        _ if contradicted => RunState::Unknown,
        (claude_state::Phase::Crashed, _) => RunState::Exited,
        (claude_state::Phase::Stopped, _) => RunState::Stopped,
        (claude_state::Phase::Unknown, _) => RunState::Unknown,
        // Also when its last words are a question, as the CLI's receipts say.
        (_, Field::Missing) if is(&session.state, "done") => RunState::Exited,
        (_, Field::Missing | Field::Unreadable) => RunState::Unknown,
        (claude_state::Phase::Waiting(Wait::Input), _) => RunState::Waiting,
        (claude_state::Phase::Working, _) => RunState::Running,
        _ if is(&session.status, "busy") => RunState::Running,
        _ => RunState::Idle,
    };
    Live {
        run,
        background: session.pid != Field::Missing
            && (turn.shells == Known::Yes || turn.agents_running == Known::Yes),
        free,
        stoppable: background_kind
            && match session.pid {
                Field::Is(_) => true,
                Field::Missing => mid,
                Field::Unreadable => false,
            },
        asleep,
        // As after a reply that stopped it and failed: the message may go.
        silent: phase == Phase::Unknown && free == Free::Yes,
        reply: Some(reply_key(turn)),
        redirectable: background_kind
            && match session.pid {
                Field::Is(_) => true,
                Field::Missing => mid && turn.shells == Known::No,
                Field::Unreadable => false,
            },
        closable: background_kind,
        busy: is(&session.status, "busy") || look.phase == claude_state::Phase::Working,
        obs: Observation {
            turn_key: turn.turn_key.clone(),
            phase,
            since,
            summarizing: fact.is_some_and(|f| f.summarizing),
            asleep,
            process,
            last_op,
        },
    }
}

/// With a message waiting, what the last turn came to is told first, even
/// where nothing would be told of it by itself: the next turn takes its place.
/// One known to have been cut off came to nothing.
fn owe(
    live: &mut Live,
    turn: &Turn,
    ops: &SessionOps,
    fact: Option<&Fact>,
    tracked: Option<&Tracked>,
) {
    let (Some(reply), true) = (&turn.reply, live.silent && ops.queued.is_some()) else {
        return;
    };
    let key = turn.turn_key.as_deref();
    let question = turn.question.as_ref();
    let ids = [Some(reply), question].into_iter().flatten();
    if tracked.is_some_and(|t| t.cut_off(key) || ids.clone().any(|id| t.heard(key, &id.key))) {
        return;
    }
    live.obs.phase = match (turn.ended, question) {
        (Known::No, _) => return,
        (_, Some(q)) => Phase::question(&q.key, &q.text),
        (Known::Unsure, None) => Phase::unsure(
            &reply.key,
            &crate::tr!(
                "需要你处理\n不确定这一轮有没有结束，它最后说的是：\n{}",
                "Needs you\nIts turn may not be over. The last it said:\n{}",
                reply.text
            ),
        ),
        (Known::Yes, None) => finished(&reply.key, &reply.text, fact),
    };
    live.obs.since = turn.last_write.map(|ms| ms / 1000);
    live.obs.summarizing = fact.is_some_and(|f| f.summarizing);
    live.silent = false;
}

/// A session `claude` no longer lists. Its conversation, if it is still
/// there, can be taken up again. Not listed says nothing about how it
/// ended.
fn unlisted(turn: &Turn, ops: &SessionOps) -> (Live, Option<bool>) {
    let live = Live {
        free: match turn.transcript_at {
            Some(_) => Free::Yes,
            None => Free::No,
        },
        silent: true,
        reply: Some(reply_key(turn)),
        closable: true,
        obs: Observation {
            turn_key: turn.turn_key.clone(),
            ..Observation::default()
        },
        ..Live::unknown()
    };
    (live, Some(claude_state::resumes_agents(ops, None, turn)))
}

/// Waiting on something only the Mac can answer.
fn input(session: &Session, turn: &Turn) -> Phase {
    if let Some(ask) = &turn.ask {
        let text: Vec<&str> = ask.questions.iter().map(|q| q.question.as_str()).collect();
        return Phase::Waiting {
            key: format!("ask:{}", ask.id),
            wait: WaitKind::Prompt,
            text: text.join("\n"),
            ask: Some(ask.clone()),
        };
    }
    let what = match &session.waiting_for {
        Field::Is(what) => what.as_str(),
        Field::Missing | Field::Unreadable => "",
    };
    let tool = turn.tool.as_deref().unwrap_or_default();
    prompt(what, tool)
}

fn prompt(what: &str, tool: &str) -> Phase {
    let shown = if tool.is_empty() { what } else { tool };
    Phase::Waiting {
        key: format!("input:{what}:{tool}"),
        wait: WaitKind::Prompt,
        text: if shown.is_empty() {
            crate::i18n::t("等你在 Mac 上确认", "Waiting for you on the Mac").to_owned()
        } else {
            crate::tr!(
                "等你在 Mac 上确认：{}",
                "Waiting for you on the Mac: {}",
                shown
            )
        },
        ask: None,
    }
}

/// What a host that keeps no state of its own ended a turn on.
fn replied(reply: &str, fact: Option<&Fact>) -> Phase {
    match claude_state::question_in(reply) {
        Some(question) => Phase::question(&Text::new(question).key, question),
        None => finished(&Text::new(reply).key, reply, fact),
    }
}

/// Reads what a growing log gained, from where one run's output begins.
#[derive(Debug)]
struct CursorLog {
    op_id: String,
    offset: u64,
    partial: Vec<u8>,
    end: CursorEnd,
}

impl CursorLog {
    fn new(op_id: &str, from: u64) -> Self {
        Self {
            op_id: op_id.to_owned(),
            offset: from,
            partial: Vec::new(),
            end: CursorEnd::default(),
        }
    }

    /// What its output says so far. A last line without its break counts if
    /// it has `exited`, and is kept all the same: more may still be added.
    fn poll(&mut self, path: &Path, exited: bool) -> io::Result<CursorEnd> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            return Err(io::Error::other("日志比这一轮的开头还短"));
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut more = Vec::new();
        file.take(len - self.offset).read_to_end(&mut more)?;
        self.offset += more.len() as u64;
        self.partial.extend_from_slice(&more);
        let used = self.end.read(&self.partial, false);
        self.partial.drain(..used);
        let mut end = self.end.clone();
        if exited {
            end.read(&self.partial, true);
        }
        Ok(end)
    }
}

/// `run` is the last one recorded, `alive` whether its process still is. Its
/// process must be looked at before its log is read: the other way round, one
/// that says its last word in between would count as a crash.
fn cursor_live(
    op_id: &str,
    end: &CursorEnd,
    alive: bool,
    rows: &[&OpRow],
    fact: Option<&Fact>,
) -> Live {
    let started = rows.iter().rposition(|r| r.run.is_some());
    let stopped = rows[started.map_or(0, |i| i + 1)..].iter().find(|r| {
        matches!(r.kind, OpKind::Stop | OpKind::Finish | OpKind::Redirect) && r.before.is_some()
    });
    let mut since = None;
    let phase = match &end.result {
        Some((false, said)) => replied(said, fact),
        Some((true, said)) => Phase::failed(&crate::tr!(
            "Cursor 报告这一轮失败。\n{}",
            "Cursor reported a failed turn.\n{}",
            said
        )),
        None if alive => working(fact),
        None => match stopped {
            Some(stop) => {
                since = Some(stop.at);
                Phase::stopped(StoppedBy::Remote, "")
            }
            None => Phase::failed(&crate::tr!(
                "进程退出了，没有给出结果。\n{}",
                "Its process exited without a result.\n{}",
                end.stray
            )),
        },
    };
    Live {
        run: match (&phase, alive) {
            (_, true) => RunState::Running,
            (
                Phase::Finished {
                    outcome: Outcome::Stopped,
                    ..
                },
                false,
            ) => RunState::Stopped,
            (_, false) => RunState::Exited,
        },
        free: if alive { Free::Later } else { Free::Yes },
        stoppable: alive,
        redirectable: alive,
        // Each run is a process of its own, which is checked instead.
        reply: None,
        closable: true,
        busy: alive,
        obs: Observation {
            turn_key: Some(op_id.to_owned()),
            phase,
            since,
            summarizing: fact.is_some_and(|f| f.summarizing),
            last_op: last_op(rows),
            ..Observation::default()
        },
        ..Live::unknown()
    }
}

/// A DSH session, from its plugin's log. The log says how a turn ended; only
/// the window knows of a question DSH itself is asking.
fn dsh_live(t: &Transcript, rows: &[&OpRow], ops: &SessionOps, fact: Option<&Fact>) -> Live {
    let turn_key = t.turn_started.map(|at| unix_ms(at).to_string());
    let began = t.turn_started.map(unix);
    let said = t.reply_text.as_deref().unwrap_or_default();
    let ended = t.turn_end.as_ref();
    let ended_at = ended.and_then(|e| e.at);
    let since = ended_at.map(unix).or(began);
    // A turn begun after that one: its first line is not written yet.
    let again =
        ended_at.is_some_and(|at| fact.is_some_and(|f| f.hook == Hook::Running && f.hook_at > at));
    let remote = |at: SystemTime| {
        let at = unix(at);
        rows.iter().any(|row| {
            let (began, over) = span(rows, ops, &row.op_id);
            matches!(row.kind, OpKind::Stop | OpKind::Finish | OpKind::Redirect)
                && (began..=over + 1).contains(&at)
        })
    };
    let phase = match ended.map(|e| (e.reason.as_str(), e.cause.as_deref())) {
        _ if again => Phase::Unknown,
        Some(("completed", _)) => replied(said, fact),
        Some(("max-tokens", _)) => Phase::done(
            &Text::new(said).key,
            &crate::tr!(
                "{}\n\n（输出达到长度上限，被截断了）",
                "{}\n\n(The output hit its length limit and was cut off.)",
                said
            ),
        ),
        // Its Host went away under it: nobody stopped it.
        Some(("aborted", cause)) if cause.is_none_or(|c| c == "user") => {
            let by = if ended_at.is_some_and(remote) {
                StoppedBy::Remote
            } else {
                StoppedBy::Local
            };
            Phase::stopped(by, said)
        }
        Some((reason, cause)) => Phase::failed(&crate::tr!(
            "这一轮异常结束（{}）。\n{}",
            "The turn ended abnormally ({}).\n{}",
            cause.unwrap_or(reason),
            said
        )),
        None => match fact.map(|f| &f.hook) {
            Some(Hook::Waiting(reason)) => prompt(reason.as_deref().unwrap_or_default(), ""),
            Some(Hook::Running) => working(fact),
            Some(Hook::Idle) | None => Phase::Unknown,
        },
    };
    let busy = matches!(phase, Phase::Working | Phase::Stuck { .. });
    let asking = matches!(
        phase,
        Phase::Waiting {
            wait: WaitKind::Prompt,
            ..
        }
    );
    Live {
        run: match &phase {
            Phase::Unknown => RunState::Unknown,
            _ if busy => RunState::Running,
            _ if asking => RunState::Waiting,
            Phase::Finished {
                outcome: Outcome::Stopped,
                ..
            } => RunState::Stopped,
            _ => RunState::Idle,
        },
        free: match &phase {
            Phase::Unknown => Free::No,
            _ if busy || asking => Free::Later,
            _ => Free::Yes,
        },
        stoppable: busy || asking,
        redirectable: busy || asking,
        // No end on record and no figure at work: none is coming.
        silent: phase == Phase::Unknown && !again,
        reply: Some(match said {
            "" => String::new(),
            said => Text::new(said).key,
        }),
        closable: true,
        busy,
        obs: Observation {
            turn_key,
            phase,
            since,
            summarizing: fact.is_some_and(|f| f.summarizing),
            last_op: last_op(rows),
            ..Observation::default()
        },
        ..Live::unknown()
    }
}

// ── one task, put together ───────────────────────────────────────────────

/// What the page may offer. Only a hint: every operation checks again.
/// `resumes` offers a redirect beside the `say`, as that is refused until its
/// owner accepts that subagents may come back.
fn can(
    live: &Live,
    archived: bool,
    queued: bool,
    sibling_busy: bool,
    resumes: bool,
) -> Vec<Action> {
    let free = match live.free {
        Free::Yes if sibling_busy => Free::Later,
        free => free,
    };
    let offers = [
        // One message at a time: a second is refused whatever it comes with.
        (Action::Say, free == Free::Yes && !queued),
        (Action::Queue, free == Free::Later && !queued),
        (Action::Stop, live.stoppable),
        (
            Action::Redirect,
            live.redirectable && !sibling_busy && (free == Free::Later || resumes || live.asleep),
        ),
        (Action::Finish, live.closable && !archived),
        (Action::Unarchive, archived),
        (Action::Cancel, queued),
    ];
    offers
        .into_iter()
        .filter_map(|(action, offered)| offered.then_some(action))
        .collect()
}

/// Whether two sessions are copies of one another, or of the same one.
fn related(a: &LedgerRow, b: &LedgerRow) -> bool {
    let family = |r: &LedgerRow, id: &str| r.session_id == id || r.lineage.iter().any(|l| l == id);
    a.session_id != b.session_id
        && (family(b, &a.session_id) || a.lineage.iter().any(|id| family(b, id)))
}

fn has_process(run: RunState) -> bool {
    matches!(run, RunState::Running | RunState::Idle | RunState::Waiting)
}

/// Fill in what the files do not know. While its host cannot be asked, a task
/// keeps what it was last known to be doing, and says so in `run`.
fn fill(task: &mut Task, live: &Live, tracked: Option<&Tracked>, fact: Option<&Fact>, now: u64) {
    task.run = live.run;
    task.background = live.background;
    let closed = task.archived && !has_process(live.run);
    // Also of one nothing else is known of: a message to it can fail, and
    // that event names its turn.
    task.turn = tracked.map_or(0, |t| t.turn);
    let Some(tracked) = tracked.filter(|t| t.phase != Phase::Unknown) else {
        if let Some(fact) = fact.filter(|_| !closed) {
            task.group = fact.group;
        }
        return;
    };
    task.since = tracked.since;
    task.text = tracked.text();
    if closed {
        // Its owner is done with it, whatever it still asks.
        if let Phase::Finished { outcome, by, .. } = &tracked.phase {
            (task.outcome, task.by) = (Some(*outcome), *by);
        }
        return;
    }
    let unread = now.saturating_sub(task.since) < pixtuoid_scene::waiting::DONE_WAITS_MS / 1000;
    task.group = match &tracked.phase {
        Phase::Unknown | Phase::Working => TaskGroup::Working,
        Phase::Waiting { wait, ask, .. } => {
            task.wait = Some(*wait);
            task.ask.clone_from(ask);
            TaskGroup::Waiting
        }
        Phase::Stuck { .. } => TaskGroup::Stuck,
        Phase::Finished { outcome, by, .. } => {
            (task.outcome, task.by) = (Some(*outcome), *by);
            match outcome {
                Outcome::Done if unread => TaskGroup::Done,
                _ if has_process(live.run) => TaskGroup::Idle,
                _ => TaskGroup::Ended,
            }
        }
    };
}

/// `op_id` as a message that failed to reach its session, or may have. `None`
/// when it was sent, whatever went wrong after, or was cancelled, and when whoever sent it directly was
/// answered and nothing had been done to the session. `rows` are the session's,
/// `receipt` how it ended if it did.
fn failure(rows: &[&OpRow], op_id: &str, receipt: Option<Value>) -> Option<Failure> {
    let mine = || rows.iter().filter(|r| r.op_id == op_id);
    let queued = mine().any(|r| r.phase == OpPhase::Queued);
    let stopped = mine().any(|r| r.before.is_some());
    if let Some(receipt) = &receipt {
        let cancelled = serde_json::to_value(Code::Cancelled).is_ok_and(|c| receipt["code"] == c);
        let matters = queued || stopped || receipt["retry"] != "new_op";
        if receipt["ok"] == true || receipt["sent"] == true || cancelled || !matters {
            return None;
        }
    }
    Some(Failure {
        op_id: op_id.to_owned(),
        queued,
        receipt,
        at: mine().map(|r| r.at).max()?,
    })
}

/// Write `snap` unless it says what `last` already said. Returns the bytes
/// now on disk, for the next call to compare against.
fn write_if_changed(
    path: &Path,
    snap: &Snapshot,
    last: Option<&str>,
) -> io::Result<Option<String>> {
    let body = serde_json::to_string(snap).map_err(io::Error::other)?;
    if last == Some(body.as_str()) {
        return Ok(None);
    }
    let tmp = path.with_extension("json.tmp");
    crate::atomic::write_private(path, &tmp, body.as_bytes())?;
    Ok(Some(body))
}

// ── sending what is queued ───────────────────────────────────────────────

/// Which build of a program a path names.
type Build = (u64, u64, SystemTime);

fn build_of(path: &Path) -> io::Result<Build> {
    let meta = std::fs::metadata(path)?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0;
    Ok((ino, meta.len(), meta.modified()?))
}

/// How every version before `--deliver` answers it. That is why it is an
/// option of `say` and not a command: the program can be replaced by an older
/// one at any moment, which opens a window on a command it does not know, but
/// gives up on the first option of `say` it does not.
const OLD_USAGE: &str = "用法：agent-office say --host claude|cursor";

#[derive(Debug, PartialEq)]
enum NoAnswer {
    /// The program is this build, from before `--deliver`. Nothing was done.
    TooOld(Build),
    Failed(String),
}

impl From<String> for NoAnswer {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A file only this process can reach: a child can write to it whether or not
/// anyone is left to read, which a pipe does not allow.
fn unlinked_file() -> io::Result<File> {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("agent-office-out-{}-{n}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts.open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

/// Have `exe` send `op_id` if it is still queued, wait for it to end, and
/// return the line it answered with. It is never killed, and in its own
/// process group so that nothing that ends the window ends it: it may be
/// between stopping a session and waking it.
///
/// `told` is [`Live::reply`] as of the state that was settled. Another by the
/// time the delivery holds the session has not been told, and it stays queued.
/// It goes by the environment: an older program takes no notice of that.
fn deliver(store: &Store, exe: &Path, op_id: &str, told: Option<&str>) -> Result<Value, NoAnswer> {
    // The journal was read a while ago, and a try before this one may have
    // sent it without being able to say so.
    match store.op_status(op_id) {
        Ok((OpState::Queued, _)) => {}
        Ok(_) => return Ok(serde_json::json!({ "ok": true, "queued": false })),
        Err(e) => return Err(format!("查操作状态失败：{e}").into()),
    }
    let build = || build_of(exe).map_err(|e| format!("找不到 {}：{e}", exe.display()));
    let before = build()?;
    let file = || unlinked_file().map_err(|e| format!("准备输出文件失败：{e}"));
    let (out, err) = (file()?, file()?);
    let mut cmd = Command::new(exe);
    // Not one this window happened to be started with.
    cmd.env_remove(control::TOLD);
    if let Some(told) = told {
        cmd.env(control::TOLD, told);
    }
    cmd.args(["say", "--deliver", "--op-id", op_id])
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(|e| e.to_string())?)
        .stderr(err.try_clone().map_err(|e| e.to_string())?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("启动失败：{e}"))?;
    let start = Instant::now();
    let mut late = false;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("等待失败：{e}"))? {
            break status;
        }
        if !late && start.elapsed() >= DELIVER_WAIT {
            late = true;
            eprintln!("agent-office: 送达排队消息 {op_id} 超时，等它自己退出后再试");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let said = |mut file: File| {
        let mut text = Vec::new();
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut text))
            .map(|_| String::from_utf8_lossy(&text).into_owned())
            .map_err(|e| format!("读它的结果失败：{e}"))
    };
    let (out, err) = (said(out)?, said(err)?);
    if let Ok(answer) = serde_json::from_str::<Value>(out.lines().last().unwrap_or_default())
        && answer.is_object()
    {
        return Ok(answer);
    }
    if !status.success() && (out.contains(OLD_USAGE) || err.contains(OLD_USAGE)) {
        // Replaced meanwhile, this says nothing about the one there now.
        return Err(match build() {
            Ok(after) if after == before => NoAnswer::TooOld(before),
            _ => NoAnswer::Failed(format!("{} 正在更新", exe.display())),
        });
    }
    Err(format!("没有给出结果（{status}）").into())
}

struct Delivered {
    session_id: String,
    op_id: String,
    answer: Result<Value, NoAnswer>,
}

/// When a message was last tried, and how its session looked.
struct Tried {
    at: Instant,
    looked: String,
}

struct Deliveries {
    store: Store,
    exe: PathBuf,
    /// The build found to be too old. It is not run again until it changes.
    too_old: Option<Build>,
    /// The sessions with one running: a second would only wait for its locks.
    out: HashSet<String>,
    tried: HashMap<String, Tried>,
    /// What each message was last found to wait for. Not kept: its queued
    /// receipt says what that was at first.
    blocked: HashMap<String, (BlockedBy, Option<Other>)>,
    tx: mpsc::Sender<Delivered>,
    rx: mpsc::Receiver<Delivered>,
}

impl Deliveries {
    fn new(store: Store, exe: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            store,
            exe,
            too_old: None,
            out: HashSet::new(),
            tried: HashMap::new(),
            blocked: HashMap::new(),
            tx,
            rx,
        }
    }

    fn land(&mut self) {
        while let Ok(done) = self.rx.try_recv() {
            self.out.remove(&done.session_id);
            let Delivered { op_id, answer, .. } = done;
            match answer {
                Ok(v) if v["queued"] == true => {
                    if let Ok(by) = serde_json::from_value(v["blocked_by"].clone()) {
                        let other = serde_json::from_value(v["other"].clone()).unwrap_or_default();
                        self.blocked.insert(op_id, (by, other));
                    }
                }
                // Its owner hears of it through the journal, which outlives
                // this window.
                Ok(v) => {
                    if v["ok"] != true {
                        eprintln!("agent-office: 排队消息 {op_id} 没送到：{}", v["code"]);
                    }
                }
                Err(NoAnswer::TooOld(build)) => {
                    let exe = self.exe.display();
                    eprintln!("agent-office: {exe} 不支持排队送达，换成新版后再送");
                    self.too_old = Some(build);
                }
                Err(NoAnswer::Failed(e)) => {
                    eprintln!("agent-office: 送达排队消息 {op_id} 没有结果：{e}");
                }
            }
        }
    }

    fn start(
        &mut self,
        session_id: &str,
        op_id: &str,
        looked: String,
        ready: bool,
        told: Option<String>,
    ) {
        let due = match self.tried.get(op_id) {
            None => true,
            Some(tried) if tried.at.elapsed() < Duration::from_secs(2) => false,
            Some(tried) if tried.looked != looked => true,
            Some(tried) if ready => tried.at.elapsed() >= DELIVER_READY,
            Some(tried) => tried.at.elapsed() >= DELIVER_AGAIN,
        };
        let unchanged = |old| build_of(&self.exe).is_ok_and(|now| now == old);
        if !due || self.too_old.is_some_and(unchanged) || !self.out.insert(session_id.to_owned()) {
            return;
        }
        let at = Instant::now();
        self.tried.insert(op_id.to_owned(), Tried { at, looked });
        let (store, exe, tx) = (self.store.clone(), self.exe.clone(), self.tx.clone());
        let (session_id, op_id) = (session_id.to_owned(), op_id.to_owned());
        std::thread::spawn(move || {
            let answer = deliver(&store, &exe, &op_id, told.as_deref());
            let _ = tx.send(Delivered {
                session_id,
                op_id,
                answer,
            });
        });
    }

    fn forget_all_but(&mut self, waiting: &HashSet<String>) {
        self.tried.retain(|op_id, _| waiting.contains(op_id));
        self.blocked.retain(|op_id, _| waiting.contains(op_id));
    }
}

// ── the background threads ───────────────────────────────────────────────

/// One answer from `claude agents`, dated by when it was asked: whatever
/// happened after that may not be in it.
struct Poll {
    at: SystemTime,
    sessions: HashMap<String, Session>,
}

/// What the threads and the window pass each other. Held only to swap one
/// value for another, so the window never waits for a thread's work.
#[derive(Default)]
struct Shared {
    seen: Mutex<Option<Arc<Seen>>>,
    cal: Mutex<Arc<Calibration>>,
    poll: Mutex<Option<Arc<Poll>>>,
    often: AtomicBool,
    quit: AtomicBool,
}

/// The programs and folders outside the state directory, each a stand-in in a
/// test.
struct Outside {
    exe: PathBuf,
    dsh_logs: Option<PathBuf>,
    inspect: Inspect,
    /// When a Claude conversation was last written to. `None` is one that is
    /// gone, and an error one that cannot be told.
    written: Written,
}

/// The window's end of it. Dropping it ends the threads.
pub struct Office {
    shared: Arc<Shared>,
}

impl Office {
    pub fn start() -> Self {
        // Looked for each time, so one that is gone only delays things.
        Self::start_as(std::env::current_exe().unwrap_or_else(|_| "agent-office".into()))
    }

    /// `exe` is what sends queued messages.
    fn start_as(exe: PathBuf) -> Self {
        let outside = Outside {
            exe,
            dsh_logs: crate::dsh::transcripts_dir(),
            inspect: inspect_with(Transcripts::list),
            written: written_with(Transcripts::list),
        };
        Self::start_with(Store::from_env(), crate::roles::claude_bin, outside)
    }

    fn start_with(
        store: Store,
        claude: impl Fn() -> Option<PathBuf> + Send + 'static,
        outside: Outside,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let polls = Arc::clone(&shared);
        std::thread::spawn(move || poll_claude(&polls, &claude));
        let mut desk = Desk::new(Arc::clone(&shared), store, outside);
        std::thread::spawn(move || {
            while !desk.shared.quit.load(Ordering::Relaxed) {
                desk.tick(SystemTime::now());
                std::thread::sleep(TICK);
            }
        });
        Self { shared }
    }

    /// One whose `claude` and delivery never answer, and whose conversations
    /// take forever to read.
    #[cfg(test)]
    pub(crate) fn stuck(dir: &Path) -> Self {
        let forever = || std::thread::sleep(Duration::from_secs(60 * 60));
        let outside = Outside {
            exe: "/nonexistent/agent-office".into(),
            dsh_logs: None,
            inspect: Box::new(move |_, _, _| {
                forever();
                Turn::default()
            }),
            written: Box::new(|_, _| Ok(None)),
        };
        let claude = move || {
            forever();
            None
        };
        Self::start_with(Store::at(dir), claude, outside)
    }

    pub fn show(&self, seen: Seen) {
        *lock(&self.shared.seen) = Some(Arc::new(seen));
    }

    pub fn calibration(&self) -> Arc<Calibration> {
        Arc::clone(&lock(&self.shared.cal))
    }
}

impl Drop for Office {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
    }
}

/// Keeps `shared.poll` current. A failed query leaves the last answer, which
/// [`POLL_STALE`] then retires.
fn poll_claude(shared: &Shared, claude: &dyn Fn() -> Option<PathBuf>) {
    let mut failed = String::new();
    while !shared.quit.load(Ordering::Relaxed) {
        let start = Instant::now();
        let at = SystemTime::now();
        let listed = claude()
            .ok_or_else(|| "找不到 claude 命令".to_owned())
            .and_then(|bin| claude_cli::list(&bin, POLL_TIMEOUT));
        match listed {
            Ok(list) => {
                failed.clear();
                let sessions = list.into_iter().map(|s| (s.session_id.clone(), s));
                *lock(&shared.poll) = Some(Arc::new(Poll {
                    at,
                    sessions: sessions.collect(),
                }));
            }
            Err(e) if e != failed => {
                eprintln!("agent-office: 查询 Claude 会话失败：{e}");
                failed = e;
            }
            Err(_) => {}
        }
        let every = || match shared.often.load(Ordering::Relaxed) {
            true => POLL_OFTEN,
            false => POLL_SELDOM,
        };
        while start.elapsed() < every() && !shared.quit.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// A file read again only when it changed.
struct Cached<T> {
    stamp: Option<(Build, PathBuf)>,
    value: Arc<Vec<T>>,
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Self {
            stamp: None,
            value: Arc::default(),
        }
    }
}

impl<T> Cached<T> {
    fn read(
        &mut self,
        path: PathBuf,
        read: impl FnOnce() -> io::Result<Vec<T>>,
    ) -> io::Result<Arc<Vec<T>>> {
        // Taken first: a line added meanwhile is then read again, not missed.
        let stamp = match build_of(&path) {
            Ok(build) => Some((build, path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if stamp.is_none() || self.stamp != stamp {
            self.value = Arc::new(read()?);
            self.stamp = stamp;
        }
        Ok(Arc::clone(&self.value))
    }
}

type Inspect = Box<dyn Fn(&Listed, &str, Option<&str>) -> Turn + Send>;
type Written = Box<dyn Fn(&Listed, &str) -> io::Result<Option<SystemTime>> + Send>;

/// Every Claude transcript, listed by the first look of a tick that needs it
/// and for that tick only: listed for each look, it would cost as many rounds
/// of all the projects as there are tasks, every second. Kept longer, a second
/// file of a session would not be seen.
type Listed = std::cell::OnceCell<Transcripts>;

fn inspect_with(list: fn() -> Transcripts) -> Inspect {
    Box::new(move |all, session_id, short_id| {
        claude_state::inspect_in(all.get_or_init(list), session_id, short_id)
    })
}

fn written_with(list: fn() -> Transcripts) -> Written {
    Box::new(move |all, session_id| {
        let log = all.get_or_init(list).find(session_id)?;
        log.map(|log| std::fs::metadata(log)?.modified())
            .transpose()
    })
}

/// What [`Desk::went_on`] fails at.
const LOOKUP: &str = "找对话记录";

/// Everything the worker thread keeps between ticks.
struct Desk {
    shared: Arc<Shared>,
    store: Store,
    outside: Outside,
    listed: Listed,
    ledger: Cached<LedgerRow>,
    ops: Cached<OpRow>,
    log: Option<Log>,
    /// Operations that are over, and how they ended: `None` was cut off part
    /// way. Neither changes again, and asking reads the whole journal.
    over: HashMap<String, Option<Value>>,
    /// The answer last worked from, and each conversation as it was then.
    polled: Option<SystemTime>,
    turns: HashMap<String, Turn>,
    /// When each session was first answered without a process.
    no_pid: HashMap<String, SystemTime>,
    cursor: HashMap<String, CursorLog>,
    dsh: HashMap<String, (Tail, Transcript)>,
    /// When each archived conversation was last checked, and whether it had
    /// been written to.
    archived: HashMap<String, (Instant, bool)>,
    deliveries: Deliveries,
    tasks: Vec<Task>,
    cut: usize,
    last: Option<String>,
    written_at: Option<Instant>,
    /// What is failing: this runs every second. By what failed and of which
    /// session, so that two that fail in different ways are each said once.
    reported: HashMap<(&'static str, String), String>,
    #[cfg(test)]
    said: usize,
}

impl Desk {
    fn new(shared: Arc<Shared>, store: Store, outside: Outside) -> Self {
        Self {
            deliveries: Deliveries::new(store.clone(), outside.exe.clone()),
            shared,
            store,
            outside,
            listed: Listed::new(),
            ledger: Cached::default(),
            ops: Cached::default(),
            log: None,
            over: HashMap::new(),
            polled: None,
            turns: HashMap::new(),
            no_pid: HashMap::new(),
            cursor: HashMap::new(),
            dsh: HashMap::new(),
            archived: HashMap::new(),
            tasks: Vec::new(),
            cut: 0,
            last: None,
            written_at: None,
            reported: HashMap::new(),
            #[cfg(test)]
            said: 0,
        }
    }

    /// Say that `what` failed, once until the reason changes.
    fn report<T>(&mut self, what: &'static str, result: io::Result<T>) -> Option<T> {
        self.report_of(what, "", result)
    }

    /// The same of one session, or one operation.
    fn report_of<T>(&mut self, what: &'static str, id: &str, result: io::Result<T>) -> Option<T> {
        let key = (what, id.to_owned());
        match result {
            Ok(value) => {
                self.reported.remove(&key);
                Some(value)
            }
            Err(e) => {
                let e = e.to_string();
                if self.reported.get(&key) != Some(&e) {
                    let of = if id.is_empty() { "" } else { " " };
                    eprintln!("agent-office: {what}{of}{id} 失败：{e}");
                    #[cfg(test)]
                    {
                        self.said += 1;
                    }
                    self.reported.insert(key, e);
                }
                None
            }
        }
    }

    fn tick(&mut self, now: SystemTime) {
        self.deliveries.land();
        let seen = lock(&self.shared.seen).clone();
        // Before the journal: a session it shows stopped then has the row of
        // whatever stopped it.
        let poll = lock(&self.shared.poll).clone();
        let store = self.store.clone();
        let ledger = self.ledger.read(store.ledger_path(), || store.ledger());
        let ledger = self.report("读派活台账", ledger);
        let ops = self.ops.read(store.ops_path(), || store.ops());
        let ops = self.report("读操作日志", ops);
        if let (Some(ledger), Some(ops)) = (ledger, ops) {
            self.look_at_tasks(&ledger, &ops, poll.as_deref(), seen.as_deref(), now);
        }
        self.listed.take();
        self.publish_calibration(poll.as_deref(), seen.as_deref(), now);
        if let Some(seen) = seen.filter(|s| s.at.elapsed() < WINDOW_GONE) {
            self.write_snapshot(&seen);
        }
    }

    /// Take in a new answer: what is known of each session as of then.
    fn take_poll(&mut self, poll: &Poll) {
        if self.polled == Some(poll.at) {
            return;
        }
        // Nobody looked in between, so "without a process all along" is not
        // known any more.
        if self.polled.is_some_and(|last| !fresh(last, poll.at)) {
            self.no_pid.clear();
        }
        self.no_pid.retain(|id, _| {
            poll.sessions
                .get(id)
                .is_some_and(|s| s.pid == Field::Missing)
        });
        for session in poll.sessions.values() {
            if session.pid == Field::Missing {
                self.no_pid
                    .entry(session.session_id.clone())
                    .or_insert(poll.at);
            }
        }
        self.turns.clear();
        self.polled = Some(poll.at);
    }

    /// A conversation as it is, read again every tick while it has a process
    /// to add to it, and otherwise once per answer.
    fn turn_of(&mut self, session_id: &str, session: Option<&Session>) -> Turn {
        let grows = session.is_some_and(|s| s.pid != Field::Missing);
        if !grows && let Some(turn) = self.turns.get(session_id) {
            return turn.clone();
        }
        let short_id = session.and_then(|s| s.id.as_deref());
        let turn = (self.outside.inspect)(&self.listed, session_id, short_id);
        self.turns.insert(session_id.to_owned(), turn.clone());
        turn
    }

    fn phase_of(&self, session: &Session, turn: &Turn, poll: &Poll) -> claude_state::Phase {
        let no_pid_for = self
            .no_pid
            .get(&session.session_id)
            .map(|since| poll.at.duration_since(*since).unwrap_or_default());
        claude_state::phase(session, turn, no_pid_for)
    }

    /// How `op_id` ended, `Some(None)` when it was cut off part way. `None`
    /// while it is queued or under way, or that cannot be told.
    fn outcome(&mut self, op_id: &str) -> Option<Option<Value>> {
        if let Some(over) = self.over.get(op_id) {
            return Some(over.clone());
        }
        let status = self.store.op_status(op_id);
        let over = match self.report_of("查操作状态", op_id, status)? {
            (OpState::Done, receipt) => receipt,
            (OpState::Unknown, _) => None,
            (OpState::None | OpState::Queued | OpState::Running, _) => return None,
        };
        self.over.insert(op_id.to_owned(), over.clone());
        Some(over)
    }

    /// Whether an archived conversation may have gone on since.
    fn went_on(&mut self, row: &LedgerRow, archived_at: u64) -> bool {
        if let Some((at, went_on)) = self.archived.get(&row.session_id)
            && at.elapsed() < ARCHIVED_EVERY
        {
            return *went_on;
        }
        let written = match row.host.as_str() {
            "claude" => (self.outside.written)(&self.listed, &row.session_id),
            "dsh" => match self.dsh_log(row).map(|p| p.metadata()?.modified()) {
                Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e),
                at => Ok(at.and_then(Result::ok)),
            },
            // Only a run of ours goes on with it, and the journal has those.
            _ => Ok(None),
        };
        // One failed list fails them all alike, and there can be hundreds.
        let alike = |e: &io::Error| {
            let same = |(of, had): (&(&str, String), &String)| {
                of.0 == LOOKUP && of.1 != row.session_id && *had == e.to_string()
            };
            self.reported.iter().any(same)
        };
        let written = match written {
            Err(e) if alike(&e) => {
                let key = (LOOKUP, row.session_id.clone());
                self.reported.insert(key, e.to_string());
                None
            }
            written => self.report_of(LOOKUP, &row.session_id, written),
        };
        // What cannot be told may be a new message, so it is still followed.
        let went_on = written.is_none_or(|at| at.is_some_and(|at| unix(at) > archived_at));
        let checked = (Instant::now(), went_on);
        self.archived.insert(row.session_id.clone(), checked);
        went_on
    }

    /// `name` in the state directory.
    fn file(&self, name: &str) -> PathBuf {
        self.store.ledger_path().with_file_name(name)
    }

    /// The whole text of a message still queued. `None` once it is gone, and
    /// when it cannot be read: what was remembered of it is kept then.
    fn queued_text(&self, op: &OpRow) -> Option<String> {
        Some(self.store.read_body(op).ok()?.text)
    }

    fn dsh_log(&self, row: &LedgerRow) -> Option<PathBuf> {
        Some(crate::tasks::task_log(
            self.outside.dsh_logs.as_ref()?,
            &row.session_id,
        ))
    }

    fn tracked(&self, row: &LedgerRow) -> Option<&Tracked> {
        self.log.as_ref()?.tracked(&row.session_id)
    }

    fn live(
        &mut self,
        row: &LedgerRow,
        rows: &[&OpRow],
        ops: &SessionOps,
        poll: Option<&Poll>,
        fact: Option<&Fact>,
    ) -> (Live, Option<bool>) {
        let unknown = (Live::unknown(), None);
        let silent = Live {
            silent: true,
            ..Live::unknown()
        };
        let silent = (silent, None);
        match row.host.as_str() {
            "claude" => {
                let Some(poll) = poll else { return unknown };
                // Asked before the last operation was over, so about a session
                // that has changed since.
                if unix(poll.at) <= last_op(rows) {
                    let free = Free::Later;
                    return (Live { free, ..unknown.0 }, None);
                }
                let Some(session) = poll.sessions.get(&row.session_id) else {
                    let turn = self.turn_of(&row.session_id, None);
                    let (mut live, resumes) = unlisted(&turn, ops);
                    owe(&mut live, &turn, ops, fact, self.tracked(row));
                    return (live, resumes);
                };
                let turn = self.turn_of(&row.session_id, Some(session));
                let phase = self.phase_of(session, &turn, poll);
                let resumes = claude_state::resumes_agents(ops, Some(session), &turn);
                let mut live = claude_live(&ClaudeLook {
                    session,
                    turn: &turn,
                    phase,
                    polled: poll.at,
                    fact,
                    ops,
                    rows,
                });
                owe(&mut live, &turn, ops, fact, self.tracked(row));
                (live, Some(resumes))
            }
            "cursor" => {
                let run = rows.iter().rev().find_map(|r| Some((*r, r.run.as_ref()?)));
                let Some((begin, run)) = run else {
                    return silent;
                };
                let alive = is_alive(run);
                let path = self.file(&format!("cursor-{}.log", row.session_id));
                let log = self
                    .cursor
                    .entry(row.session_id.clone())
                    .or_insert_with(|| CursorLog::new(&begin.op_id, run.log_from));
                if log.op_id != begin.op_id {
                    *log = CursorLog::new(&begin.op_id, run.log_from);
                }
                let read = log.poll(&path, !alive);
                let gone = matches!(&read, Err(e) if e.kind() == io::ErrorKind::NotFound);
                let id = &row.session_id;
                let Some(end) = self.report_of("读 Cursor 输出", id, read) else {
                    return if gone { silent } else { unknown };
                };
                (cursor_live(&begin.op_id, &end, alive, rows, fact), None)
            }
            "dsh" => {
                let Some(path) = self.dsh_log(row) else {
                    return unknown;
                };
                let (tail, transcript) = self
                    .dsh
                    .entry(row.session_id.clone())
                    .or_insert_with(|| (Tail::new(path), Transcript::default()));
                let read = tail.poll(transcript);
                let live = dsh_live(transcript, rows, ops, fact);
                if matches!(&read, Err(e) if e.kind() == io::ErrorKind::NotFound) {
                    return silent;
                }
                match self.report_of("读 DSH 记录", &row.session_id, read) {
                    Some(_) => (live, None),
                    None => unknown,
                }
            }
            _ => unknown,
        }
    }

    fn look_at_tasks(
        &mut self,
        ledger: &[LedgerRow],
        all_ops: &[OpRow],
        poll: Option<&Poll>,
        seen: Option<&Seen>,
        now: SystemTime,
    ) {
        if let Some(poll) = poll {
            self.take_poll(poll);
        }
        let poll = poll.filter(|p| fresh(p.at, now));
        let mut by_session: HashMap<&str, Vec<&OpRow>> = HashMap::new();
        for op in all_ops {
            if let Some(id) = &op.session_id {
                by_session.entry(id).or_default().push(op);
            }
        }
        let mut often = seen.is_some_and(|s| s.waiting);
        let mut waiting = HashSet::new();
        let mut lives = Vec::new();
        let mut looks = Vec::new();
        for row in ledger {
            let rows = by_session.get(row.session_id.as_str());
            let rows: &[&OpRow] = rows.map_or(&[], Vec::as_slice);
            let ops = crate::store::session_ops(all_ops, &row.session_id);
            let fact = seen.and_then(|s| s.facts.get(&row.session_id));
            let mut task = Task::from_files(&self.store, row, ledger, all_ops);
            let running = poll
                .and_then(|p| p.sessions.get(&row.session_id))
                .is_some_and(|s| s.pid != Field::Missing);
            let closed = ops
                .archived_at
                .filter(|_| ops.queued.is_none())
                .filter(|at| fact.is_none() && !running && at + ARCHIVED_AFTER < unix(now))
                .is_some_and(|at| !self.went_on(row, at));
            // One cut off part way is not: it would keep its session unknown
            // for good. One that has ended since the journal was read is,
            // until the next tick reads how.
            let mut under_way = false;
            for op_id in &ops.unfinished {
                under_way |= self.outcome(op_id) != Some(None);
            }
            let (mut live, resumes) = if closed {
                // Nothing has happened to it, so nothing is read for it: there
                // can be hundreds.
                (Live::unknown(), None)
            } else {
                self.live(row, rows, &ops, poll, fact)
            };
            if under_way {
                live = Live {
                    free: Free::Later,
                    ..Live::unknown()
                };
            }
            // Someone wrote to it since, which takes it out of the archive.
            let spoke = live
                .obs
                .turn_key
                .as_deref()
                .and_then(|k| k.parse::<u64>().ok());
            if row.host != "cursor"
                && let (Some(at), Some(ms)) = (ops.archived_at, spoke)
                && ms / 1000 > at
            {
                task.archived = false;
            }
            often |= row.host == "claude" && !task.archived;
            if let Some(resumes) = resumes {
                task.resumes_agents = resumes;
            }
            let mut failures = Vec::new();
            let mut queued = BTreeMap::new();
            let mut asked = HashSet::new();
            for op in rows.iter().filter(|r| r.kind == OpKind::Say) {
                if !asked.insert(&op.op_id) {
                    continue;
                }
                match self.outcome(&op.op_id) {
                    Some(receipt) => failures.extend(failure(rows, &op.op_id, receipt)),
                    None if op.phase == OpPhase::Queued => {
                        queued.insert(op.op_id.clone(), self.queued_text(op));
                    }
                    None => {}
                }
            }
            waiting.extend(queued.keys().cloned());
            looks.push(Look {
                row: row.clone(),
                obs: live.obs.clone(),
                failures,
                // A hang is told of once, as stuck: but only what is told as
                // that, as its host may not be there to say what it is doing.
                alarms: fact.map_or_else(Vec::new, |f| {
                    let stuck = matches!(live.obs.phase, Phase::Stuck { .. });
                    let told = |a: &&Alarm| stuck && a.is_stall();
                    f.alarms.iter().filter(|a| !told(a)).cloned().collect()
                }),
                stray: false,
                queued,
            });
            lives.push((task, live));
        }
        let on_ledger: HashSet<&str> = ledger.iter().map(|r| r.session_id.as_str()).collect();
        for fact in seen.iter().flat_map(|s| s.facts.values()) {
            if let Some(row) = &fact.stray
                && !on_ledger.contains(row.session_id.as_str())
            {
                looks.push(stray(row, &fact.alarms));
            }
        }
        self.shared.often.store(often, Ordering::Relaxed);
        self.tell(&looks, now);

        let siblings: Vec<bool> = ledger
            .iter()
            .map(|row| {
                row.host == "claude"
                    && ledger
                        .iter()
                        .zip(&lives)
                        .any(|(other, (_, live))| live.busy && related(row, other))
            })
            .collect();
        self.deliveries.forget_all_but(&waiting);
        for ((task, live), sibling) in lives.iter_mut().zip(siblings) {
            let tracked = self.log.as_ref().and_then(|l| l.tracked(&task.session_id));
            let fact = seen.and_then(|s| s.facts.get(&task.session_id));
            fill(task, live, tracked, fact, unix(now));
            task.can = can(
                live,
                task.archived,
                task.queued.is_some(),
                sibling,
                task.resumes_agents,
            );
            let Some(queued) = &mut task.queued else {
                continue;
            };
            let ready = live.free == Free::Yes && !sibling;
            let turn = (&live.obs.turn_key, &live.reply);
            let looked = format!("{:?}", (live.free, sibling, turn, live.run));
            // Not even a try before then: the delivery looks for itself, and
            // could find the turn over a moment before this thread does.
            let settled = live.silent || tracked.is_some_and(|t| t.settled);
            let has_text = |l: &Log| l.has_text(&queued.op_id);
            if settled && self.log.as_ref().is_some_and(has_text) {
                let (id, told) = (&task.session_id, live.reply.clone());
                self.deliveries
                    .start(id, &queued.op_id, looked, ready, told);
            }
            if let Some((by, other)) = self.deliveries.blocked.get(&queued.op_id) {
                (queued.blocked_by, queued.other) = (*by, other.clone());
            }
        }
        let (mut archived, mut tasks): (Vec<Task>, Vec<Task>) = lives
            .into_iter()
            .map(|(task, _)| task)
            .partition(|t| t.archived && t.queued.is_none());
        archived.sort_by_key(|t| std::cmp::Reverse(t.since));
        self.cut = archived.len().saturating_sub(ARCHIVED_MAX);
        archived.truncate(ARCHIVED_MAX);
        tasks.extend(archived);
        tasks.sort_by_key(|t| t.task);
        self.tasks = tasks;
    }

    /// Write what is new. Until it can be, nothing is told or forgotten.
    fn tell(&mut self, looks: &[Look], now: SystemTime) {
        if self.log.is_none() {
            let ledger = self.store.ledger_path();
            let dir = ledger.parent().unwrap_or(Path::new("."));
            let opened = self
                .store
                .cutover_at()
                .and_then(|cutover| Log::open(dir, cutover, unix(now)));
            self.log = self.report("读事件和提醒状态", opened);
        }
        if let Some(mut log) = self.log.take() {
            let step = log.step(looks, unix_ms(now));
            self.report("写事件", step);
            self.log = Some(log);
        }
    }

    fn publish_calibration(&mut self, poll: Option<&Poll>, seen: Option<&Seen>, now: SystemTime) {
        let mut cal = Calibration::default();
        if let (Some(poll), Some(seen)) = (poll.filter(|p| fresh(p.at, now)), seen) {
            cal.at = Some(poll.at);
            for (id, _) in seen.facts.iter().filter(|(_, f)| f.claude) {
                let Some(session) = poll.sessions.get(id) else {
                    continue;
                };
                let turn = match self.turns.get(id) {
                    Some(turn) => turn.clone(),
                    None => self.turn_of(id, Some(session)),
                };
                let phase = self.phase_of(session, &turn, poll);
                if let Some(pose) = pose(&phase, session, &turn) {
                    let wrote = turn
                        .last_write
                        .map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
                    cal.poses.insert(id.clone(), (pose, wrote));
                }
            }
        }
        *lock(&self.shared.cal) = Arc::new(cal);
    }

    fn write_snapshot(&mut self, seen: &Seen) {
        let mut agents = seen.agents.clone();
        for agent in agents.iter_mut().filter(|a| a.parent.is_none()) {
            if let Some(task) = self.tasks.iter().find(|t| t.session_id == agent.session_id) {
                agent.task_ref = Some(task.task).filter(|n| *n > 0);
                agent.background = task.background;
            }
        }
        let snap = Snapshot {
            agents,
            tasks: self.tasks.clone(),
            truncated: (self.cut > 0).then(|| Truncated {
                archived: self.cut,
                ..Truncated::default()
            }),
        };
        // Rewritten at least this often even when unchanged: the bridge reads
        // a file that stops being touched as an office that stopped running.
        let beat = self.written_at.is_none_or(|at| at.elapsed() >= HEARTBEAT);
        let last = if beat { None } else { self.last.as_deref() };
        let wrote = write_if_changed(&self.store.snapshot_path(), &snap, last);
        if let Some(Some(body)) = self.report("写远程状态", wrote) {
            self.last = Some(body);
            self.written_at = Some(Instant::now());
        }
    }
}

fn is_alive(run: &OpRun) -> bool {
    pixtuoid_core::source::pid_start_marker(run.pid) == Some(run.start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atomic::tests::scratch;
    use crate::events::{Kind, OfficeEvent};
    use crate::store::{QueuedMessage, StopSnapshot, TaskKey, append_jsonl, find_task, read_jsonl};
    use pixtuoid_core::Reducer;
    use pixtuoid_core::source::{AgentEvent, Transport};
    use serde_json::json;

    const OP: &str = "00000000-0000-4000-8000-000000000001";
    const OP2: &str = "00000000-0000-4000-8000-000000000002";

    type Turns = Arc<Mutex<HashMap<String, Turn>>>;

    /// The worker thread's side of an office, run by hand, with a clock and a
    /// `claude` of the test's own. `claude_state::phase` is the real one.
    struct Room {
        dir: PathBuf,
        desk: Desk,
        turns: Turns,
        sessions: HashMap<String, Session>,
        facts: HashMap<String, Fact>,
        agents: Vec<Agent>,
        now: SystemTime,
        /// Ticks since `claude` last answered; it does every ten.
        since_poll: u32,
        answers: bool,
        /// How long the events were, and how many, when last checked.
        told: (u64, usize),
    }

    fn desk(dir: &Path, turns: &Turns, exe: PathBuf) -> Desk {
        let (turns, written) = (Arc::clone(turns), Arc::clone(turns));
        let dsh = dir.join("dsh");
        Desk::new(
            Arc::default(),
            Store::at(dir),
            Outside {
                exe,
                dsh_logs: Some(dsh),
                inspect: Box::new(move |_, id, _| {
                    lock(&turns).get(id).cloned().unwrap_or_default()
                }),
                written: Box::new(move |_, id| {
                    let wrote = lock(&written).get(id).and_then(|t| t.last_write);
                    Ok(wrote.map(|ms| UNIX_EPOCH + Duration::from_millis(ms)))
                }),
            },
        )
    }

    impl Drop for Room {
        fn drop(&mut self) {
            // One started just now may not have got to its first line yet.
            let _ = std::fs::write(self.dir.join("closed"), "");
            let _ = std::fs::write(self.dir.join("go"), "");
            let start = Instant::now();
            while !self.desk.deliveries.out.is_empty() && start.elapsed() < Duration::from_secs(30)
            {
                std::thread::sleep(Duration::from_millis(20));
                self.desk.deliveries.land();
            }
            close(&self.dir);
            let out = &self.desk.deliveries.out;
            assert!(out.is_empty() || std::thread::panicking(), "{out:?}");
        }
    }

    impl Room {
        fn new(name: &str) -> Self {
            let dir = scratch(&format!("desk-{name}"));
            let turns = Turns::default();
            let desk = desk(&dir, &turns, dir.join("no-program"));
            Self {
                dir,
                desk,
                turns,
                sessions: HashMap::new(),
                facts: HashMap::new(),
                agents: Vec::new(),
                // Whole seconds, past everything the store dates by its own clock.
                now: UNIX_EPOCH + Duration::from_secs(crate::store::now() + 100),
                since_poll: 0,
                answers: true,
                told: (0, 0),
            }
        }

        /// Its owner answers an event by the turn it names, which is refused
        /// unless the snapshot names the same one.
        fn check_turns(&mut self) {
            let path = self.dir.join("events.jsonl");
            let len = std::fs::metadata(&path).map_or(0, |m| m.len());
            if len == self.told.0 {
                return;
            }
            let Ok(events) = read_jsonl::<OfficeEvent>(&path) else {
                return;
            };
            for e in events.iter().skip(self.told.1) {
                let tasks = &self.desk.tasks;
                if let Some(task) = tasks.iter().find(|t| t.session_id == e.session_id) {
                    assert!(e.turn >= 1 && e.turn == task.turn, "{} != {e:?}", task.turn);
                }
            }
            self.told = (len, events.len());
        }

        fn dispatched(&self, host: &str, sid: &str, lineage: &[&str]) {
            let row = LedgerRow {
                lineage: lineage.iter().map(|id| (*id).to_owned()).collect(),
                copy_of: lineage.last().map(|id| (*id).to_owned()),
                ..LedgerRow::new(sid, host, "backend", "/abs", "写接口")
            };
            Store::at(&self.dir).append_ledger(row).unwrap();
        }

        fn claude(name: &str) -> Self {
            let room = Self::new(name);
            room.dispatched("claude", "sid", &[]);
            room
        }

        /// What `claude agents` says of `sid` from the next answer on.
        fn cli(&mut self, sid: &str, fields: Value) {
            let mut row = json!({"id": "abc", "sessionId": sid, "kind": "background"});
            for (key, value) in fields.as_object().unwrap() {
                row[key] = value.clone();
            }
            let parsed = claude_cli::parse_sessions(&json!([row]).to_string()).unwrap();
            self.sessions
                .insert(sid.to_owned(), parsed.into_iter().next().unwrap());
            self.since_poll = 0;
        }

        fn turn(&self, sid: &str, turn: Turn) {
            lock(&self.turns).insert(sid.to_owned(), turn);
        }

        fn run(&mut self, secs: u32) {
            for _ in 0..secs {
                if self.since_poll == 0 && self.answers {
                    *lock(&self.desk.shared.poll) = Some(Arc::new(Poll {
                        at: self.now,
                        sessions: self.sessions.clone(),
                    }));
                }
                self.since_poll = (self.since_poll + 1) % 10;
                *lock(&self.desk.shared.seen) = Some(Arc::new(Seen {
                    at: Instant::now(),
                    agents: self.agents.clone(),
                    facts: self.facts.clone(),
                    waiting: false,
                }));
                self.desk.tick(self.now);
                self.check_turns();
                self.now += Duration::from_secs(1);
            }
        }

        fn restart(&mut self) {
            let exe = self.desk.deliveries.exe.clone();
            self.desk = desk(&self.dir, &self.turns, exe);
            self.since_poll = 0;
        }

        /// The operation log as the CLI writes it, `at` seconds from now.
        fn op(&self, kind: OpKind, phase: OpPhase, op_id: &str, more: OpRow) {
            let row = OpRow {
                op_id: op_id.to_owned(),
                kind,
                phase,
                ..more
            };
            append_jsonl(&self.dir.join("ops.jsonl"), &[row], true).unwrap();
        }

        fn row(&self) -> OpRow {
            OpRow {
                v: 1,
                at: unix(self.now),
                op_id: OP.into(),
                kind: OpKind::Say,
                phase: OpPhase::Begin,
                session_id: Some("sid".into()),
                fp: "fp".into(),
                run: None,
                before: None,
                copies: Vec::new(),
                receipt: None,
            }
        }

        fn begin(&self, kind: OpKind, before: StopSnapshot) {
            let before = Some(before);
            let more = OpRow {
                before,
                ..self.row()
            };
            self.op(kind, OpPhase::Begin, OP, more);
        }

        fn end(&self, kind: OpKind, receipt: Value) {
            let more = OpRow {
                receipt: Some(receipt),
                ..self.row()
            };
            self.op(kind, OpPhase::End, OP, more);
        }

        fn queue(&self, op_id: &str, sid: &str, text: &str) {
            let message = QueuedMessage {
                v: 1,
                op_id: op_id.into(),
                session_id: sid.into(),
                text: text.into(),
                turn_key: None,
                question_key: None,
            };
            let queue = self.dir.join("queue");
            std::fs::create_dir_all(&queue).unwrap();
            let body = serde_json::to_vec(&message).unwrap();
            std::fs::write(queue.join(format!("{op_id}.json")), body).unwrap();
            let more = OpRow {
                session_id: Some(sid.into()),
                receipt: Some(json!({"ok":true,"queued":true,"blocked_by":"busy","other":null})),
                ..self.row()
            };
            self.op(OpKind::Say, OpPhase::Queued, op_id, more);
        }

        fn events(&self) -> Vec<OfficeEvent> {
            read_jsonl(&self.dir.join("events.jsonl")).unwrap()
        }

        fn ids(&self) -> Vec<String> {
            let events = self.events();
            events.iter().map(|e| e.id.replace("sid:", "")).collect()
        }

        /// As `tasks --json` and the bridge get it: through the file.
        fn task(&self, sid: &str) -> Task {
            let key = |t: &&Task| t.session_id == sid;
            self.tasks().iter().find(key).expect(sid).clone()
        }

        fn tasks(&self) -> Vec<Task> {
            serde_json::from_value(self.snapshot()["tasks"].clone()).unwrap()
        }

        fn snapshot(&self) -> Value {
            let text = std::fs::read(self.dir.join("remote-state.json")).unwrap();
            serde_json::from_slice(&text).unwrap()
        }
    }

    fn turn(key: u64, reply: &str) -> Turn {
        Turn {
            turn_key: Some(key.to_string()),
            ended: Known::Yes,
            question: claude_state::question_in(reply).map(Text::new),
            reply: Some(Text::new(reply)).filter(|r| !r.text.is_empty()),
            shells: Known::No,
            agents: Known::No,
            agents_running: Known::No,
            recorded_agents: Known::No,
            last_write: Some(key + 1000),
            transcript_at: Some(100),
            ..Turn::default()
        }
    }

    fn mid_turn(key: u64) -> Turn {
        Turn {
            ended: Known::No,
            ..turn(key, "")
        }
    }

    fn hooked(hook: Hook, hook_at: SystemTime) -> Fact {
        Fact {
            hook,
            hook_at,
            stuck: None,
            group: TaskGroup::Idle,
            claude: true,
            asks: None,
            summarizing: false,
            alarms: Vec::new(),
            stray: None,
        }
    }

    const BUSY: &str = r#"{"status":"busy","state":"working","pid":10}"#;
    const IDLE: &str = r#"{"status":"idle","state":"done","pid":10}"#;

    fn cli(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    /// From what `claude` and its transcript say to what is pushed: three
    /// turns tell three results and three questions tell three waits. Neither
    /// the flips of a busy session nor three restarts add one, and what
    /// changed while the window was down is told once.
    #[test]
    fn a_claude_task_is_told_once_per_turn_and_wait_across_restarts() {
        let mut room = Room::claude("replay");
        for key in 1..=3 {
            let key = key * 100_000;
            room.cli("sid", cli(BUSY));
            room.turn("sid", mid_turn(key));
            room.run(12);
            for _ in 0..20 {
                room.turn("sid", turn(key, "查完了。\n\n问：红还是蓝"));
                room.run(2);
                room.turn("sid", mid_turn(key));
                room.run(2);
            }
            room.turn("sid", turn(key, "查完了。\n\n问：红还是蓝"));
            room.run(5);
            room.restart();
            room.turn("sid", mid_turn(key + 1));
            room.run(12);
            room.cli("sid", cli(IDLE));
            room.turn("sid", turn(key + 1, "改好了"));
            room.run(10);
            room.restart();
            room.run(10);
        }
        let want: Vec<String> = (0..3)
            .flat_map(|i| {
                [
                    format!("t{}:waiting:1", 2 * i + 1),
                    format!("t{}:result:1", 2 * i + 2),
                ]
            })
            .collect();
        assert_eq!(room.ids(), want);
        assert_eq!(room.events()[0].text, "问：红还是蓝");

        // Down while it was told something, finished it, and then asked.
        room.now += Duration::from_secs(4000);
        room.restart();
        room.turn("sid", turn(900_000, "这轮也好了"));
        room.run(10);
        room.now += Duration::from_secs(4000);
        room.restart();
        room.turn("sid", turn(950_000, "问：发布吗"));
        room.run(10);
        assert_eq!(room.ids()[6..], ["t7:result:1", "t8:waiting:1"]);
    }

    /// An agent asks while its subagents still run. Filed as working, the
    /// question would go unanswered. Once the CLI too says its turn is over, a
    /// reply is typed into its running process: at once, cutting none off.
    #[test]
    fn a_question_with_subagents_running_waits_and_takes_a_reply_once_over() {
        let mut room = Room::claude("helpers");
        let asking = |q: &str| Turn {
            agents: Known::Yes,
            agents_running: Known::Yes,
            ..turn(100, q)
        };
        room.cli("sid", cli(BUSY));
        room.turn("sid", asking("问：红还是蓝"));
        room.run(5);
        let task = room.task("sid");
        assert_eq!(
            (task.group, task.wait),
            (TaskGroup::Waiting, Some(WaitKind::Reply))
        );
        assert_eq!(
            (task.text.as_str(), task.background),
            ("问：红还是蓝", true)
        );
        assert_eq!(task.run, RunState::Running);
        assert_eq!(
            task.can,
            [
                Action::Queue,
                Action::Stop,
                Action::Redirect,
                Action::Finish
            ]
        );
        room.cli(
            "sid",
            cli(r#"{"status":"busy","state":"blocked","pid":10}"#),
        );
        room.run(1);
        assert_eq!(
            room.task("sid").can,
            [
                Action::Say,
                Action::Stop,
                Action::Redirect,
                Action::Finish
            ]
        );
        room.cli("sid", cli(BUSY));
        // A subagent reports, and the question is put again word for word.
        let reporting = Turn {
            agents: Known::Yes,
            agents_running: Known::Yes,
            ..mid_turn(100)
        };
        room.turn("sid", reporting);
        room.run(40);
        assert_eq!(room.task("sid").group, TaskGroup::Working);
        room.turn("sid", asking("又一个做完了。\n\n问：红还是蓝"));
        room.run(5);
        assert_eq!(room.ids(), ["t1:waiting:1"]);
        room.turn("sid", asking("问：大还是小"));
        room.run(5);
        assert_eq!(room.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        // All of them over: the same question can now be answered outright.
        room.cli(
            "sid",
            cli(r#"{"status":"idle","state":"blocked","pid":10}"#),
        );
        room.turn("sid", turn(100, "问：大还是小"));
        room.run(5);
        assert_eq!(
            room.task("sid").can,
            [Action::Say, Action::Stop, Action::Finish]
        );
        assert_eq!(room.ids().len(), 2);
    }

    /// What a session left running after its turn is not a finished task. A
    /// reply is typed in beside it, so not knowing whether anything runs does
    /// not hold the reply back: a dev server left running would hold it for
    /// good.
    #[test]
    fn background_work_is_working_and_not_knowing_does_not_hold_a_reply() {
        let mut room = Room::claude("shells");
        room.cli("sid", cli(r#"{"status":"busy","state":"done","pid":10}"#));
        let shell = Turn {
            shells: Known::Yes,
            ..turn(100, "在等测试跑完")
        };
        room.turn("sid", shell);
        room.run(30);
        let task = room.task("sid");
        assert_eq!((task.group, task.background), (TaskGroup::Working, true));
        assert!(room.ids().is_empty());
        for unsure in ["shells", "agents"] {
            room.cli("sid", cli(IDLE));
            let mut t = turn(100, "问：继续吗");
            match unsure {
                "shells" => t.shells = Known::Unsure,
                _ => (t.agents, t.agents_running) = (Known::Unsure, Known::Unsure),
            }
            room.turn("sid", t);
            room.run(1);
            let can = room.task("sid").can;
            assert!(
                can.contains(&Action::Say) && !can.contains(&Action::Queue),
                "{unsure}"
            );
        }
    }

    /// A subagent that failed, or whose end was never written down, may come
    /// back when its session is woken, so its owner has to be asked. But it is
    /// not at work. Shown as if it were, the session would look busy for good:
    /// no result, no reply, and a queue that is refused.
    #[test]
    fn subagents_that_may_come_back_are_asked_about_and_are_not_at_work() {
        for (i, agents) in [Known::Yes, Known::Unsure].into_iter().enumerate() {
            let mut room = Room::claude(&format!("may-come-back-{i}"));
            let left = |running: Known| Turn {
                agents,
                recorded_agents: agents,
                agents_running: running,
                ..turn(100, "改好了")
            };
            room.cli("sid", cli(IDLE));
            room.turn("sid", left(Known::No));
            room.run(10);
            let task = room.task("sid");
            assert_eq!((task.background, task.resumes_agents), (false, true));
            assert_eq!(
                task.can,
                [Action::Say, Action::Stop, Action::Redirect, Action::Finish]
            );
            assert_eq!(room.ids(), ["t1:result:1"], "{agents:?}");

            for (running, background) in [(Known::Yes, true), (Known::Unsure, false)] {
                room.turn("sid", left(running));
                room.run(1);
                let task = room.task("sid");
                assert_eq!(task.background, background, "{running:?}");
                // Typed into the running process, a reply wakes nothing.
                assert!(task.can.contains(&Action::Say), "{running:?}");
                assert!(!task.can.contains(&Action::Queue), "{running:?}");
            }
            // Nor does it cut off a command still at work.
            let shell = Turn {
                shells: Known::Yes,
                ..left(Known::No)
            };
            room.turn("sid", shell);
            room.run(1);
            let task = room.task("sid");
            assert!(task.background && task.can.contains(&Action::Say));
            // Down, it has nothing a reply could cut off, whatever its records
            // say: they may never hear of a command's end.
            room.cli("sid", cli(r#"{"state":"stopped"}"#));
            room.turn(
                "sid",
                Turn {
                    shells: Known::Yes,
                    ..left(Known::Yes)
                },
            );
            room.run(1);
            let task = room.task("sid");
            assert_eq!((task.background, task.resumes_agents), (false, true));
            assert_eq!(task.can, [Action::Say, Action::Finish]);
        }
    }

    /// For its first seconds a subagent is in no list of what is running, and
    /// only the session's `busy` shows it. Told then, the result is of work
    /// that has only just begun.
    #[test]
    fn a_result_is_told_once_the_subagents_have_ended_and_not_as_they_start() {
        let mut room = Room::claude("agents-start");
        let with = |running: Known| Turn {
            agents: Known::Yes,
            recorded_agents: Known::Yes,
            agents_running: running,
            ..turn(100, "都交给子代理了")
        };
        for state in ["done", "working"] {
            let busy = format!(r#"{{"status":"busy","state":"{state}","pid":10}}"#);
            for (running, secs) in [(Known::Unsure, 5), (Known::No, 10), (Known::Yes, 60)] {
                room.cli("sid", cli(&busy));
                room.turn("sid", with(running));
                room.run(secs);
                assert!(room.ids().is_empty(), "{state} {running:?}");
                assert_eq!(room.task("sid").group, TaskGroup::Working);
            }
        }
        // One of them never wrote that it ended: it only may come back.
        room.cli("sid", cli(IDLE));
        room.turn("sid", with(Known::No));
        room.run(5);
        assert!(room.ids().is_empty(), "idle for less than five seconds");
        room.run(1);
        assert_eq!(room.ids(), ["t1:result:1"]);
        room.run(60);
        room.restart();
        room.run(20);
        assert_eq!(room.ids(), ["t1:result:1"]);
        let task = room.task("sid");
        assert!(task.resumes_agents && task.can.contains(&Action::Say));
    }

    /// That nothing is at work can take half a minute of silence to tell, with
    /// no file changing meanwhile. Waiting for one to change, the page would
    /// go on refusing a reply, and a queued one would stay for good.
    #[cfg(unix)]
    #[test]
    fn time_alone_updates_the_snapshot_and_tries_a_queued_message_again() {
        let busy = r#"echo '{"ok":true,"op":"deliver","queued":true,"blocked_by":"background","other":null}'"#;
        let mut room = idle_with("quiet", busy);
        let quiet_at = room.now + Duration::from_secs(30);
        let clock = Arc::new(Mutex::new(room.now));
        let now = Arc::clone(&clock);
        room.desk.outside.inspect = Box::new(move |_, _, _| Turn {
            ended: if *lock(&now) < quiet_at {
                Known::Unsure
            } else {
                Known::Yes
            },
            ..turn(100, "改好了")
        });
        let can_say = |room: &mut Room, secs: u32| {
            for _ in 0..secs {
                *lock(&clock) = room.now;
                room.run(1);
            }
            room.task("sid").can.contains(&Action::Say)
        };
        assert!(!can_say(&mut room, 30));
        assert!(can_say(&mut room, 2));
        // The turn now over is told first: before that nothing is sent.
        room.run(10);

        // Nor does a look that stays the same end the tries.
        room.queue(OP, "sid", "选蓝色");
        for n in 1..=3 {
            due(&mut room);
            can_say(&mut room, 1);
            until(&mut room, "the try", |r| r.desk.deliveries.out.is_empty());
            assert_eq!(calls(&room, "say --deliver"), n);
        }
    }

    /// Blocked with no question to show still needs its owner. Inventing the
    /// question would have them answer something nobody asked.
    #[test]
    fn a_blocked_session_without_a_question_shows_its_own_words() {
        let mut room = Room::claude("blocked");
        room.cli(
            "sid",
            cli(r#"{"status":"idle","state":"blocked","pid":10}"#),
        );
        room.turn("sid", turn(100, "缺少访问权限"));
        room.run(5);
        assert_eq!(room.events()[0].text, "需要你处理\n缺少访问权限");
        assert_eq!(room.events()[0].kind, Kind::Waiting);
        // Its process is gone, which neither answers it nor stops it.
        room.cli("sid", cli(r#"{"state":"blocked"}"#));
        room.run(200);
        let task = room.task("sid");
        assert_eq!(
            (task.group, task.run),
            (TaskGroup::Waiting, RunState::Unknown)
        );
        assert!(task.text.contains("缺少访问权限"));
        assert_eq!(
            task.can,
            [Action::Say, Action::Stop, Action::Redirect, Action::Finish]
        );
        assert_eq!(room.ids().len(), 1);
    }

    /// A session left alone ends its process after eight hours: one that asked
    /// is then blocked, one that finished is done. Its owner reads the
    /// question the next morning. Refused then, they cannot answer at all; and
    /// told again, or of a crash, they are woken by nothing.
    #[test]
    fn an_idle_session_whose_process_ended_still_takes_an_answer_and_tells_nothing() {
        for (name, state, reply, told, offered) in [
            (
                "asked",
                "blocked",
                "查完了。\n\n问：红还是蓝",
                "t1:waiting:1",
                vec![Action::Say, Action::Stop, Action::Redirect, Action::Finish],
            ),
            (
                "blocked",
                "blocked",
                "缺少访问权限",
                "t1:waiting:1",
                vec![Action::Say, Action::Stop, Action::Redirect, Action::Finish],
            ),
            (
                // Seen of a real one: the CLI may call a turn done that ended
                // on a question all the same.
                "asked-but-done",
                "done",
                "查完了。\n\n问：红还是蓝",
                "t1:waiting:1",
                vec![Action::Say, Action::Finish],
            ),
            (
                "done",
                "done",
                "改好了",
                "t1:result:1",
                vec![Action::Say, Action::Finish],
            ),
        ] {
            let mut room = Room::claude(&format!("asleep-{name}"));
            room.cli("sid", json!({"status":"idle","state":state,"pid":10}));
            room.turn("sid", turn(100, reply));
            room.run(10);
            assert_eq!(room.ids(), [told], "{name}");
            let before = room.task("sid");
            let waits = told.contains("waiting");
            assert_eq!(before.group == TaskGroup::Waiting, waits, "{name}");
            assert_eq!(before.wait.is_some(), waits, "{name}");
            assert_eq!(
                before.can,
                [Action::Say, Action::Stop, Action::Finish],
                "{name}"
            );
            // Its last lines were written now, and nothing can tell any more
            // what had been in flight.
            room.now += Duration::from_secs(8 * 60 * 60);
            room.cli("sid", json!({"state":state}));
            let ended = Turn {
                agents: Known::Unsure,
                agents_running: Known::Unsure,
                last_write: Some(unix(room.now) * 1000),
                ..turn(100, reply)
            };
            room.turn("sid", ended);
            // Past the minute after which a working one has crashed.
            for _ in 0..3 {
                room.run(100);
                assert_eq!(room.ids(), [told], "{name}");
                let task = room.task("sid");
                assert_eq!(task.can, offered, "{name}");
                assert_eq!((task.text, task.turn), (before.text.clone(), 1), "{name}");
                assert_eq!(task.outcome, before.outcome, "{name}");
                assert!(!task.background && task.run != RunState::Running);
                let run = match state {
                    "blocked" => RunState::Unknown,
                    _ => RunState::Exited,
                };
                assert_eq!(task.run, run, "{name}");
                assert_eq!(task.group == TaskGroup::Waiting, waits, "{name}");
                assert_eq!(task.wait, before.wait, "{name}");
                room.restart();
            }
        }
        // An old command would be left at work by the stop before a redirect.
        // It is no reason to refuse an answer.
        for shells in [Known::Yes, Known::Unsure] {
            for (state, ask, offered) in [
                (
                    "blocked",
                    false,
                    vec![Action::Say, Action::Stop, Action::Finish],
                ),
                (
                    "blocked",
                    true,
                    vec![Action::Queue, Action::Stop, Action::Finish],
                ),
                (
                    "working",
                    false,
                    vec![Action::Queue, Action::Stop, Action::Finish],
                ),
                ("done", false, vec![Action::Say, Action::Finish]),
            ] {
                let mut room = Room::claude("asleep-shells");
                room.cli("sid", json!({"state":state}));
                let left = Turn {
                    shells,
                    ask: ask.then(self::ask),
                    ..turn(100, "问：红还是蓝")
                };
                room.turn("sid", left);
                room.run(1);
                let what = format!("{state} {ask} {shells:?}");
                assert_eq!(room.task("sid").can, offered, "{what}");
            }
        }
    }

    /// What five real sessions ended on, in made-up words: `last-prompt`, at
    /// times `data-flow-records`, then `cost-state`. Read as activity, the
    /// question would be gone by the morning, or be told once more.
    #[test]
    fn what_an_ended_process_writes_last_is_not_activity() {
        let human = json!({"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:01.000Z",
            "origin":{"kind":"human"},"message":{"content":"选个颜色"}});
        let says = |text: &str| {
            json!({"type":"assistant","message":{"id":"m1","content":[
                {"type":"text","text":text}]}})
        };
        let asks = json!({"type":"assistant","message":{"id":"m2","content":[
            {"type":"tool_use","id":"ask-1","name":"AskUserQuestion","input":{"questions":[
                {"question":"用哪种颜色？","options":[{"label":"红"}]}]}}]}});
        let launched = json!({"type":"user","toolUseResult":{"status":"async_launched",
            "isAsync":true,"agentId":"a1"},"message":{"content":[
            {"type":"tool_result","tool_use_id":"t1"}]}});
        let over = json!({"type":"system","subtype":"turn_duration"});
        let end = |kind: &str| json!({"type":kind,"sessionId":"s","lastPrompt":"选个颜色"});
        let tails = [
            vec![end("last-prompt"), end("cost-state")],
            vec![
                end("last-prompt"),
                end("data-flow-records"),
                end("cost-state"),
            ],
        ];
        let dir = scratch("asleep-tail");
        for (i, before) in [
            vec![
                human.clone(),
                says("查完了。\n\n问：红还是蓝"),
                over.clone(),
            ],
            vec![human.clone(), says("改好了"), over.clone()],
            vec![human.clone(), launched, says("交给子代理了"), over],
            vec![human, asks],
        ]
        .into_iter()
        .enumerate()
        {
            for (j, tail) in tails.iter().enumerate() {
                let path = dir.join(format!("{i}-{j}.jsonl"));
                let write = |lines: &[Value]| {
                    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
                    std::fs::write(&path, text).unwrap();
                };
                let read = || Turn {
                    last_write: None,
                    transcript_at: None,
                    ..claude_state::inspect_log(&path)
                };
                write(&before);
                let awake = read();
                assert!(awake.turn_key.is_some(), "{i}");
                assert!(awake.reply.is_some() || awake.ask.is_some(), "{i}");
                // As it happens: added to the file already read...
                let all = [&before[..], &tail[..]].concat();
                write(&all);
                assert_eq!(read(), awake, "{i} {j}");
                // ...and read whole by the next window.
                let fresh = dir.join(format!("fresh-{i}-{j}.jsonl"));
                std::fs::copy(&path, &fresh).unwrap();
                let whole = Turn {
                    last_write: None,
                    transcript_at: None,
                    ..claude_state::inspect_log(&fresh)
                };
                assert_eq!(whole, awake, "{i} {j}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Its question in the CLI's own form can only be chosen on the Mac, or
    /// given up for a redirect. A reply would be refused.
    #[test]
    fn a_native_question_left_by_an_ended_process_takes_no_reply() {
        let mut room = Room::claude("asleep-ask");
        let asking = Turn {
            ask: Some(ask()),
            ..mid_turn(100)
        };
        room.cli(
            "sid",
            json!({"status":"waiting","waitingFor":"input needed","state":"blocked","pid":10}),
        );
        room.turn("sid", asking);
        room.run(10);
        room.now += Duration::from_secs(8 * 60 * 60);
        room.cli("sid", json!({"state":"blocked"}));
        for _ in 0..2 {
            room.run(100);
            assert_eq!(room.ids(), ["t1:waiting:1"]);
            let task = room.task("sid");
            assert_eq!((task.ask, task.run), (Some(ask()), RunState::Unknown));
            assert_eq!(
                task.can,
                [
                    Action::Queue,
                    Action::Stop,
                    Action::Redirect,
                    Action::Finish
                ]
            );
            room.restart();
        }
    }

    /// The page offers what this says, and the CLI answers by `takes`. Apart,
    /// the page offers a reply that is refused, or hides one that would work.
    #[test]
    fn a_reply_is_offered_exactly_when_the_cli_would_take_it() {
        let known = [Known::Yes, Known::No, Known::Unsure];
        let ops = SessionOps::default();
        let (mut now, mut later) = (0, 0);
        for pid in [json!(10), json!(null), json!("10")] {
            for status in [
                json!("idle"),
                json!("busy"),
                json!("waiting"),
                json!("new"),
                json!(null),
                json!(1),
            ] {
                for state in [
                    json!("done"),
                    json!("blocked"),
                    json!("working"),
                    json!("stopped"),
                    json!("new"),
                    json!(null),
                    json!(1),
                ] {
                    let row = json!([{"id":"abc","sessionId":"sid","kind":"background",
                        "status":status,"state":state,"pid":pid}]);
                    let session = claude_cli::parse_sessions(&row.to_string())
                        .unwrap()
                        .remove(0);
                    for (i, ended) in known.iter().enumerate() {
                        for (j, shells) in known.iter().enumerate() {
                            for (k, running) in known.iter().enumerate() {
                                for asks in [false, true] {
                                    let turn = Turn {
                                        ended: *ended,
                                        shells: *shells,
                                        agents_running: *running,
                                        ask: asks.then(ask),
                                        ..turn(100, "好")
                                    };
                                    let takes = claude_state::takes(&session, &turn);
                                    let live = claude_live(&ClaudeLook {
                                        session: &session,
                                        turn: &turn,
                                        phase: claude_state::phase(&session, &turn, None),
                                        polled: SystemTime::now(),
                                        fact: None,
                                        ops: &ops,
                                        rows: &[],
                                    });
                                    let offered = can(&live, false, false, false, false);
                                    let what = format!("{row} {i}{j}{k} {asks} {takes:?}");
                                    // A background one is typed into, which
                                    // cuts nothing off.
                                    let takes_now = takes == Takes::Now
                                        || claude_state::types_in(&session, &turn);
                                    assert_eq!(offered.contains(&Action::Say), takes_now, "{what}");
                                    assert_eq!(
                                        offered.contains(&Action::Queue),
                                        !takes_now,
                                        "{what}"
                                    );
                                    *if takes_now { &mut now } else { &mut later } += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(now > 0 && later > 0, "{now} {later}");
        assert_eq!(now + later, 3 * 6 * 7 * 27 * 2);
    }

    fn ask() -> Ask {
        Ask {
            id: "ask-1".into(),
            questions: vec![crate::store::AskQuestion {
                header: "颜色".into(),
                question: "用哪种颜色？".into(),
                multi: false,
                options: vec![crate::store::AskOption {
                    label: "红".into(),
                    description: String::new(),
                }],
            }],
        }
    }

    /// The page offers the choices and the push lists them. After the answer
    /// both must drop it, or the owner answers a settled question.
    #[test]
    fn a_native_question_shows_its_choices_until_it_is_answered() {
        let mut room = Room::claude("ask");
        room.cli(
            "sid",
            cli(r#"{"status":"waiting","waitingFor":"input needed","state":"blocked","pid":10}"#),
        );
        let asking = Turn {
            ask: Some(ask()),
            ..mid_turn(100)
        };
        room.turn("sid", asking);
        room.run(5);
        let task = room.task("sid");
        assert_eq!(
            (task.wait, task.run),
            (Some(WaitKind::Prompt), RunState::Waiting)
        );
        assert_eq!(
            (task.ask, task.text.as_str()),
            (Some(ask()), "用哪种颜色？")
        );
        assert!(task.can.contains(&Action::Redirect) && !task.can.contains(&Action::Say));
        let event = room.events().pop().unwrap();
        assert_eq!((event.key.as_str(), event.ask), ("ask:ask-1", Some(ask())));
        room.cli("sid", cli(BUSY));
        room.turn("sid", mid_turn(100));
        room.run(1);
        let task = room.task("sid");
        assert_eq!(
            (task.wait, task.ask, task.group),
            (None, None, TaskGroup::Working)
        );
    }

    /// A permission prompt has no id, and the tool it is for tells two apart.
    #[test]
    fn a_permission_prompt_is_told_by_its_tool() {
        let mut room = Room::claude("permission");
        room.cli(
            "sid",
            cli(r#"{"status":"waiting","waitingFor":"permission prompt","state":"blocked","pid":10}"#),
        );
        let wants = |tool: &str| Turn {
            tool: Some(tool.into()),
            ..mid_turn(100)
        };
        room.turn("sid", wants("Bash cargo test"));
        room.run(5);
        // The window's own view of the tool is gone after a restart.
        room.restart();
        room.run(5);
        room.turn("sid", wants("Edit main.rs"));
        room.run(5);
        let texts: Vec<String> = room.events().into_iter().map(|e| e.text).collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[0].ends_with("Bash cargo test") && texts[1].ends_with("Edit main.rs"));
    }

    fn stopped_at(key: u64, state: &str) -> StopSnapshot {
        StopSnapshot {
            state: Some(state.into()),
            turn_key: Some(key.to_string()),
            unfinished_agents: Some(false),
            ..StopSnapshot::default()
        }
    }

    /// The daemon and our own replies stop sessions too. "You stopped it" is
    /// only for what someone did stop; a reply that failed half way has to
    /// leave the question where it was, and say that it failed.
    #[test]
    fn only_a_real_stop_is_told_as_one_and_says_where_it_came_from() {
        let ok = json!({"ok":true});
        let failed = json!({"ok":false,"code":"wake_failed","retry":"check","error":"唤醒失败"});
        let cases = [
            ("local", None, None, Some(StoppedBy::Local)),
            (
                "stop",
                Some(OpKind::Stop),
                Some(&ok),
                Some(StoppedBy::Remote),
            ),
            (
                "finish",
                Some(OpKind::Finish),
                Some(&ok),
                Some(StoppedBy::Remote),
            ),
            (
                "redirect",
                Some(OpKind::Redirect),
                Some(&failed),
                Some(StoppedBy::Remote),
            ),
            ("say", Some(OpKind::Say), Some(&failed), None),
            ("cut-off-say", Some(OpKind::Say), None, None),
            (
                "after-say",
                Some(OpKind::Say),
                Some(&ok),
                Some(StoppedBy::Local),
            ),
        ];
        for (name, kind, receipt, by) in cases {
            let mut room = Room::claude(&format!("stopped-{name}"));
            room.cli(
                "sid",
                cli(r#"{"status":"idle","state":"blocked","pid":10}"#),
            );
            room.turn("sid", turn(100, "问：红还是蓝"));
            room.run(5);
            assert_eq!(room.ids(), ["t1:waiting:1"]);
            if let Some(kind) = kind {
                room.begin(kind, stopped_at(100, "blocked"));
            }
            if let (Some(kind), Some(receipt)) = (kind, receipt) {
                room.end(kind, receipt.clone());
            }
            room.now += Duration::from_secs(2);
            room.cli("sid", cli(r#"{"state":"stopped"}"#));
            room.run(20);
            let task = room.task("sid");
            let told = room.events().split_off(1);
            assert_eq!(told.len(), 1, "{name}: {told:?}");
            match by {
                Some(_) => {
                    assert_eq!((told[0].kind, told[0].by), (Kind::Result, by), "{name}");
                    assert_eq!(told[0].outcome, Some(Outcome::Stopped), "{name}");
                    assert_eq!((task.outcome, task.by), (Some(Outcome::Stopped), by));
                    assert_eq!(
                        (task.run, task.group),
                        (RunState::Stopped, TaskGroup::Ended)
                    );
                    assert_eq!(task.archived, name == "finish");
                }
                None => {
                    assert_eq!(told[0].kind, Kind::Stuck, "{name}");
                    assert_eq!(told[0].key, format!("say:{OP}"));
                    assert!(told[0].text.contains("续聊失败"), "{}", told[0].text);
                    assert_eq!(
                        (task.outcome, task.group),
                        (None, TaskGroup::Waiting),
                        "{name}"
                    );
                    assert_eq!(task.text, "问：红还是蓝");
                }
            }
            room.restart();
            room.run(40);
            assert_eq!(room.ids().len(), 2, "{name}");
        }
    }

    /// A stop recorded long ago says nothing about one made on the Mac after
    /// the session had been taken up there again.
    #[test]
    fn a_stop_after_a_newer_message_on_the_mac_is_not_the_old_remote_one() {
        let mut room = Room::claude("stopped-again");
        room.begin(OpKind::Stop, stopped_at(100, "working"));
        room.end(OpKind::Stop, json!({"ok":true}));
        let later = (unix(room.now) + 50) * 1000;
        room.now += Duration::from_secs(60);
        room.cli("sid", cli(r#"{"state":"stopped"}"#));
        room.turn("sid", mid_turn(later));
        room.run(10);
        assert_eq!(room.events()[0].by, Some(StoppedBy::Local));
    }

    /// A reply stops its session and wakes it again. An answer from in
    /// between, seen during it or just after, must not be taken for a stop,
    /// and idle is how a stopped session that was done stays.
    #[test]
    fn an_operation_under_way_or_newer_than_the_answer_tells_nothing() {
        let mut room = Room::claude("under-way");
        room.cli("sid", cli(IDLE));
        room.turn("sid", turn(100, "改好了"));
        room.run(10);
        assert_eq!(room.ids(), ["t1:result:1"]);
        // Its lock held, as by the process working on it.
        let store = Store::at(&room.dir);
        let crate::store::OpStart::New(op) = store.start_op(OP, OpKind::Say, "fp").unwrap() else {
            panic!("a new operation");
        };
        room.begin(OpKind::Say, stopped_at(100, "done"));
        room.now += Duration::from_secs(2);
        room.cli("sid", cli(r#"{"state":"stopped"}"#));
        room.run(60);
        assert_eq!(
            (room.ids().len(), room.task("sid").run),
            (1, RunState::Unknown)
        );
        assert_eq!(room.task("sid").can, [Action::Queue]);
        // The answer is still the one from before it was woken.
        room.answers = false;
        room.end(OpKind::Say, json!({"ok":true}));
        drop(op);
        room.run(20);
        assert_eq!(room.ids().len(), 1, "{:?}", room.ids());
    }

    /// Failing to ask is not an answer: an ending or a stop made of it tells
    /// the owner something that never happened.
    #[test]
    fn a_failed_old_or_empty_answer_changes_nothing() {
        let mut room = Room::claude("silent");
        room.cli("sid", cli(BUSY));
        room.turn("sid", turn(100, "问：哪个"));
        room.run(5);
        let check = |room: &mut Room, why: &str| {
            room.turn("sid", turn(200, "改好了"));
            room.run(120);
            let task = room.task("sid");
            assert_eq!(
                (task.run, task.group),
                (RunState::Unknown, TaskGroup::Waiting),
                "{why}"
            );
            assert_eq!(task.text, "问：哪个");
            assert!(!task.can.contains(&Action::Stop), "{why}");
        };
        room.answers = false;
        room.run(31);
        check(&mut room, "old");
        assert!(room.task("sid").can.is_empty());
        room.restart();
        check(&mut room, "never");
        assert_eq!(room.ids(), ["t1:waiting:1"]);
        room.answers = true;
        room.sessions.clear();
        room.turn("sid", turn(100, "改好了"));
        room.run(120);
        assert_eq!(room.task("sid").run, RunState::Unknown);
        assert_eq!(room.ids(), ["t1:waiting:1"], "not listed is not over");
    }

    /// A crashed session is back within seconds. Told at once, every crash is
    /// a false alarm; never told, a dead one looks busy for good. And a
    /// window that was down has not watched it for a minute.
    #[test]
    fn a_session_without_a_process_has_crashed_only_after_a_watched_minute() {
        let mut room = Room::claude("crash");
        room.cli("sid", cli(BUSY));
        room.turn("sid", mid_turn(100));
        room.run(5);
        room.cli("sid", cli(r#"{"state":"working"}"#));
        room.run(55);
        let task = room.task("sid");
        assert_eq!(
            (task.run, task.group),
            (RunState::Unknown, TaskGroup::Working)
        );
        room.now += Duration::from_secs(600);
        room.restart();
        room.run(55);
        // Nor has one that could not ask in between.
        room.answers = false;
        room.run(100);
        room.answers = true;
        room.since_poll = 0;
        room.run(55);
        assert!(room.ids().is_empty(), "{:?}", room.events());
        room.run(20);
        let event = room.events().pop().unwrap();
        assert_eq!((event.outcome, event.by), (Some(Outcome::Failed), None));
        assert_eq!(room.task("sid").run, RunState::Exited);

        let mut room = Room::claude("restarted");
        room.cli("sid", cli(BUSY));
        room.turn("sid", mid_turn(100));
        room.run(5);
        room.cli("sid", cli(r#"{"state":"working"}"#));
        room.run(13);
        room.cli(
            "sid",
            cli(r#"{"status":"busy","state":"working","pid":11}"#),
        );
        room.run(100);
        assert!(room.ids().is_empty());
        assert!(room.task("sid").text.contains("命令可能重复执行"));
        room.cli("sid", cli(r#"{"status":"idle","state":"done","pid":11}"#));
        room.turn("sid", turn(100, "改好了"));
        room.run(10);
        assert!(room.events()[0].text.contains("自动恢复"));
    }

    /// An answer takes seconds to come and stands for ten. A prompt the hook
    /// reports meanwhile is newer, and so is its end: the old answer must not
    /// tell a wait that is over, or a result while a prompt is open.
    #[test]
    fn an_answer_older_than_a_hook_is_not_believed_over_it() {
        let waiting = r#"{"status":"waiting","state":"blocked","pid":10}"#;
        for (answer, hook) in [(waiting, Hook::Running), (IDLE, Hook::Waiting(None))] {
            let mut room = Room::claude(&format!("older-{hook:?}").replace('(', ""));
            room.cli("sid", cli(answer));
            room.turn("sid", turn(100, "改好了"));
            let fact = hooked(hook, room.now + Duration::from_secs(1));
            room.facts.insert("sid".into(), fact);
            room.run(9);
            assert!(room.ids().is_empty(), "{answer}");
            assert!(!room.task("sid").can.contains(&Action::Say), "{answer}");
            // The next answer was asked for after it.
            room.run(10);
            assert_eq!(room.ids().len(), 1, "{answer}");
        }
    }

    /// The summary's question is the panel's too, and the owner is asked the
    /// same thing wherever they look. One of an older reply is not.
    #[test]
    fn a_reply_the_summary_calls_a_question_waits_unless_it_is_an_older_one() {
        for (said, want) in [
            ("改好了。 要合并吗？ 还是再等等", Kind::Waiting),
            ("上一条回复", Kind::Result),
        ] {
            let mut room = Room::claude(&format!("summary-{want:?}"));
            room.cli("sid", cli(IDLE));
            room.turn("sid", turn(100, "改好了。\n要合并吗？\n还是再等等"));
            let mut fact = hooked(Hook::Idle, UNIX_EPOCH);
            fact.asks = Some(said.into());
            room.facts.insert("sid".into(), fact);
            room.run(10);
            assert_eq!(room.events()[0].kind, want);
        }
    }

    /// The summary's word is about one reply, all of it. Another that begins or
    /// ends like it, or the same words in the next turn, is a result its owner
    /// has not been told of.
    #[test]
    fn a_summary_speaks_only_for_the_whole_of_its_own_reply() {
        let long = |mark: &str| format!("{mark}{}要合并吗", "很长".repeat(2000));
        let kept: String = {
            let line = long("");
            let skip = line.chars().count() - KEEP_REPLY;
            line.chars().skip(skip).collect()
        };
        let asks = |said: &str| Fact {
            asks: Some(said.into()),
            ..hooked(Hook::Idle, UNIX_EPOCH)
        };
        for (reply, said, question) in [
            ("要合并吗".to_owned(), "要合并吗", true),
            ("都好了。要合并吗".to_owned(), "要合并吗", false),
            ("要合并吗？好了".to_owned(), "要合并吗", false),
            (long("开头"), kept.as_str(), true),
        ] {
            let got = finished("k", &reply, Some(&asks(said)));
            assert_eq!(matches!(got, Phase::Waiting { .. }), question, "{said}");
        }

        let mut room = Room::claude("whole-reply");
        room.cli("sid", cli(IDLE));
        let say = |room: &mut Room, key: u64, reply: &str| {
            room.turn("sid", turn(key, reply));
            room.run(40);
        };
        room.facts.insert("sid".into(), asks(&kept));
        say(&mut room, 100, &long("甲"));
        assert_eq!(room.ids(), ["t1:waiting:1"]);
        // No figure, so no summary: the same reply is still that question.
        room.facts.clear();
        say(&mut room, 100, &long("甲"));
        assert_eq!(room.ids().len(), 1);
        // Ends alike, then begins alike, then the same words a turn later.
        say(&mut room, 100, &long("乙"));
        say(&mut room, 100, &(long("甲") + "？"));
        say(&mut room, 200, &long("甲"));
        assert_eq!(
            room.ids()[1..],
            ["t1:result:1", "t1:result:2", "t2:result:1"]
        );
    }

    /// Keeping a wait whose process ended must not keep quiet about what comes
    /// after it: the owner may have dealt with it on the Mac, and the work
    /// goes on to its end or to another prompt.
    #[test]
    fn what_follows_a_kept_wait_is_told_as_ever() {
        const ALLOW: &str =
            r#"{"status":"waiting","waitingFor":"permission prompt","state":"blocked","pid":10}"#;
        let wants = |tool: &str| Turn {
            tool: Some(tool.into()),
            ..turn(100, "要跑一下")
        };
        let slept = |name: &str| {
            let mut room = Room::claude(&format!("kept-{name}"));
            room.cli("sid", cli(ALLOW));
            room.turn("sid", wants("Bash make"));
            room.run(5);
            room.now += Duration::from_secs(8 * 60 * 60);
            room.cli("sid", json!({"state":"blocked"}));
            room.run(60);
            assert_eq!(room.ids(), ["t1:waiting:1"], "{name}");
            room
        };
        let work = |room: &mut Room, secs: u32| {
            room.cli("sid", cli(&BUSY.replace("10", "11")));
            room.turn("sid", mid_turn(100));
            room.run(secs);
        };
        let allow = cli(&ALLOW.replace("10", "11"));

        // Allowed on the Mac, and done.
        let mut room = slept("done");
        work(&mut room, 10);
        room.cli("sid", cli(&IDLE.replace("10", "11")));
        room.turn("sid", turn(100, "跑完了"));
        room.run(10);
        assert_eq!(room.ids(), ["t1:waiting:1", "t1:result:1"]);

        // Allowed, and at once another one.
        let mut room = slept("another");
        work(&mut room, 5);
        room.cli("sid", allow.clone());
        room.turn("sid", wants("Edit main.rs"));
        room.run(5);
        assert_eq!(room.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        assert!(room.events()[1].text.ends_with("Edit main.rs"));

        // The same one again counts by how long it was left, as ever.
        for (secs, told) in [(10, 1), (40, 2)] {
            let mut room = slept(&format!("same-{secs}"));
            work(&mut room, secs);
            room.cli("sid", allow.clone());
            room.turn("sid", wants("Bash make"));
            room.run(5);
            assert_eq!(room.ids().len(), told, "left for {secs} s");
            // Asleep once more it is no news, and left once more it is.
            room.cli("sid", json!({"state":"blocked"}));
            room.run(60);
            assert_eq!(room.ids().len(), told);
            work(&mut room, 40);
            room.cli("sid", allow.clone());
            room.turn("sid", wants("Bash make"));
            room.run(5);
            assert_eq!(room.ids().len(), told + 1, "after {secs} s and a sleep");
        }

        // Still blocked once it has a process: that is its host's own word.
        let mut room = slept("awake");
        room.cli("sid", json!({"status":"idle","state":"blocked","pid":11}));
        room.turn("sid", turn(100, "没有权限，停在这里"));
        room.run(5);
        assert_eq!(room.ids(), ["t1:waiting:1", "t1:waiting:2"]);
        assert!(room.events()[1].text.contains("没有权限"));
    }

    /// Two copies of one conversation edit the same files. Offering to wake
    /// one while the other works is offering a refusal, or a clash.
    #[test]
    fn a_task_is_held_up_by_a_related_one_at_work_and_by_no_other() {
        let mut room = Room::claude("sibling");
        room.dispatched("claude", "copy", &["root", "sid"]);
        room.dispatched("claude", "cousin", &["root"]);
        room.dispatched("claude", "stranger", &[]);
        for sid in ["sid", "cousin", "stranger"] {
            room.cli(sid, cli(IDLE));
            room.turn(sid, turn(100, "好"));
        }
        room.cli("copy", cli(BUSY));
        room.turn("copy", mid_turn(100));
        room.run(1);
        let can = |sid: &str| room.task(sid).can;
        for held in ["sid", "cousin"] {
            assert_eq!(
                can(held),
                [Action::Queue, Action::Stop, Action::Finish],
                "{held}"
            );
        }
        assert!(can("stranger").contains(&Action::Say));
        assert!(can("copy").contains(&Action::Redirect));
        let copy = room.task("copy");
        assert_eq!(copy.copy_of, Some(room.task("sid").task));
    }

    /// Each button the page shows is a promise. Reply to a session open on the
    /// Mac, or a second message over a queued one, can only fail.
    #[test]
    fn what_can_be_done_follows_from_what_the_session_is_doing() {
        use Action::{Cancel, Finish, Queue, Redirect, Say, Stop, Unarchive};
        let free = Live {
            free: Free::Yes,
            stoppable: true,
            redirectable: true,
            closable: true,
            ..Live::unknown()
        };
        let busy = Live {
            free: Free::Later,
            ..free.clone()
        };
        let down = Live {
            stoppable: false,
            redirectable: false,
            ..free.clone()
        };
        let manual = Live {
            free: Free::Later,
            ..Live::unknown()
        };
        let none = Live::unknown();
        let cases: [(&Live, bool, bool, bool, &[Action]); 9] = [
            (&free, false, false, false, &[Say, Stop, Finish]),
            (&free, false, true, false, &[Stop, Finish, Cancel]),
            (&free, false, false, true, &[Queue, Stop, Finish]),
            (&busy, false, false, false, &[Queue, Stop, Redirect, Finish]),
            (&busy, false, true, false, &[Stop, Redirect, Finish, Cancel]),
            (&down, false, false, false, &[Say, Finish]),
            (&down, true, false, false, &[Say, Unarchive]),
            (&manual, false, false, false, &[Queue]),
            (&none, true, true, false, &[Unarchive, Cancel]),
        ];
        for (i, (live, archived, queued, sibling, want)) in cases.into_iter().enumerate() {
            assert_eq!(
                can(live, archived, queued, sibling, false),
                want,
                "case {i}"
            );
        }
        let mut room = Room::claude("manual");
        room.cli(
            "sid",
            cli(r#"{"kind":"interactive","status":"idle","pid":10}"#),
        );
        room.turn("sid", turn(100, "好"));
        room.run(1);
        assert_eq!(room.task("sid").can, [Queue]);
    }

    /// Waking old subagents repeats their commands, so the page has to warn
    /// first: also of a stop we did not make, and whenever it cannot be told.
    #[test]
    fn a_stopped_session_warns_of_its_subagents_until_they_are_known_to_be_over() {
        let mut room = Room::claude("resumes");
        let with = |agents: Known| Turn {
            agents,
            recorded_agents: agents,
            ..turn(100, "好")
        };
        room.cli("sid", cli(r#"{"state":"stopped"}"#));
        for (agents, warns) in [
            (Known::Yes, true),
            (Known::Unsure, true),
            (Known::No, false),
        ] {
            room.turn("sid", with(agents));
            room.since_poll = 0;
            room.run(1);
            assert_eq!(room.task("sid").resumes_agents, warns, "{agents:?}");
            assert!(room.task("sid").can.contains(&Action::Say));
        }
        let before = StopSnapshot {
            unfinished_agents: None,
            ..stopped_at(100, "working")
        };
        room.begin(OpKind::Stop, before);
        room.end(OpKind::Stop, json!({"ok":true}));
        room.now += Duration::from_secs(2);
        room.since_poll = 0;
        room.run(1);
        assert!(room.task("sid").resumes_agents, "our own stop said so");
        room.cli("sid", cli(IDLE));
        room.run(1);
        assert!(
            !room.task("sid").resumes_agents,
            "it ran, and all were over"
        );
    }

    /// A task outlives its figure: the page finds it only here. Archived ones
    /// go first when there are too many, but never one whose message is still
    /// to be sent, and one spoken to on the Mac is no longer archived.
    #[test]
    fn the_snapshot_keeps_tasks_without_a_figure_and_limits_archived_ones() {
        let mut room = Room::new("archive");
        for i in 0..60 {
            room.dispatched("claude", &format!("s{i}"), &[]);
        }
        let start = unix(room.now);
        for i in 0..58 {
            let more = OpRow {
                at: start - 100 + i,
                session_id: Some(format!("s{i}")),
                receipt: Some(json!({"ok":true})),
                ..room.row()
            };
            let op_id = format!("00000000-0000-4000-8000-1000000000{i:02}");
            room.op(OpKind::Finish, OpPhase::End, &op_id, more);
        }
        room.queue(OP, "s0", "别丢了我");
        let spoke = |secs: u64| turn((start - 100 + secs) * 1000, "好");
        room.turn("s1", spoke(50));
        room.turn("s2", spoke(0));
        room.agents.push(Agent {
            session_id: "s59".into(),
            ..agent()
        });
        room.run(2);
        let (snap, tasks) = (room.snapshot(), room.tasks());
        let has = |sid: &str| tasks.iter().find(|t| t.session_id == sid);
        assert_eq!(tasks.iter().filter(|t| t.archived).count(), 51);
        assert_eq!(
            snap["truncated"],
            json!({"agents":0,"ended":0,"archived":6})
        );
        let queued = has("s0").unwrap();
        assert!(queued.archived);
        assert_eq!(queued.queued.as_ref().unwrap().text, "别丢了我");
        assert!(queued.can.contains(&Action::Cancel));
        assert!(!has("s1").unwrap().archived, "it went on after that");
        assert!(has("s2").is_none(), "the oldest archived ones go first");
        assert!(has("s57").unwrap().archived && has("s58").is_some());
        assert_eq!(snap["agents"][0]["task_ref"], 60);
    }

    fn agent() -> Agent {
        Agent {
            session_id: "sid".into(),
            parent: None,
            source: "claude-code".into(),
            label: "cc·repo".into(),
            cwd: "/r".into(),
            group: TaskGroup::Working,
            status: "写代码".into(),
            since: 0,
            role: None,
            line: None,
            outcome: None,
            todos: vec![],
            task_ref: None,
            background: false,
            ask: None,
        }
    }

    /// An older page reads exactly these fields of an agent, and the CLI and
    /// the bridge read every field of a task: one left out hides all of them.
    #[test]
    fn the_snapshot_has_every_field_its_readers_ask_for() {
        let plain = serde_json::to_value(agent()).unwrap();
        let mut keys: Vec<&str> = plain.as_object().unwrap().keys().map(|k| &**k).collect();
        keys.sort_unstable();
        let mut old = [
            "session_id",
            "parent",
            "source",
            "label",
            "cwd",
            "group",
            "status",
            "since",
            "role",
            "line",
            "outcome",
            "todos",
        ];
        old.sort_unstable();
        assert_eq!(keys, old);
        let mut room = Room::claude("fields");
        room.cli("sid", cli(IDLE));
        let began = unix(room.now) - 100;
        room.turn("sid", turn(began * 1000, "好"));
        room.run(1);
        let task = &room.snapshot()["tasks"][0];
        for key in [
            "task",
            "session_id",
            "host",
            "role",
            "dir",
            "title",
            "at",
            "turn",
            "group",
            "run",
            "outcome",
            "by",
            "since",
            "text",
            "wait",
            "ask",
            "background",
            "resumes_agents",
            "archived",
            "copy_of",
            "lineage",
            "queued",
            "can",
        ] {
            assert!(task.get(key).is_some(), "missing {key}: {task}");
        }
        assert_eq!(
            (&task["group"], &task["run"]),
            (&"done".into(), &"idle".into())
        );
        assert_eq!(
            (&task["since"], &task["text"]),
            (&(began + 1).into(), &"好".into())
        );
        // Nobody has read it for long enough: it is not news any more.
        room.now += Duration::from_secs(15 * 60);
        room.run(10);
        assert_eq!(room.task("sid").group, TaskGroup::Idle);
    }

    /// The bridge takes a file that is still being written for a running
    /// office. A window that hangs must not be kept alive by this thread.
    #[test]
    fn a_window_that_stopped_looking_is_not_kept_looking_alive() {
        let mut room = Room::claude("hung");
        room.run(1);
        let path = room.dir.join("remote-state.json");
        std::fs::remove_file(&path).unwrap();
        room.desk.last = None;
        let Some(long_ago) = Instant::now().checked_sub(WINDOW_GONE) else {
            return;
        };
        *lock(&room.desk.shared.seen) = Some(Arc::new(Seen {
            at: long_ago,
            agents: Vec::new(),
            facts: HashMap::new(),
            waiting: false,
        }));
        room.desk.tick(room.now);
        assert!(!path.exists());
    }

    /// The bridge uploads on every write; rewriting an unchanged office each
    /// tick would push the same state to the phone once a second.
    #[test]
    fn unchanged_office_is_not_rewritten() {
        let dir = scratch("remote-unchanged");
        let path = dir.join("remote-state.json");
        let snap = |agents| Snapshot {
            agents,
            tasks: vec![],
            truncated: None,
        };
        let first = write_if_changed(&path, &snap(vec![]), None).unwrap();
        assert!(first.is_some());
        std::fs::remove_file(&path).unwrap();
        let again = write_if_changed(&path, &snap(vec![]), first.as_deref()).unwrap();
        assert!(again.is_none());
        assert!(
            !path.exists(),
            "an unchanged office must not touch the file"
        );
        let changed = write_if_changed(&path, &snap(vec![agent()]), first.as_deref()).unwrap();
        assert!(changed.is_some());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""session_id":"sid""#));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Past an hour the panel writes `1h09m`. Left in, every minute of a long
    /// turn was a changed office to upload, and once a message to push.
    #[test]
    fn the_clock_is_cut_off_whatever_its_form() {
        for clock in ["5s", "12m", "3h", "1h09m", "1h10m"] {
            assert_eq!(strip_clock(&format!("▸ 调研 {clock}")), "▸ 调研", "{clock}");
        }
        for status in [
            "… 思考中",
            "⚠ 5 分钟没动静",
            "▸ 测试 h",
            "▸ h09m",
            "▸ 1h09",
            "x 1d",
        ] {
            assert_eq!(strip_clock(status), status);
        }
    }

    // ── Cursor and DSH ───────────────────────────────────────────────────

    fn cursor_run(room: &Room, op_id: &str, log_from: u64, run: (i32, u64)) {
        let (pid, start) = run;
        let more = OpRow {
            run: Some(OpRun {
                pid,
                start,
                log_from,
            }),
            ..room.row()
        };
        room.op(OpKind::Say, OpPhase::Spawned, op_id, more);
        room.op(
            OpKind::Say,
            OpPhase::End,
            op_id,
            OpRow {
                receipt: Some(json!({"ok":true})),
                ..room.row()
            },
        );
    }

    /// Every run appends to one log. Read from its start, the last run's
    /// result would be pushed as this one's while this one still works.
    #[test]
    fn a_cursor_turn_is_read_from_its_own_output_and_process() {
        let mut room = Room::new("cursor");
        room.dispatched("cursor", "sid", &[]);
        let log = room.dir.join("cursor-sid.log");
        let first = "{\"type\":\"result\",\"is_error\":false,\"result\":\"第一轮好了\"}\n";
        std::fs::write(&log, first).unwrap();
        let me = std::process::id() as i32;
        let start = pixtuoid_core::source::pid_start_marker(me).unwrap();
        // A pid alone may be someone else's by now: that run is over.
        cursor_run(&room, OP, 0, (me, start + 1));
        room.run(10);
        assert_eq!(room.events()[0].text, "第一轮好了");
        assert_eq!(room.task("sid").run, RunState::Exited);
        assert_eq!(room.task("sid").can, [Action::Say, Action::Finish]);

        cursor_run(&room, OP2, first.len() as u64, (me, start));
        room.run(20);
        assert_eq!(room.ids().len(), 1, "the new run has not ended");
        let task = room.task("sid");
        assert_eq!(
            (task.turn, task.group, task.run),
            (2, TaskGroup::Working, RunState::Running)
        );
        assert_eq!(
            task.can,
            [
                Action::Queue,
                Action::Stop,
                Action::Redirect,
                Action::Finish
            ]
        );
        // In two writes, the first ending inside a character.
        let line =
            "{\"type\":\"result\",\"is_error\":false,\"result\":\"好。\\n\\n问：红还是蓝\"}\n";
        let (a, b) = line.as_bytes().split_at(48);
        for part in [a, b] {
            let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            std::io::Write::write_all(&mut file, part).unwrap();
            room.run(5);
        }
        let event = room.events().pop().unwrap();
        assert_eq!(
            (event.kind, event.text.as_str()),
            (Kind::Waiting, "问：红还是蓝")
        );
        assert_eq!(event.turn, 2);
    }

    /// A last line may come without its break. While the process runs more of
    /// it can follow; once it has exited that line is its result, for the
    /// commands as well, and not telling it would say the run had crashed.
    #[test]
    fn a_cursor_result_without_a_line_break_counts_once_its_process_has_exited() {
        let me = std::process::id() as i32;
        let start = pixtuoid_core::source::pid_start_marker(me).unwrap();
        let line = "{\"type\":\"result\",\"is_error\":false,\"result\":\"好了\"}";
        let running = || {
            let mut room = Room::new("cursor-last-line");
            room.dispatched("cursor", "sid", &[]);
            std::fs::write(room.dir.join("cursor-sid.log"), line).unwrap();
            cursor_run(&room, OP, 0, (me, start));
            room.run(20);
            assert!(room.ids().is_empty(), "more of it may come");
            room
        };
        // Its number is another process's now, so it has exited.
        let mut room = running();
        cursor_run(&room, OP, 0, (me, start + 1));
        room.run(10);
        let events = room.events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].outcome, &*events[0].text),
            (Some(Outcome::Done), "好了")
        );
        room.run(20);
        room.restart();
        room.run(20);
        assert_eq!(room.ids().len(), 1, "and only once: {:?}", room.ids());

        // Half a line is kept: what is added once it has exited still makes
        // it whole, as it does for whoever reads all of the log again.
        let room = Room::new("cursor-half-line");
        let log = room.dir.join("log");
        let (a, b) = line.as_bytes().split_at(30);
        std::fs::write(&log, a).unwrap();
        let mut read = CursorLog::new(OP, 0);
        let first = read.poll(&log, true).unwrap();
        assert!(first.result.is_none() && !first.stray.is_empty());
        std::fs::write(&log, [a, b].concat()).unwrap();
        let whole = read.poll(&log, true).unwrap();
        assert_eq!(whole.result, Some((false, "好了".into())));
        assert_eq!(whole.stray, "");
        let mut all = CursorEnd::default();
        all.read(line.as_bytes(), true);
        assert_eq!(whole, all, "as the commands read it");
        assert_eq!(read.poll(&log, true).unwrap(), whole, "and stays so");
        assert_eq!(read.poll(&log, false).unwrap().result, None);
    }

    /// cursor-agent leaves no result when it dies, nor when it is stopped.
    /// Only the journal tells the two apart.
    #[test]
    fn a_cursor_run_without_a_result_was_stopped_or_failed() {
        let run_row = OpRow {
            run: Some(OpRun {
                pid: 1,
                start: 1,
                log_from: 0,
            }),
            ..Room::new("cursor-row").row()
        };
        let stop = OpRow {
            kind: OpKind::Stop,
            op_id: OP2.into(),
            run: None,
            before: Some(StopSnapshot::default()),
            ..run_row.clone()
        };
        let outcome = |end: &CursorEnd, rows: &[&OpRow]| {
            let live = cursor_live(OP, end, false, rows, None);
            match live.obs.phase {
                Phase::Finished {
                    outcome, by, text, ..
                } => (outcome, by, text),
                other => panic!("{other:?}"),
            }
        };
        let died = CursorEnd {
            result: None,
            stray: "Error: not signed in".into(),
        };
        let (what, by, text) = outcome(&died, &[&run_row]);
        assert_eq!((what, by), (Outcome::Failed, None));
        assert!(text.contains("not signed in"));
        let (what, by, _) = outcome(&died, &[&run_row, &stop]);
        assert_eq!((what, by), (Outcome::Stopped, Some(StoppedBy::Remote)));
        // That stop was of the run before this one.
        let (what, ..) = outcome(&died, &[&stop, &run_row]);
        assert_eq!(what, Outcome::Failed);
        let error = CursorEnd {
            result: Some((true, "额度用完了".into())),
            stray: String::new(),
        };
        let (what, _, text) = outcome(&error, &[&run_row]);
        assert_eq!(what, Outcome::Failed);
        assert!(text.contains("额度用完了"));
    }

    /// A DSH Host that restarts aborts its turns, which its owner never did.
    /// Told as their stop, they would not know that the work was cut off.
    #[test]
    fn a_dsh_turn_is_told_by_how_its_log_says_it_ended() {
        use Outcome::{Done, Failed, Stopped};
        let at = 1_800_000_000;
        let log = |reply: &str, end: Value| {
            let mut t = Transcript::default();
            let said = json!({"type":"user","timestamp":"2027-01-15T07:59:00.000Z",
                "message":{"content":"写接口"}});
            t.feed(&said.to_string());
            let reply = json!({"type":"assistant","message":{"content":[
                {"type":"text","text":reply}]}});
            t.feed(&reply.to_string());
            let mut end = end;
            end["type"] = "agent-office".into();
            end["event"] = "turn_end".into();
            end["timestamp"] = "2027-01-15T08:00:00.000Z".into();
            t.feed(&end.to_string());
            t
        };
        let mut stop = OpRow {
            kind: OpKind::Stop,
            at: at - 2,
            ..Room::new("dsh-row").row()
        };
        let mut over = stop.clone();
        (over.phase, over.at) = (OpPhase::End, at);
        let ops = SessionOps::default();
        let cases = [
            (json!({"reason":"completed"}), Done, None, false),
            (json!({"reason":"max-tokens"}), Done, None, false),
            (
                json!({"reason":"aborted","cause":"user"}),
                Stopped,
                Some(StoppedBy::Local),
                false,
            ),
            (
                json!({"reason":"aborted","cause":"user"}),
                Stopped,
                Some(StoppedBy::Remote),
                true,
            ),
            (
                json!({"reason":"aborted","cause":"disposed"}),
                Failed,
                None,
                true,
            ),
            (json!({"reason":"error"}), Failed, None, false),
            (json!({"reason":"blocked"}), Failed, None, false),
        ];
        for (end, outcome, by, remote) in cases {
            let rows: &[&OpRow] = if remote { &[&stop, &over] } else { &[] };
            let live = dsh_live(&log("说到一半", end.clone()), rows, &ops, None);
            match &live.obs.phase {
                Phase::Finished {
                    outcome: o,
                    by: b,
                    text,
                    ..
                } => {
                    assert_eq!((*o, *b), (outcome, by), "{end}");
                    assert!(text.contains("说到一半"));
                    assert_eq!(text.contains("被截断"), end["reason"] == "max-tokens");
                }
                other => panic!("{end}: {other:?}"),
            }
            assert_eq!(live.run == RunState::Stopped, outcome == Stopped, "{end}");
            assert_eq!(live.obs.since, Some(at));
        }
        let asked = log("好。\n\n问：红还是蓝", json!({"reason":"completed"}));
        let question = dsh_live(&asked, &[], &ops, None);
        assert!(matches!(question.obs.phase, Phase::Waiting { .. }));
        // A stop of an earlier turn, and one whose process died.
        (stop.at, over.at) = (at - 500, at - 490);
        let end = json!({"reason":"aborted","cause":"user"});
        let by =
            |ops: &SessionOps| match dsh_live(&log("", end.clone()), &[&stop, &over], ops, None)
                .obs
                .phase
            {
                Phase::Finished { by, .. } => by,
                other => panic!("{other:?}"),
            };
        assert_eq!(by(&ops), Some(StoppedBy::Local));
        // Running again, whatever the log has got to: it is not stopped.
        let again = hooked(Hook::Running, UNIX_EPOCH + Duration::from_secs(at + 1));
        let live = dsh_live(&log("", end.clone()), &[], &ops, Some(&again));
        assert_eq!(
            (live.obs.phase, live.run),
            (Phase::Unknown, RunState::Unknown)
        );
    }

    /// DSH's own questions are in no log of ours, and a turn that has not
    /// ended has no result whatever its figure does.
    #[test]
    fn a_dsh_turn_without_an_end_goes_by_the_window() {
        let mut t = Transcript::default();
        let said = json!({"type":"user","timestamp":"2027-01-15T07:59:00.000Z",
            "message":{"content":"写接口"}});
        t.feed(&said.to_string());
        let phase = |fact: Option<&Fact>| dsh_live(&t, &[], &SessionOps::default(), fact).obs.phase;
        let with = |hook| hooked(hook, SystemTime::now());
        assert_eq!(phase(None), Phase::Unknown);
        assert_eq!(phase(Some(&with(Hook::Idle))), Phase::Unknown);
        assert_eq!(phase(Some(&with(Hook::Running))), Phase::Working);
        let mut stuck = with(Hook::Running);
        stuck.stuck = Some(Stuck::Quiet(7));
        assert!(matches!(phase(Some(&stuck)), Phase::Stuck { key, .. } if key == "quiet"));
        assert!(matches!(
            phase(Some(&with(Hook::Waiting(Some("选一个".into()))))),
            Phase::Waiting { text, .. } if text.contains("选一个")
        ));
    }

    // ── sending what is queued ───────────────────────────────────────────

    /// How every stand-in begins. Its `running.` file is there for as long as
    /// it is, so a test can wait for it to be gone; once the test has put up
    /// `closed`, a new one ends at once. Whatever it waits for, it waits by
    /// `pause`, which ends it when its folder or its script goes, at `closed`,
    /// or after a minute by the clock: nobody else may be left to end it, and
    /// a slow machine stretches any count. No stand-in sends a signal.
    #[cfg(unix)]
    const STAND_IN: &str = r#"#!/bin/sh
PATH=/bin:/usr/bin
began=$(date +%s)
limit=${AO_STAND_IN_LIMIT:-60}
[ "$limit" -le 60 ] 2> /dev/null || limit=60
pause() {
    [ -d 'ROOT' ] && [ -e 'ROOT/SCRIPT' ] && [ ! -e 'ROOT/closed' ] || exit 9
    now=$(date +%s)
    [ "$now" -ge "$began" ] && [ $((now - began)) -lt "$limit" ] || exit 9
    sleep 0.05
}
cd 'ROOT' && : > "running.$$" || exit 9
trap 'rm -f "ROOT/running.$$"' EXIT
[ ! -e 'ROOT/closed' ] || exit 9
"#;

    #[cfg(unix)]
    fn stand_in(root: &Path, script: &str, body: &str) -> String {
        let root = root.display().to_string();
        assert!(!root.ends_with('/') && !root.contains('\''), "{root}");
        (STAND_IN.to_owned() + body)
            .replace("ROOT", &root)
            .replace("SCRIPT", script)
    }

    #[cfg(unix)]
    fn write_script(path: &Path, text: &str) {
        // Moved into place, as an install does it.
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&tmp, mode).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    fn still_running(root: &Path) -> Vec<String> {
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("running."))
            .collect()
    }

    /// Have every stand-in under `root` end, and remove it once they all have.
    /// A test that failed leaves its folder to be read, and no process either
    /// way: one left behind fails the test.
    fn close(root: &Path) {
        for name in ["closed", "go", "quit"] {
            let _ = std::fs::write(root.join(name), "");
        }
        let start = Instant::now();
        while !still_running(root).is_empty() && start.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let left = still_running(root);
        if std::thread::panicking() {
            eprintln!("{}: still running: {left:?}", root.display());
            return;
        }
        assert!(left.is_empty(), "{}: {left:?}", root.display());
        let _ = std::fs::remove_dir_all(root);
    }

    /// An `agent-office` to send with. It notes every call before it does
    /// `deliver`.
    #[cfg(unix)]
    fn program(dir: &Path, deliver: &str) -> PathBuf {
        let path = dir.join("agent-office-stub");
        let body =
            format!("echo \"$*\" >> calls\n[ \"$1 $2\" = 'say --deliver' ] || exit 9\n{deliver}\n");
        write_script(&path, &stand_in(dir, "agent-office-stub", &body));
        path
    }

    fn calls(room: &Room, what: &str) -> usize {
        let text = std::fs::read_to_string(room.dir.join("calls")).unwrap_or_default();
        text.lines().filter(|l| l.starts_with(what)).count()
    }

    /// Real time, for a real process: until `done`, ticking as the thread does.
    fn until(room: &mut Room, what: &str, done: impl Fn(&Room) -> bool) {
        let start = Instant::now();
        while !done(room) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "waited for {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
            room.desk.tick(room.now);
        }
    }

    #[cfg(unix)]
    fn idle_with(name: &str, deliver: &str) -> Room {
        let mut room = Room::claude(name);
        room.desk.deliveries.exe = program(&room.dir, deliver);
        room.cli("sid", cli(IDLE));
        room.turn("sid", turn(100, "好"));
        // Its result told: before that nothing is sent, whatever is queued.
        room.run(8);
        assert_eq!(room.ids(), ["t1:result:1"]);
        room
    }

    /// A process per second for an empty queue would be a process per second
    /// for good. One session's message takes one at a time, and the page says
    /// what it now waits for and not what it first did.
    #[cfg(unix)]
    #[test]
    fn only_a_queued_message_starts_a_delivery_and_one_at_a_time() {
        let busy = r#"echo '{"ok":true,"op":"deliver","queued":true,"blocked_by":"sibling_busy","other":{"task":3,"session_id":"x","title":"别的"}}'"#;
        let mut room = idle_with(
            "deliver",
            &format!(
                "echo $$ $(ps -o pgid= -p $$) > group\n\
                 while [ ! -e go ]; do pause; done\n{busy}"
            ),
        );
        room.run(60);
        assert!(room.desk.deliveries.tried.is_empty(), "nothing is queued");
        room.queue(OP, "sid", "选蓝色");
        room.run(1);
        let task = room.task("sid");
        assert_eq!(
            task.queued.unwrap().blocked_by,
            BlockedBy::Busy,
            "from its receipt"
        );
        assert_eq!(task.can, [Action::Stop, Action::Finish, Action::Cancel]);
        until(&mut room, "the delivery", |r| {
            calls(r, "say --deliver") == 1
        });
        // Whatever changes meanwhile, and however long it takes.
        for i in 1..5 {
            room.turn("sid", turn(100 + i, "好"));
            room.desk.deliveries.tried.clear();
            room.run(5);
        }
        assert_eq!(calls(&room, "say --deliver"), 1);
        assert_eq!(calls(&room, ""), 1, "and nothing else is run");
        // Whatever ends the window's group must not end it part way.
        let group = std::fs::read_to_string(room.dir.join("group")).unwrap();
        let ids: Vec<&str> = group.split_whitespace().collect();
        assert!(ids.len() == 2 && ids[0] == ids[1], "{group}");
        std::fs::write(room.dir.join("go"), "").unwrap();
        until(&mut room, "its answer", |r| {
            !r.desk.deliveries.blocked.is_empty()
        });
        room.run(1);
        let queued = room.task("sid").queued.unwrap();
        assert_eq!(queued.blocked_by, BlockedBy::SiblingBusy);
        assert_eq!(queued.other.unwrap().task, Some(3));
        let text = std::fs::read_to_string(room.dir.join("calls")).unwrap();
        assert!(
            text.contains(&format!("say --deliver --op-id {OP}\n")),
            "{text}"
        );
    }

    /// The program is missing for a moment each time it is replaced. A
    /// message given up on then would stay queued for good with nobody told.
    #[cfg(unix)]
    #[test]
    fn a_delivery_that_could_not_start_is_tried_again() {
        let mut room = idle_with("no-start", "echo '{}'");
        let (exe, away) = (
            room.dir.join("agent-office-stub"),
            room.dir.join("moved-away"),
        );
        std::fs::rename(&exe, &away).unwrap();
        room.queue(OP, "sid", "选蓝色");
        room.run(1);
        assert_eq!(room.desk.deliveries.tried.len(), 1);
        until(&mut room, "its failure", |r| {
            r.desk.deliveries.out.is_empty()
        });
        assert!(room.task("sid").queued.is_some());
        std::fs::rename(&away, &exe).unwrap();
        due(&mut room);
        room.run(1);
        until(&mut room, "the delivery", |r| {
            calls(r, "say --deliver") == 1
        });
        assert!(room.events().iter().all(|e| e.kind != Kind::Stuck));
    }

    /// What d7e4d4c did: `main` opened a window on any command it did not
    /// know, which emptied the events, and `parse_say` gave up on the first
    /// option it did not.
    #[cfg(unix)]
    fn old_program(dir: &Path) {
        program(dir, "");
        let script = "#!/bin/sh\ncd 'DIR' || exit 9\necho \"$*\" >> old-calls\n\
             if [ \"$1\" = say ]; then\n\
             echo 'Error: 用法：agent-office say --host claude|cursor --session <id> --dir <目录> -- <消息>' >&2\n\
             exit 1\nfi\n\
             echo opened >> windows; : > events.jsonl\n"
            .replace("DIR", &dir.display().to_string());
        write_script(&dir.join("agent-office-stub"), &script);
    }

    /// As if enough time had gone by for another try.
    fn due(room: &mut Room) {
        for tried in room.desk.deliveries.tried.values_mut() {
            tried.at = tried.at.checked_sub(DELIVER_AGAIN).unwrap();
        }
    }

    /// The program is replaced under a running window, after a rollback by an
    /// older one, and at no moment can that be ruled out. It must neither open
    /// a window, which would take the socket and empty the events, nor cost
    /// the message. It is left alone until it changes, and what comes then
    /// sends the message once.
    #[cfg(unix)]
    #[test]
    fn an_older_program_opens_no_window_and_costs_no_message() {
        let end = r#"cat end.json >> ops.jsonl; rm -f queue/*.json; echo sent >> sent; echo '{"ok":true,"op":"say","queued":false}'"#;
        let mut room = idle_with("older", end);
        let row = OpRow {
            phase: OpPhase::End,
            receipt: Some(json!({"ok":true,"queued":false})),
            ..room.row()
        };
        let row = serde_json::to_string(&row).unwrap() + "\n";
        std::fs::write(room.dir.join("end.json"), row).unwrap();
        room.run(10);
        let events = std::fs::read(room.dir.join("events.jsonl")).unwrap();
        assert!(!events.is_empty());
        old_program(&room.dir);
        room.queue(OP, "sid", "选蓝色");
        room.run(1);
        until(&mut room, "its refusal", |r| {
            r.desk.deliveries.out.is_empty()
        });
        for _ in 0..5 {
            due(&mut room);
            room.run(5);
            assert!(room.desk.deliveries.out.is_empty(), "it is run once");
        }
        let old_calls = std::fs::read_to_string(room.dir.join("old-calls")).unwrap();
        assert!(!room.dir.join("windows").exists(), "{old_calls}");
        assert_eq!(old_calls, format!("say --deliver --op-id {OP}\n"));
        let now = std::fs::read(room.dir.join("events.jsonl")).unwrap();
        assert_eq!(now, events, "nothing lost, and no failure told");
        let state = room.desk.store.op_status(OP).unwrap().0;
        assert_eq!(state, OpState::Queued);
        assert_eq!(room.task("sid").queued.unwrap().text, "选蓝色");

        program(&room.dir, end);
        due(&mut room);
        room.run(1);
        until(&mut room, "the delivery", |r| {
            r.dir.join("sent").exists() && r.desk.deliveries.out.is_empty()
        });
        for _ in 0..5 {
            due(&mut room);
            room.run(5);
        }
        let sent = std::fs::read_to_string(room.dir.join("sent")).unwrap();
        assert_eq!(sent, "sent\n");
        assert_eq!(calls(&room, ""), 1);
        assert!(room.task("sid").queued.is_none());
    }

    /// Only the old usage line means an old program. Taken for one, a build
    /// that failed for a moment would never be tried again, and the message
    /// would wait until the next install.
    #[cfg(unix)]
    #[test]
    fn any_other_failure_is_tried_again() {
        let usage = "echo '用法：agent-office say --host claude|cursor'";
        for (name, says) in [
            ("silent", "exit 1".to_owned()),
            ("garbled", "echo '{\"ok\":tr'; exit 1".to_owned()),
            ("not-an-object", "echo 1; exit 1".to_owned()),
            ("usage-but-fine", format!("{usage}; exit 0")),
            (
                "replaced",
                format!("{usage}; echo >> agent-office-stub; exit 1"),
            ),
        ] {
            let mut room = idle_with(&format!("again-{name}"), &says);
            room.queue(OP, "sid", "选蓝色");
            for n in 1..=2 {
                due(&mut room);
                room.run(1);
                until(&mut room, name, |r| r.desk.deliveries.out.is_empty());
                assert_eq!(calls(&room, "say --deliver"), n, "{name}");
            }
            assert!(room.task("sid").queued.is_some(), "{name}");
            assert!(room.events().iter().all(|e| e.kind != Kind::Stuck));
        }
    }

    /// The build that answered was put there after the one looked at. Noted
    /// as too old, that one would never be used, were it to come back.
    #[cfg(unix)]
    #[test]
    fn a_build_replaced_while_it_ran_is_not_the_one_found_too_old() {
        let usage = "echo '用法：agent-office say --host claude|cursor'";
        let mut room = idle_with("which-build", &format!("{usage}; exit 1"));
        let store = Store::at(&room.dir);
        room.queue(OP, "sid", "选蓝色");
        let exe = room.desk.deliveries.exe.clone();
        let build = build_of(&exe).unwrap();
        let old = deliver(&store, &exe, OP, None).unwrap_err();
        assert_eq!(old, NoAnswer::TooOld(build));
        room.desk.deliveries.exe = program(
            &room.dir,
            &format!("{usage}; echo >> agent-office-stub; exit 1"),
        );
        let replaced = deliver(&store, &exe, OP, None).unwrap_err();
        assert!(matches!(replaced, NoAnswer::Failed(_)), "{replaced:?}");
    }

    fn within(secs: u64, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(secs),
                "{what} took over {secs} s"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A stand-in waits for its test, and can outlive it. With its folder gone
    /// it once went on for as long as the machine was up, unseen.
    #[cfg(unix)]
    #[test]
    fn a_stand_in_ends_when_its_folder_goes() {
        let root = scratch("desk-folder-goes");
        let exe = program(&root, "while [ ! -e go ]; do pause; done");
        let mut child = Command::new(&exe)
            .args(["say", "--deliver"])
            .spawn()
            .unwrap();
        std::fs::create_dir(root.join("bin")).unwrap();
        let start = root.join("bin/start");
        write_script(&start, &stand_in(&root, "bin/start", START));
        let out = crate::atomic::tests::output(Command::new(&start).arg("1"));
        let pid: i32 = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let began = pixtuoid_core::source::pid_start_marker(pid).expect("it runs");
        within(10, "the start", || still_running(&root).len() == 2);
        assert_eq!(child.try_wait().unwrap(), None);
        std::fs::remove_dir_all(&root).unwrap();
        let child = std::cell::RefCell::new(child);
        within(5, "the stand-in's end", || {
            child.borrow_mut().try_wait().unwrap().is_some()
        });
        within(5, "the session's end", || {
            pixtuoid_core::source::pid_start_marker(pid) != Some(began)
        });
    }

    /// A killed test lifts no hold and removes no folder. Only the clock ends
    /// what it left then, however slow the machine.
    #[cfg(unix)]
    #[test]
    fn a_stand_in_ends_by_the_clock_when_its_test_is_killed() {
        let limit = STAND_IN.lines().find(|l| l.starts_with("limit="));
        assert_eq!(limit, Some("limit=${AO_STAND_IN_LIMIT:-60}"));
        let mut room = Room::claude("killed");
        program(&room.dir, "while [ ! -e go ]; do pause; done");
        room.queue(OP, "sid", "选蓝色");
        let mut test = Command::new(std::env::current_exe().unwrap())
            .args(["remote::tests::as_a_program", "--exact", "--nocapture"])
            .env("AO_AS_PROGRAM", format!("killed {}", room.dir.display()))
            .env("AO_STAND_IN_LIMIT", "3")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        within(10, "the start", || still_running(&room.dir).len() == 1);
        // Its own child, not waited for yet, so the pid is still its.
        test.kill().unwrap();
        test.wait().unwrap();
        assert_eq!(still_running(&room.dir).len(), 1, "it outlives its test");
        within(8, "the end", || still_running(&room.dir).is_empty());
        assert!(!room.dir.join("go").exists());
        room.run(1);
    }

    /// The end of a test is when a last delivery is easily on its way. Were
    /// the folder removed under it, it would be left waiting.
    #[cfg(unix)]
    #[test]
    fn a_test_ends_only_after_the_delivery_it_just_started() {
        for i in 0..10 {
            let mut room = idle_with(
                &format!("last-{i}"),
                "echo started > started; while [ ! -e go ]; do pause; done; echo '{}'",
            );
            room.queue(OP, "sid", "选蓝色");
            room.run(1);
            assert_eq!(room.desk.deliveries.out.len(), 1);
            let dir = room.dir.clone();
            let start = Instant::now();
            drop(room);
            let took = start.elapsed();
            assert!(took < Duration::from_secs(10), "{i}: {took:?}");
            assert!(!dir.exists(), "{i}");
        }
    }

    /// The try before may have sent it and died before it could say so. What
    /// the window last read of the journal does not know that.
    #[cfg(unix)]
    #[test]
    fn a_message_no_longer_queued_is_not_tried_again() {
        let room = idle_with("over", "echo '{}'");
        let exe = room.desk.deliveries.exe.clone();
        let store = Store::at(&room.dir);
        room.queue(OP, "sid", "选蓝色");
        deliver(&store, &exe, OP, None).unwrap();
        assert_eq!(calls(&room, ""), 1);
        let begin = room.row();
        room.op(OpKind::Say, OpPhase::Begin, OP, begin);
        let cut_off = deliver(&store, &exe, OP, None).unwrap();
        ended(&room, &json!({"ok":true,"queued":false}));
        let over = deliver(&store, &exe, OP, None).unwrap();
        assert_eq!(
            (&cut_off["queued"], &over["queued"]),
            (&false.into(), &false.into())
        );
        std::fs::remove_file(room.dir.join("ops.jsonl")).unwrap();
        std::fs::create_dir(room.dir.join("ops.jsonl")).unwrap();
        assert!(
            deliver(&store, &exe, OP, None).is_err(),
            "it cannot be told"
        );
        assert_eq!(calls(&room, ""), 1);
    }

    /// The text is deleted as the message ends. Sent before it was put aside,
    /// a message that failed could not be quoted to whoever has to send it
    /// again.
    #[cfg(unix)]
    #[test]
    fn nothing_is_sent_before_its_text_is_safe() {
        let mut room = idle_with("unsaved", "echo '{}'");
        room.queue(OP, "sid", "选蓝色");
        // The state cannot be replaced.
        let tmp = room.dir.join("watch-state.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        room.run(30);
        assert!(room.desk.deliveries.tried.is_empty());
        assert!(room.task("sid").queued.is_some(), "and it stays queued");
        room.restart();
        std::fs::remove_dir(&tmp).unwrap();
        // Its text cannot be read, which is not an empty text either.
        let body = room.dir.join(format!("queue/{OP}.json"));
        let kept = std::fs::read(&body).unwrap();
        std::fs::write(&body, "{").unwrap();
        // Long enough to be settled again, so only its text is missing.
        room.run(20);
        assert!(
            room.desk
                .log
                .as_ref()
                .unwrap()
                .tracked("sid")
                .unwrap()
                .settled
        );
        assert!(room.desk.deliveries.tried.is_empty());
        std::fs::write(&body, kept).unwrap();
        room.run(1);
        until(&mut room, "the delivery", |r| {
            calls(r, "say --deliver") == 1
        });
        let saved = std::fs::read_to_string(room.dir.join("watch-state.json")).unwrap();
        assert!(saved.contains("选蓝色"));
        #[cfg(unix)]
        assert_eq!(
            crate::atomic::tests::mode(&room.dir.join("watch-state.json")),
            0o600
        );
    }

    /// Ends `OP` the way the real `deliver` does: the row, then the body.
    fn ended(room: &Room, receipt: &Value) {
        room.end(OpKind::Say, receipt.clone());
        std::fs::remove_file(room.dir.join(format!("queue/{OP}.json"))).unwrap();
    }

    /// The window can go down between the delivery's last word and its own.
    /// The next one has to tell the failure, once, with the whole message; a
    /// message that arrived or was cancelled is told by nobody, and none of
    /// them is kept after that.
    #[test]
    fn a_failure_is_told_by_the_next_window_with_the_whole_message() {
        let message = format!("选蓝色{}结束", "很长".repeat(700));
        for (name, receipt, told) in [
            (
                "stale",
                json!({"ok":false,"code":"stale","retry":"new_op","error":"后来有了新消息"}),
                true,
            ),
            ("sent", json!({"ok":true,"queued":false}), false),
            (
                "cancelled",
                json!({"ok":false,"code":"cancelled","retry":"new_op"}),
                false,
            ),
        ] {
            let mut room = Room::claude(&format!("ended-{name}"));
            room.queue(OP, "sid", &message);
            room.run(1);
            ended(&room, &receipt);
            let state = room.dir.join("watch-state.json");
            let before = std::fs::read(&state).unwrap();
            for _ in 0..3 {
                room.restart();
                room.run(10);
            }
            // Down again after telling it and before remembering that.
            std::fs::write(&state, before).unwrap();
            room.restart();
            room.run(10);
            let events = room.events();
            assert_eq!(events.len(), usize::from(told), "{name}: {events:?}");
            if let Some(event) = events.first() {
                assert_eq!(event.key, format!("queue:{OP}"));
                assert!(event.text.contains(&message), "{}", event.text);
            }
            let saved = std::fs::read_to_string(&state).unwrap();
            assert!(!saved.contains("选蓝色"), "{name}");
            assert!(room.task("sid").queued.is_none());
        }
    }

    /// The journal is what outlives a window, so it alone decides. A delivery
    /// that could not write its end may still say on its way out that it
    /// sent it, or was told "no longer queued" of one that is: going by that,
    /// this window and the next would tell their owner different things.
    #[cfg(unix)]
    #[test]
    fn what_a_delivery_prints_never_outweighs_the_journal() {
        // It had begun, sent it, and could not write its end.
        let mut room = idle_with(
            "printed-sent",
            r#"cat begin.json >> ops.jsonl; echo '{"ok":true,"op":"say","queued":false,"sent":true}'"#,
        );
        let begin = serde_json::to_string(&room.row()).unwrap() + "\n";
        std::fs::write(room.dir.join("begin.json"), begin).unwrap();
        room.queue(OP, "sid", "选蓝色");
        room.run(1);
        until(&mut room, "the delivery", |r| {
            calls(r, "say --deliver") == 1 && r.desk.deliveries.out.is_empty()
        });
        for _ in 0..3 {
            due(&mut room);
            room.now += Duration::from_secs(5);
            room.since_poll = 0;
            room.run(5);
        }
        let stuck = |room: &Room| -> Vec<String> {
            let events = room.events().into_iter();
            events
                .filter(|e| e.kind == Kind::Stuck)
                .map(|e| e.text)
                .collect()
        };
        let told = stuck(&room);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].starts_with("不确定排队的消息有没有送到"),
            "{}",
            told[0]
        );
        assert!(told[0].ends_with("原文：选蓝色"), "{}", told[0]);
        assert_eq!(calls(&room, "say --deliver"), 1, "never run again");
        room.restart();
        room.run(20);
        assert_eq!(stuck(&room), told);

        // These two are only how things stand, not how it ended.
        for (name, says) in [
            (
                "gone",
                r#"{"ok":true,"op":"deliver","queued":false,"state":"done"}"#,
            ),
            (
                "unknown",
                r#"{"ok":true,"op":"deliver","queued":false,"state":"unknown"}"#,
            ),
            (
                "waiting",
                r#"{"ok":true,"op":"deliver","queued":true,"blocked_by":"busy","other":null}"#,
            ),
        ] {
            let mut room = idle_with(&format!("printed-{name}"), &format!("echo '{says}'"));
            room.queue(OP, "sid", "选蓝色");
            for n in 1..=2 {
                due(&mut room);
                room.run(1);
                until(&mut room, name, |r| r.desk.deliveries.out.is_empty());
                assert_eq!(calls(&room, "say --deliver"), n, "{name} is tried again");
            }
            room.run(20);
            assert!(stuck(&room).is_empty(), "{name}");
            assert_eq!(room.task("sid").queued.unwrap().text, "选蓝色", "{name}");
        }
    }

    /// Failures from over a month ago are not told: their events may be gone,
    /// and they would be told twice. One that waited for a month failed only
    /// now. Dated by when it was queued, it would be the one never told.
    #[test]
    fn a_message_that_waited_over_a_month_is_told_when_it_fails() {
        const DAY: u64 = 24 * 60 * 60;
        for (name, queued, ended, told) in [
            ("waited", 45, 0, true),
            ("recent", 31, 29, true),
            ("long-ago", 45, 31, false),
        ] {
            let mut room = Room::claude(&format!("month-{name}"));
            let start = room.now;
            let ago = |days: u64| start - Duration::from_secs(days * DAY);
            room.now = ago(queued);
            room.queue(OP, "sid", "选蓝色");
            room.run(1);
            room.now = ago(ended);
            super::tests::ended(
                &room,
                &json!({"ok":false,"code":"stale","retry":"new_op","sent":false,
                    "error":"没有送到：这条消息已经排队超过 30 天，不再发给 DSH"}),
            );
            // The window was down as it ended.
            room.now = start;
            for _ in 0..3 {
                room.restart();
                room.run(10);
            }
            let events = room.events();
            assert_eq!(events.len(), usize::from(told), "{name}: {events:?}");
            if let Some(event) = events.first() {
                assert!(event.text.contains("超过 30 天"), "{}", event.text);
                assert!(
                    event.text.contains("现在的状态和最新消息"),
                    "{}",
                    event.text
                );
            }
        }
    }

    /// What the receipt says of sending decides if there is news and how it
    /// reads, here and in every window after: one that changed its mind would
    /// tell it again, and one told of a message that did arrive sends it twice.
    #[test]
    fn each_word_on_sending_is_told_once_however_often_the_window_restarts() {
        for (name, sent, first) in [
            ("no", Some(json!(false)), Some("排队的消息没有送到")),
            ("unsure", Some(Value::Null), Some("不确定")),
            ("missing", None, Some("不确定")),
            ("yes", Some(json!(true)), None),
        ] {
            let mut room = Room::claude(&format!("sent-{name}"));
            room.queue(OP, "sid", "选蓝色");
            room.run(1);
            let mut receipt =
                json!({"ok":false,"code":"wake_failed","retry":"check","error":"原因"});
            if let Some(sent) = sent {
                receipt["sent"] = sent;
            }
            ended(&room, &receipt);
            for _ in 0..4 {
                room.run(20);
                room.restart();
            }
            let told: Vec<String> = room.events().into_iter().map(|e| e.text).collect();
            assert_eq!(told.len(), usize::from(first.is_some()), "{name}: {told:?}");
            if let Some(first) = first {
                assert!(told[0].starts_with(first), "{name}: {}", told[0]);
                assert!(told[0].ends_with("原文：选蓝色"), "{name}: {}", told[0]);
            }
            let saved = std::fs::read_to_string(room.dir.join("watch-state.json")).unwrap();
            assert!(!saved.contains("选蓝色"), "{name}");
        }
    }

    /// A delivery cut off part way may have sent it. Its owner has to look,
    /// and nothing may send it again.
    #[cfg(unix)]
    #[test]
    fn a_delivery_cut_off_part_way_is_told_as_uncertain_and_never_run_again() {
        let mut room = idle_with("cut-off", "echo '{}'");
        room.queue(OP, "sid", "选蓝色");
        let more = room.row();
        room.op(OpKind::Say, OpPhase::Begin, OP, more);
        room.now += Duration::from_secs(2);
        room.since_poll = 0;
        room.run(20);
        assert!(room.desk.deliveries.tried.is_empty());
        let told: Vec<OfficeEvent> = room
            .events()
            .into_iter()
            .filter(|e| e.kind == Kind::Stuck)
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].text.starts_with("不确定"), "{}", told[0].text);
        // Cut off for good, it does not hide what the session does.
        assert_eq!(room.task("sid").run, RunState::Idle);
    }

    /// What failed with nothing done to the session was already answered.
    #[test]
    fn a_direct_reply_that_was_refused_is_not_told_again() {
        let mut room = Room::claude("refused");
        let begin = room.row();
        room.op(OpKind::Say, OpPhase::Begin, OP, begin);
        room.end(
            OpKind::Say,
            json!({"ok":false,"code":"busy","retry":"new_op"}),
        );
        room.run(20);
        assert!(room.events().is_empty());
    }

    /// The whole of it with real processes. `claude` hangs, its transcript
    /// cannot be read and the delivery is stuck part way: the window goes on
    /// drawing. It restarts meanwhile. The delivery survives it, the new
    /// window's own finds the lock taken, and the message arrives once.
    #[cfg(unix)]
    #[test]
    fn a_stuck_claude_and_delivery_neither_hold_the_window_nor_repeat_a_message() {
        let room = Room::claude("stuck");
        room.queue(OP, "sid", "选蓝色");
        let end = OpRow {
            phase: OpPhase::End,
            receipt: Some(json!({"ok":true,"queued":false})),
            ..room.row()
        };
        std::fs::write(
            room.dir.join("end.json"),
            serde_json::to_string(&end).unwrap() + "\n",
        )
        .unwrap();
        // Holds its lock the way the real one holds its operation's.
        let exe = program(
            &room.dir,
            "if ! mkdir lock 2>/dev/null; then echo '{\"ok\":true,\"queued\":true,\"blocked_by\":\"locked\",\"other\":null}'; exit 0; fi\n\
             while [ ! -e go ]; do pause; done\n\
             echo sent >> sent; cat end.json >> ops.jsonl",
        );
        let hung = room.dir.join("claude-stub");
        // Answers each window once, or there would be nothing to deliver.
        let answer = json!([{"id":"abc","sessionId":"sid","kind":"background",
            "status":"idle","state":"done","pid":10}]);
        let script = format!(
            "#!/bin/sh\ncd '{}' || exit 9\nif mkdir answered 2>/dev/null; then echo '{answer}'; exit 0; fi\nexec sleep 30\n",
            room.dir.display()
        );
        write_script(&hung, &script);
        let open = || {
            let hung = hung.clone();
            let outside = Outside {
                exe: exe.clone(),
                dsh_logs: None,
                inspect: Box::new(|_, _, _| turn(100, "好")),
                written: Box::new(|_, _| Ok(None)),
            };
            let _ = std::fs::remove_dir(room.dir.join("answered"));
            Office::start_with(Store::at(&room.dir), move || Some(hung.clone()), outside)
        };
        let look = |office: &Office| {
            let start = Instant::now();
            office.show(Seen {
                at: Instant::now(),
                agents: Vec::new(),
                facts: HashMap::new(),
                waiting: true,
            });
            drop(office.calibration());
            let took = start.elapsed();
            assert!(took < Duration::from_millis(100), "{took:?}");
        };
        let draw_until = |office: &Office, what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "waited for {what}"
                );
                look(office);
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let window = open();
        draw_until(&window, "the delivery", &|| room.dir.join("lock").exists());
        drop(window);
        let window = open();
        draw_until(&window, "the second delivery", &|| {
            calls(&room, "say --deliver") == 2
        });
        assert!(!room.dir.join("sent").exists());
        std::fs::write(room.dir.join("go"), "").unwrap();
        draw_until(&window, "the message", &|| room.dir.join("sent").exists());
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(4) {
            look(&window);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(room.dir.join("sent")).unwrap(),
            "sent\n"
        );
        assert_eq!(calls(&room, "say --deliver"), 2);
        assert!(room.task("sid").queued.is_none());
        assert_eq!(room.ids(), ["t1:result:1"], "told once, and before it");
    }

    /// Not a test: the program the windows below run. The real one is not
    /// always built with these tests, or is an older one, so they run
    /// themselves as it, with what it was asked in `AO_AS_PROGRAM`.
    #[cfg(unix)]
    #[test]
    fn as_a_program() {
        let Ok(asked) = std::env::var("AO_AS_PROGRAM") else {
            return;
        };
        if let Some(root) = asked.strip_prefix("window ") {
            return as_a_window(Path::new(root));
        }
        if let Some(root) = asked.strip_prefix("listing ") {
            return as_a_listing_desk(Path::new(root));
        }
        if let Some(root) = asked.strip_prefix("killed ") {
            return as_a_killed_test(Path::new(root));
        }
        let args: Vec<&str> = asked.split(' ').collect();
        // Its own line: the test harness has begun one.
        println!();
        std::process::exit(crate::control::cli(args[0], &args[1..]).unwrap_or(1));
    }

    /// Not a test either: a window's thread wired as the real one is, until
    /// `quit` appears, the folder goes, or a minute is up.
    #[cfg(unix)]
    fn as_a_window(root: &Path) {
        let running = root.join(format!("running.window.{}", std::process::id()));
        std::fs::write(&running, "").unwrap();
        let office = Office::start_as(root.join("program"));
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(60)
            && root.join("row").exists()
            && !root.join("quit").exists()
        {
            office.show(Seen {
                at: Instant::now(),
                agents: Vec::new(),
                facts: HashMap::new(),
                waiting: false,
            });
            std::thread::sleep(Duration::from_millis(200));
        }
        drop(office);
        let _ = std::fs::remove_file(&running);
    }

    /// Listing once a look went through every project for every task, every
    /// second; keeping the list would miss the second file of a session, and
    /// tell of the wrong conversation. When it fails, nothing can be told of
    /// any of them, which is not that they are gone.
    #[cfg(unix)]
    #[test]
    fn one_tick_lists_the_transcripts_once_and_the_next_lists_them_again() {
        let root = scratch("desk-listing");
        // In a process of its own: where they are is in the environment.
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["remote::tests::as_a_program", "--exact", "--nocapture"])
            .env_clear()
            .env("AGENT_OFFICE_LANG", "zh")
            .env("AGENT_OFFICE_SOCKET", root.join("s.sock"))
            .env("HOME", root.join("home"))
            .env("TMPDIR", &root)
            .env("CLAUDE_CONFIG_DIR", root.join("claude"))
            .env("AO_AS_PROGRAM", format!("listing {}", root.display()))
            .stdin(Stdio::null())
            .status()
            .unwrap();
        // Not taken on trust: a filter that matches nothing passes as well.
        assert!(status.success() && root.join("checked").exists());
        close(&root);
    }

    #[cfg(unix)]
    fn as_a_listing_desk(root: &Path) {
        static LISTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let list = || {
            LISTS.fetch_add(1, Ordering::SeqCst);
            Transcripts::list()
        };
        let lists = || LISTS.swap(0, Ordering::SeqCst);
        let projects = root.join("claude/projects");
        let say = |project: &str, sid: &str, text: &str| {
            let dir = projects.join(project);
            std::fs::create_dir_all(&dir).unwrap();
            let human = json!({"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:01.000Z",
                "origin":{"kind":"human"},"message":{"content":"写接口"}});
            let says = json!({"type":"assistant","message":{"content":[
                {"type":"text","text":text}]}});
            let over = json!({"type":"system","subtype":"turn_duration"});
            let lines = format!("{human}\n{says}\n{over}\n");
            std::fs::write(dir.join(format!("{sid}.jsonl")), lines).unwrap();
        };
        let mut room = Room::new("listing-inner");
        room.desk.outside.inspect = inspect_with(list);
        room.desk.outside.written = written_with(list);
        room.run(3);
        assert_eq!(lists(), 0, "nobody to look for");

        let ids = |range: std::ops::Range<u32>| {
            range.map(|i| format!("00000000-0000-4000-8000-00000000000{i}"))
        };
        for sid in ids(0..5) {
            room.dispatched("claude", &sid, &[]);
            say("a", &sid, "好");
            let mut row = json!({"id":"abc","sessionId":&sid,"kind":"background"});
            for (key, value) in cli(IDLE).as_object().unwrap() {
                row[key] = value.clone();
            }
            let parsed = claude_cli::parse_sessions(&json!([row]).to_string()).unwrap();
            room.sessions
                .insert(sid, parsed.into_iter().next().unwrap());
        }
        // These two are archived, so only `written` asks about them.
        for (i, sid) in ids(5..7).enumerate() {
            room.dispatched("claude", &sid, &[]);
            say("a", &sid, "好");
            let more = OpRow {
                at: unix(SystemTime::now()) + 10,
                session_id: Some(sid),
                receipt: Some(json!({"ok":true})),
                ..room.row()
            };
            let op_id = format!("00000000-0000-4000-8000-10000000000{i}");
            room.op(OpKind::Finish, OpPhase::End, &op_id, more);
        }
        room.now += Duration::from_secs(1000);
        room.since_poll = 0;
        for _ in 0..8 {
            room.run(1);
            assert_eq!(lists(), 1, "once for all seven");
        }
        assert_eq!(room.ids().len(), 5, "{:?}", room.ids());
        assert_eq!(room.desk.archived.len(), 2);

        // A second conversation of the first: from the next tick on, neither.
        let first = ids(0..1).next().unwrap();
        say("b", &first, "另一份");
        room.run(1);
        assert_eq!(lists(), 1);
        let read = |room: &Room, sid: &str| room.desk.turns[sid].transcript_at.is_some();
        assert!(!read(&room, &first));
        assert!(ids(1..5).all(|sid| read(&room, &sid)));
        room.run(20);
        assert_eq!(
            room.ids().len(),
            5,
            "and it is not told of: {:?}",
            room.ids()
        );

        // No list at all. The archived ones are followed, not taken for gone.
        lists();
        std::fs::rename(&projects, root.join("away")).unwrap();
        for _ in 0..3 {
            room.desk.archived.clear();
            room.run(2);
            assert_eq!(lists(), 2);
            assert!(room.desk.archived.values().all(|(_, went_on)| *went_on));
            assert!(ids(0..7).all(|sid| !read(&room, &sid)));
        }
        assert_eq!(room.desk.archived.len(), 2);
        assert_eq!(room.desk.said, 1, "one list failed, not seven sessions");
        std::fs::rename(root.join("away"), &projects).unwrap();
        room.desk.archived.clear();
        room.run(2);
        assert!(ids(1..5).all(|sid| read(&room, &sid)));
        assert!(room.desk.archived.values().all(|(_, went_on)| !went_on));
        assert_eq!(room.ids().len(), 5, "nor told again: {:?}", room.ids());
        std::fs::write(root.join("checked"), "").unwrap();
    }

    /// Not a test either: a test that has a delivery out, to be killed.
    #[cfg(unix)]
    fn as_a_killed_test(root: &Path) {
        let _ = deliver(&Store::at(root), &root.join("agent-office-stub"), OP, None);
    }

    /// A `claude` with one session, `SID`. `hold-wake` stops it where it wakes
    /// the session, and a hold that nobody lifts ends it there, with nothing
    /// started. A session's process ends when its `alive` file goes.
    #[cfg(unix)]
    const CLAUDE: &str = r#"
# What had been told when a delivery first touched the session.
told() { [ -e told-before ] || cat state/events.jsonl > told-before 2> /dev/null; }
row() { printf '[{"id":"SHORT","sessionId":"SID","kind":"background"%s}]' "$1" > row.tmp && mv row.tmp row; }
case "$1" in
auth) echo '{"loggedIn":true}' ;;
agents) cat row ;;
stop)
    echo stop >> did
    told
    if [ -e stop-does-nothing ]; then echo 'stopped SHORT'; exit 0; fi
    case "$(cat row)" in
    *blocked*) row ',"state":"stopped"' ;;
    *) row ',"state":"done"' ;;
    esac
    old=$(cat current)
    (sleep 0.2; rm -f "alive.$old") < /dev/null > /dev/null 2>&1 & ;;
--bg)
    echo "$@" >> did
    told
    while [ -e hold-wake ]; do
        touch at-wake
        pause
    done
    pid=$(./bin/start 2)
    printf '{"type":"user","uuid":"u2","timestamp":"%s","origin":{"kind":"human"},"message":{"content":"TEXT"}}\n{"type":"assistant","message":{"content":[{"type":"text","text":"收到"}]}}\n{"type":"system","subtype":"turn_duration"}\n' "$(date -u +%Y-%m-%dT%H:%M:%S.000Z)" >> claude/projects/p/SID.jsonl
    row ",\"status\":\"idle\",\"state\":\"done\",\"pid\":$pid"
    echo 'backgrounded · SHORT · task' ;;
*) echo "other $*" >> did; exit 9 ;;
esac
"#;

    /// Starts a session's process, its parent gone, and says its pid.
    #[cfg(unix)]
    const START: &str = r#"
echo "$1" > current
touch "alive.$1" "running.session.$1"
(
    trap 'rm -f "ROOT/running.session.'"$1"'"' EXIT
    while [ -e "alive.$1" ]; do pause; done
) < /dev/null > /dev/null 2>&1 &
echo $!
"#;

    #[cfg(unix)]
    const SID: &str = "1a2b3c4d-5e6f-4a1b-8c2d-0123456789ab";
    #[cfg(unix)]
    const SHORT: &str = "1a2b3c4d";

    /// Windows, one after another, over one state directory, with the real
    /// `say` and `say --deliver` in processes of their own and a stand-in `claude`.
    /// No run can reach a real host: each has its own home, socket and
    /// configuration, and a `PATH` with only the stand-in.
    #[cfg(unix)]
    struct Building {
        root: PathBuf,
        text: String,
        _socket: std::os::unix::net::UnixListener,
    }

    #[cfg(unix)]
    impl Building {
        /// A message is queued, for a session at work.
        fn new(name: &str) -> Self {
            Self::replied(name, "做完了")
        }

        /// The same, its last reply being `reply`.
        fn replied(name: &str, reply: &str) -> Self {
            // Short: a socket's path may have about a hundred characters.
            let root = scratch(&format!("win-{name}"));
            for dir in ["state", "home", "bin", "repo", "claude/projects/p"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let socket = std::os::unix::net::UnixListener::bind(root.join("state/s.sock"));
            let building = Self {
                text: format!("选蓝色{}结束", "很长".repeat(700)),
                _socket: socket.unwrap(),
                root,
            };
            let at = |name: &str| building.root.join(name).display().to_string();
            let claude = CLAUDE
                .replace("SHORT", SHORT)
                .replace("SID", SID)
                .replace("TEXT", &building.text);
            let script = |name: &str, body: &str| {
                let text = stand_in(&building.root, name, body);
                write_script(&building.root.join(name), &text);
            };
            script("bin/claude", &claude);
            script("bin/start", START);
            let me = std::env::current_exe().unwrap().display().to_string();
            let program = format!(
                "echo \"$*\" >> '{calls}'\n\
                 while [ \"$1 $2\" = 'say --deliver' ] && [ -e '{hold}' ]; do\n\
                 touch '{begun}'; pause\n\
                 done\n\
                 /usr/bin/env -i AGENT_OFFICE_LANG=zh AGENT_OFFICE_SUMMARY=off \
                 AGENT_OFFICE_SOCKET='{socket}' HOME='{home}' PATH='{bin}' \
                 CLAUDE_CONFIG_DIR='{config}' CURSOR_CONFIG_DIR='{home}/cursor' \
                 CODEX_HOME='{home}/codex' DSH_HOME='{home}/dsh' AO_AS_PROGRAM=\"$*\" \
                 ${{AGENT_OFFICE_TOLD+\"AGENT_OFFICE_TOLD=$AGENT_OFFICE_TOLD\"}} \
                 '{me}' remote::tests::as_a_program --exact --nocapture > '{said}'.$$ 2> '{said}'.err.$$\n\
                 code=$?\n\
                 {{ echo \"$1 exited with $code\"; tail -n 1 '{said}'.$$; cat '{said}'.err.$$; }} >> '{said}'\n\
                 tail -n 1 '{said}'.$$\n\
                 while [ -e '{linger}' ] && grep -q '\"phase\":\"end\"' '{ops}'; do\n\
                 touch '{over}'; pause\n\
                 done\n\
                 exit $code\n",
                calls = at("calls"),
                hold = at("hold-deliver"),
                begun = at("at-deliver"),
                said = at("said"),
                socket = at("state/s.sock"),
                home = at("home"),
                bin = at("bin"),
                config = at("claude"),
                linger = at("linger"),
                over = at("is-over"),
                ops = at("state/ops.jsonl"),
            );
            script("program", &program);
            let row = LedgerRow::new(SID, "claude", "backend", &at("repo"), "写接口");
            building.store().append_ledger(row).unwrap();
            let human = |second: u32, text: &str| {
                json!({"type":"user","uuid":format!("u{second}"),
                    "timestamp":format!("2026-01-01T00:00:{second:02}.000Z"),
                    "origin":{"kind":"human"},"message":{"content":text}})
            };
            let says = json!({"type":"assistant","message":{"content":[
                {"type":"text","text":reply}]}});
            let over = json!({"type":"system","subtype":"turn_duration"});
            building.write(
                &format!("claude/projects/p/{SID}.jsonl"),
                &format!("{}\n{says}\n{over}\n", human(1, "写接口")),
            );
            std::fs::create_dir_all(building.root.join(format!("claude/jobs/{SHORT}"))).unwrap();
            let flight = json!({"tasks":0,"queued":0,"kinds":[],"drainableMonitors":0});
            let job = json!({"sessionId":SID,"state":"done","inFlight":flight});
            building.write(&format!("claude/jobs/{SHORT}/state.json"), &job.to_string());
            // Not this test's child: ended, it has to be gone.
            let mut start = Command::new(building.root.join("bin/start"));
            let out = crate::atomic::tests::output(start.arg("1"));
            let pid = String::from_utf8(out.stdout).unwrap();
            building.write("pid", pid.trim());
            building.session(&format!(
                r#","status":"busy","state":"working","pid":{}"#,
                pid.trim()
            ));
            let out = crate::atomic::tests::output(
                Command::new(building.root.join("program"))
                    .args(["say", "--task", "1", "--queue", "--op-id", OP, "--"])
                    .arg(&building.text),
            );
            let said = String::from_utf8(out.stdout).unwrap();
            let receipt: Value = serde_json::from_str(said.lines().last().unwrap()).unwrap();
            assert_eq!(receipt["queued"], true, "{receipt}");
            building
        }

        fn store(&self) -> Store {
            Store::at(&self.root.join("state"))
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.root.join(name), text).unwrap();
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.root.join(name)).unwrap_or_default()
        }

        fn has(&self, name: &str) -> bool {
            self.root.join(name).exists()
        }

        fn remove(&self, name: &str) {
            std::fs::remove_file(self.root.join(name)).unwrap();
        }

        fn session(&self, fields: &str) {
            let row =
                format!(r#"[{{"id":"{SHORT}","sessionId":"{SID}","kind":"background"{fields}}}]"#);
            self.write("row.new", &row);
            std::fs::rename(self.root.join("row.new"), self.root.join("row")).unwrap();
        }

        /// The turn it was busy with is over.
        fn settle(&self) {
            let pid = self.read("pid");
            self.session(&format!(
                r#","status":"idle","state":"done","pid":{}"#,
                pid.trim()
            ));
        }

        fn open(&self) -> Office {
            let claude = self.root.join("bin/claude");
            let log = self.root.join(format!("claude/projects/p/{SID}.jsonl"));
            let outside = Outside {
                exe: self.root.join("program"),
                dsh_logs: None,
                // Its own environment is not the stand-in's. This only says
                // when to try: the delivery looks for itself.
                inspect: Box::new(move |_, _, _| Turn {
                    agents: Known::No,
                    agents_running: Known::No,
                    ..claude_state::inspect_log(&log)
                }),
                written: Box::new(|_, _| Ok(None)),
            };
            Office::start_with(self.store(), move || Some(claude.clone()), outside)
        }

        /// What was seen of a session that asked and was left for eight hours:
        /// its process ends, after writing three more lines, and its `state`
        /// stays.
        fn fall_asleep(&self, state: &str) {
            self.remove("alive.1");
            self.wait("its end", || !self.has("running.session.1"));
            let log = self.root.join(format!("claude/projects/p/{SID}.jsonl"));
            let last = ["last-prompt", "data-flow-records", "cost-state"].map(|kind| {
                json!({"type":kind,"sessionId":SID,"lastPrompt":"写接口"}).to_string() + "\n"
            });
            let text = std::fs::read_to_string(&log).unwrap() + &last.concat();
            std::fs::write(&log, text).unwrap();
            let file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            // 2026-01-01T08:00:01Z, eight hours after the message.
            let ended = UNIX_EPOCH + Duration::from_secs(1_767_254_401);
            file.set_modified(ended).unwrap();
            let flight = json!({"tasks":0,"queued":0,"kinds":[],"drainableMonitors":0});
            let job = json!({"sessionId":SID,"state":state,"inFlight":flight});
            self.write(&format!("claude/jobs/{SHORT}/state.json"), &job.to_string());
            self.session(&format!(r#","state":"{state}""#));
        }

        /// A window in a process of its own, with the real `inspect`, which
        /// goes by that process's environment.
        fn open_process(&self) -> std::process::Child {
            let at = |name: &str| self.root.join(name);
            Command::new(std::env::current_exe().unwrap())
                .args(["remote::tests::as_a_program", "--exact", "--nocapture"])
                .env_clear()
                .env("AGENT_OFFICE_LANG", "zh")
                .env("AGENT_OFFICE_SUMMARY", "off")
                .env("AGENT_OFFICE_SOCKET", at("state/s.sock"))
                .env("HOME", at("home"))
                .env("PATH", at("bin"))
                .env("CLAUDE_CONFIG_DIR", at("claude"))
                .env("CURSOR_CONFIG_DIR", at("home/cursor"))
                .env("CODEX_HOME", at("home/codex"))
                .env("DSH_HOME", at("home/dsh"))
                .env("AO_AS_PROGRAM", format!("window {}", self.root.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        /// Asks it to end, which it does by itself.
        fn close_process(&self, mut window: std::process::Child) {
            self.write("quit", "");
            assert!(window.wait().unwrap().success());
            self.remove("quit");
        }

        fn shown(&self) -> Option<Task> {
            let snap: Value = serde_json::from_str(&self.read("state/remote-state.json")).ok()?;
            serde_json::from_value(snap["tasks"][0].clone()).ok()
        }

        fn wait(&self, what: &str, done: impl Fn() -> bool) {
            let start = Instant::now();
            while !done() {
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "waited for {what}\ncalls: {}\nsaid: {}\ndid: {}\nsession: {}\nops: {}\nstate: {}",
                    self.read("calls"),
                    self.read("said"),
                    self.read("did"),
                    self.read("row"),
                    self.read("state/ops.jsonl"),
                    self.saved()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn ended(&self) -> Option<Value> {
            let ops = self.store().ops().unwrap();
            let end = ops.into_iter().find(|r| r.phase == OpPhase::End)?;
            assert_eq!(end.op_id, OP);
            end.receipt
        }

        fn delivers(&self) -> usize {
            let calls = self.read("calls");
            calls
                .lines()
                .filter(|l| l.starts_with("say --deliver"))
                .count()
        }

        fn saved(&self) -> String {
            self.read("state/watch-state.json")
        }

        /// A new window, until it has had the time to do something wrong.
        fn look_again(&self) {
            let window = self.open();
            std::thread::sleep(Duration::from_secs(4));
            drop(window);
            // Its last tick may still be under way.
            std::thread::sleep(Duration::from_millis(1500));
        }

        /// Two more windows, each open past what any state has to hold for
        /// before it is told: what they add to the events was told again.
        fn watch_again(&self) {
            for _ in 0..2 {
                let window = self.open_process();
                std::thread::sleep(Duration::from_secs(8));
                self.close_process(window);
            }
        }

        fn events(&self) -> Vec<OfficeEvent> {
            read_jsonl(&self.root.join("state/events.jsonl")).unwrap()
        }

        /// It arrived, after `stops` stops, in the order its owner has to hear
        /// of things: what the turn before came to, as `first`, then this,
        /// then what it was woken to do. Each once, whatever windows follow.
        fn arrived_once(&self, stops: usize, first: (Kind, &str)) {
            self.arrived_after(stops, &[first]);
        }

        /// The same, after each of `first`.
        fn arrived_after(&self, stops: usize, first: &[(Kind, &str)]) {
            let receipt = self.ended().expect("it ended");
            assert_eq!(receipt["ok"], true, "{receipt}");
            assert_eq!(receipt["session_id"], SID);
            self.watch_again();
            let did = self.read("did");
            let wakes: Vec<&str> = did.lines().filter(|l| l.starts_with("--bg")).collect();
            assert_eq!(wakes, [format!("--bg --resume {SID} -- {}", self.text)]);
            assert_eq!(did.lines().count(), 1 + stops, "{did}");
            assert_eq!(did.matches("stop\n").count(), stops, "{did}");
            let before: Vec<OfficeEvent> = read_jsonl(&self.root.join("told-before")).unwrap();
            let said = |e: &OfficeEvent| (e.kind, e.turn, e.text.clone());
            let turn = |(kind, text): &(Kind, &str)| (*kind, 1, (*text).to_owned());
            let mut want: Vec<_> = first.iter().map(turn).collect();
            let before: Vec<_> = before.iter().map(said).collect();
            assert_eq!(before, want, "told before it was touched");
            want.push((Kind::Result, 2, "收到".into()));
            let all: Vec<_> = self.events().iter().map(said).collect();
            assert_eq!(all, want);
            assert!(
                !self.saved().contains("选蓝色"),
                "its text is kept no longer"
            );
        }
    }

    #[cfg(unix)]
    impl Drop for Building {
        fn drop(&mut self) {
            // What holds a delivery is lifted by `closed`, which ends it.
            close(&self.root);
        }
    }

    /// The window is restarted by every merge, so wherever a message happens
    /// to be it must still arrive, and only once: twice, the agent does the
    /// work again. Here before any delivery could send it, with the session
    /// down by the time the next window looks.
    #[cfg(unix)]
    #[test]
    fn a_message_queued_before_a_restart_arrives_once() {
        let b = Building::new("before");
        let window = b.open();
        b.wait("its text to be put aside", || b.saved().contains("选蓝色"));
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(b.delivers(), 0, "its turn is not over");
        drop(window);
        assert!(b.ended().is_none() && b.read("did").is_empty());
        // A process of its own that has ended, as after a Mac was restarted.
        b.session(r#","state":"done""#);
        let window = b.open();
        b.wait("the delivery", || b.ended().is_some());
        drop(window);
        b.arrived_once(0, (Kind::Result, "做完了"));
    }

    /// The same, with the window gone while the delivery has stopped the
    /// session and is waking it. Ended along with the window, it would leave
    /// the session down; run again by the next, it would wake it twice.
    #[cfg(unix)]
    #[test]
    fn a_restart_during_a_delivery_neither_ends_nor_repeats_it() {
        let b = Building::new("during");
        b.write("hold-wake", "");
        b.settle();
        let window = b.open();
        b.wait("the wake", || b.has("at-wake"));
        drop(window);
        b.look_again();
        assert!(b.ended().is_none(), "it is still held");
        b.remove("hold-wake");
        b.wait("the end", || b.ended().is_some());
        b.arrived_once(1, (Kind::Result, "做完了"));
    }

    /// The same, with the window gone once the delivery has written its end,
    /// before it could hear of it.
    #[cfg(unix)]
    #[test]
    fn a_restart_before_a_delivery_is_heard_of_does_not_repeat_it() {
        let b = Building::new("after");
        b.settle();
        b.write("linger", "");
        let window = b.open();
        b.wait("the end", || b.ended().is_some() && b.has("is-over"));
        drop(window);
        b.look_again();
        b.remove("linger");
        b.arrived_once(1, (Kind::Result, "做完了"));
    }

    /// Nothing is sent over somebody's newer message. The window that began
    /// the delivery is gone by then, and the text went with the queue entry:
    /// the next one still tells it, once, with all of it.
    #[cfg(unix)]
    #[test]
    fn a_real_delivery_that_is_too_late_is_told_once_by_the_next_window() {
        let b = Building::new("stale");
        b.write("hold-deliver", "");
        b.settle();
        let window = b.open();
        b.wait("the delivery", || b.has("at-deliver"));
        drop(window);
        // Its last tick must be over, or it could still tell of it.
        std::thread::sleep(Duration::from_millis(1500));
        let log = format!("claude/projects/p/{SID}.jsonl");
        let newer = json!({"type":"user","uuid":"mac","timestamp":"2026-01-01T00:00:30.000Z",
            "origin":{"kind":"human"},"message":{"content":"先别动"}});
        let over = json!({"type":"system","subtype":"turn_duration"});
        b.write(&log, &format!("{}{newer}\n{over}\n", b.read(&log)));
        b.remove("hold-deliver");
        b.wait("the end", || b.ended().is_some());
        let receipt = b.ended().unwrap();
        assert_eq!(
            (&receipt["ok"], &receipt["code"]),
            (&false.into(), &"stale".into())
        );
        // Its text goes after its end is written, never before.
        b.wait("its text to go", || {
            !b.has(&format!("state/queue/{OP}.json"))
        });
        assert!(!b.read("state/events.jsonl").contains("queue:"));
        assert!(b.saved().contains(&b.text));
        for _ in 0..3 {
            b.look_again();
        }
        let events: Vec<OfficeEvent> = read_jsonl(&b.root.join("state/events.jsonl")).unwrap();
        let told: Vec<&OfficeEvent> = events.iter().filter(|e| e.kind == Kind::Stuck).collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].text.ends_with(&b.text), "{}", told[0].text);
        assert!(!b.saved().contains("选蓝色"));
        assert_eq!(b.read("did"), "", "neither stopped nor woken");
    }

    /// What a real session does, and no stand-in did: a command it left
    /// running ends, word of that wakes it, it says what it came to, and only
    /// then is it idle. A message queued meanwhile was sent in that instant,
    /// and as the next turn began its owner was never told of this one.
    #[cfg(unix)]
    #[test]
    fn what_a_turn_came_to_is_told_before_a_queued_message_is_sent() {
        let b = Building::replied("came-to", "在跑，跑完告诉你");
        let log = b.root.join(format!("claude/projects/p/{SID}.jsonl"));
        let text = std::fs::read_to_string(&log).unwrap();
        let (human, rest) = text.split_once('\n').unwrap();
        let call = json!({"type":"assistant","message":{"id":"m0","content":[
            {"type":"tool_use","id":"call-1","name":"Bash",
                "input":{"command":"make","run_in_background":true}}]}});
        let started = json!({"type":"user","toolUseResult":{"backgroundTaskId":"bg-1"},
            "message":{"content":[{"type":"tool_result","tool_use_id":"call-1",
                "content":"started"}]}});
        let job = |tasks: u32, kinds: Value| {
            let flight = json!({"tasks":tasks,"queued":0,"kinds":kinds,"drainableMonitors":0});
            let job = json!({"sessionId":SID,"state":"working","inFlight":flight});
            b.write(&format!("claude/jobs/{SHORT}/state.json"), &job.to_string());
        };
        job(1, json!(["local_bash"]));
        std::fs::write(&log, format!("{human}\n{call}\n{started}\n{rest}")).unwrap();

        // Past every wait there is: while it works, nothing is even tried.
        let window = b.open_process();
        b.wait("the command to show", || {
            b.shown().is_some_and(|t| t.background)
        });
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(b.delivers(), 0);
        assert!(b.events().is_empty());

        let add = |line: Value| {
            let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()).unwrap();
        };
        job(0, json!([]));
        add(
            json!({"type":"user","origin":{"kind":"task-notification"},"message":{"content":
            "<task-notification><task-id>bg-1</task-id><tool-use-id>call-1</tool-use-id><status>completed</status></task-notification>"}}),
        );
        std::thread::sleep(Duration::from_secs(2));
        add(json!({"type":"assistant","message":{"id":"m9","content":[
            {"type":"text","text":"结论：跑通了"}]}}));
        add(json!({"type":"system","subtype":"turn_duration"}));
        std::thread::sleep(Duration::from_millis(300));
        b.settle();
        b.wait("the delivery", || b.ended().is_some());
        b.close_process(window);
        b.arrived_once(1, (Kind::Result, "结论：跑通了"));
    }

    /// The window told of the result and started the delivery. Before that
    /// holds the session, a command ends and the agent says something else in
    /// the same turn. Nothing but the reply itself shows that, and sent then,
    /// the message would take its place.
    #[cfg(unix)]
    #[test]
    fn a_reply_that_comes_as_a_delivery_starts_is_told_before_it_sends() {
        let b = Building::new("between");
        b.write("hold-deliver", "");
        b.settle();
        let window = b.open_process();
        b.wait("the delivery", || b.has("at-deliver"));
        assert_eq!(b.events().len(), 1, "only now is it started");
        let log = b.root.join(format!("claude/projects/p/{SID}.jsonl"));
        let lines = [
            json!({"type":"user","origin":{"kind":"task-notification"},
                "message":{"content":"<task-notification></task-notification>"}}),
            json!({"type":"assistant","message":{"id":"m9","content":[
                {"type":"text","text":"又做完一个"}]}}),
            json!({"type":"system","subtype":"turn_duration"}),
        ];
        let lines: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut file, lines.as_bytes()).unwrap();
        b.remove("hold-deliver");
        b.wait("the message", || b.ended().is_some());
        b.close_process(window);
        assert_eq!(b.delivers(), 2, "the first one left it queued");
        assert!(b.read("said").contains(r#""blocked_by":"locked""#));
        let first = [(Kind::Result, "做完了"), (Kind::Result, "又做完一个")];
        b.arrived_after(1, &first);
    }

    /// Each line is a moment the window may go, or a write may fail. At none
    /// of them may the message go first, nor the result be told twice.
    #[cfg(unix)]
    #[test]
    fn no_restart_or_failed_write_lets_a_message_overtake_the_result() {
        // Keeps what had been told when it ran, and leaves it queued.
        let keep = r#"[ -e told ] || { cat events.jsonl > copy; mv copy told; }; echo '{"ok":true,"op":"deliver","queued":true,"blocked_by":"locked","other":null}'"#;
        let at_work = |name: &str| {
            let mut room = Room::claude(&format!("overtake-{name}"));
            room.desk.deliveries.exe = program(&room.dir, keep);
            room.cli("sid", cli(BUSY));
            room.turn("sid", mid_turn(100));
            room.queue(OP, "sid", "选蓝色");
            // However often it looks, and whatever changes meanwhile.
            for i in 0..4 {
                due(&mut room);
                room.cli("sid", cli(if i % 2 == 0 { BUSY } else { IDLE }));
                room.run(20);
            }
            assert!(room.desk.deliveries.tried.is_empty(), "{name}: at work");
            room.cli("sid", cli(IDLE));
            room.turn("sid", turn(100, "结论"));
            room
        };
        let sent_after = |room: &mut Room, name: &str| {
            until(room, name, |r| r.dir.join("told").exists());
            let told: Vec<OfficeEvent> = read_jsonl(&room.dir.join("told")).unwrap();
            assert_eq!(told.len(), 1, "{name}: {told:?}");
            assert_eq!((told[0].kind, &*told[0].text), (Kind::Result, "结论"));
            room.run(20);
            room.restart();
            room.run(20);
            assert_eq!(room.ids(), ["t1:result:1"], "{name}");
        };

        let mut room = at_work("no-restart");
        room.run(5);
        assert!(room.desk.deliveries.tried.is_empty() && room.ids().is_empty());
        room.run(1);
        sent_after(&mut room, "no-restart");

        // Gone while it holds: the next window starts over, and tells it.
        let mut room = at_work("while-it-holds");
        for _ in 0..3 {
            room.run(5);
            assert!(room.desk.deliveries.tried.is_empty() && room.ids().is_empty());
            room.restart();
        }
        room.run(6);
        sent_after(&mut room, "while-it-holds");

        // Gone once it is told, before anything was started. Nothing new to
        // tell, the next one must not wait for something to.
        let mut room = at_work("told");
        room.desk.deliveries.too_old = build_of(&room.desk.deliveries.exe).ok();
        room.run(20);
        assert_eq!(room.ids(), ["t1:result:1"]);
        assert!(room.desk.deliveries.tried.is_empty());
        room.restart();
        room.run(5);
        assert!(
            room.desk.deliveries.tried.is_empty(),
            "nor on the last word"
        );
        room.run(1);
        sent_after(&mut room, "told");

        // Either file that cannot be written holds it back, and once it can
        // be the result is still told first.
        let mut room = at_work("no-events");
        let events = room.dir.join("events.jsonl");
        assert!(!events.exists());
        std::fs::create_dir(&events).unwrap();
        room.run(30);
        assert!(room.desk.deliveries.tried.is_empty());
        std::fs::remove_dir(&events).unwrap();
        room.run(10);
        sent_after(&mut room, "no-events");
        let mut room = at_work("no-state");
        let tmp = room.dir.join("watch-state.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        room.run(30);
        assert_eq!(room.ids(), ["t1:result:1"], "the event is the first write");
        assert!(room.desk.deliveries.tried.is_empty());
        std::fs::remove_dir(&tmp).unwrap();
        room.run(10);
        sent_after(&mut room, "no-state");

        // A summary may still make a question of it.
        let mut room = at_work("summary");
        let mut fact = hooked(Hook::Idle, UNIX_EPOCH);
        fact.summarizing = true;
        room.facts.insert("sid".into(), fact);
        room.run(35);
        assert!(room.desk.deliveries.tried.is_empty() && room.ids().is_empty());
        room.run(1);
        sent_after(&mut room, "summary");
    }

    /// The same turn can go on after its result: what it then says is another,
    /// and a question it then asks is told before the answer to the old one is
    /// even tried, which is where that is found out.
    #[cfg(unix)]
    #[test]
    fn each_thing_a_turn_says_is_told_before_the_next_try() {
        let keep = r#"cat events.jsonl > "told-$(ls | grep -c '^told-')"; echo '{"ok":true,"op":"deliver","queued":true,"blocked_by":"background","other":null}'"#;
        let mut room = idle_with("each-thing", keep);
        let tries = |room: &Room| calls(room, "say --deliver");
        room.queue(OP, "sid", "选蓝色");
        room.run(1);
        until(&mut room, "the first try", |r| {
            tries(r) == 1 && r.desk.deliveries.out.is_empty()
        });
        for (n, reply) in ["子代理做完了", "问：红还是蓝", "问：大还是小"]
            .into_iter()
            .enumerate()
        {
            room.cli("sid", cli(BUSY));
            room.turn("sid", mid_turn(100));
            due(&mut room);
            room.run(40);
            room.cli("sid", cli(IDLE));
            room.turn("sid", turn(100, reply));
            let holds = if reply.starts_with("问") { 3 } else { 5 };
            due(&mut room);
            room.run(holds);
            assert_eq!(tries(&room), n + 1, "before {reply} is told");
            room.run(1);
            until(&mut room, reply, |r| {
                tries(r) == n + 2 && r.desk.deliveries.out.is_empty()
            });
            let told: Vec<OfficeEvent> =
                read_jsonl(&room.dir.join(format!("told-{}", n + 1))).unwrap();
            assert_eq!(told.len(), n + 2);
            assert_eq!(told[n + 1].text, reply);
        }
    }

    /// A session can leave the list just as its turn ends. Nothing is told of
    /// that by itself, but a message must not take the place of what the turn
    /// came to: nobody would hear of it any more.
    #[test]
    fn a_result_not_told_yet_goes_first_even_when_its_session_left_the_list() {
        for (reply, kind) in [("结论", Kind::Result), ("问：红还是蓝", Kind::Waiting)] {
            let mut room = Room::claude(&format!("left-{kind:?}"));
            room.cli("sid", cli(IDLE));
            room.turn("sid", turn(100, reply));
            room.queue(OP, "sid", "选蓝色");
            // Two seconds by the last look: no state is told before three.
            room.run(1);
            room.sessions.clear();
            room.since_poll = 0;
            room.run(2);
            assert!(room.desk.deliveries.tried.is_empty(), "{kind:?}: not told");
            assert!(room.ids().is_empty());
            room.run(10);
            let told: Vec<Kind> = room.events().iter().map(|e| e.kind).collect();
            assert_eq!(told, [kind]);
            assert_eq!(room.desk.deliveries.tried.len(), 1);
            room.restart();
            room.run(20);
            assert_eq!(room.ids().len(), 1, "once, whichever way it was seen");
            assert_eq!(room.desk.deliveries.tried.len(), 1);
        }
        // With nothing queued, leaving the list still says nothing.
        let mut room = Room::claude("left-nothing-queued");
        room.turn("sid", turn(100, "结论"));
        room.run(60);
        assert!(room.ids().is_empty(), "{:?}", room.ids());
        // Told as stopped, what it had said by then is not what it came to.
        let mut room = Room::claude("left-stopped");
        room.cli("sid", json!({"state":"stopped"}));
        room.turn("sid", turn(100, "说到一半"));
        room.run(10);
        assert_eq!(room.events()[0].outcome, Some(Outcome::Stopped));
        room.sessions.clear();
        room.since_poll = 0;
        room.queue(OP, "sid", "选蓝色");
        room.run(20);
        assert_eq!(room.ids(), ["t1:result:1"], "and not as done as well");
        assert_eq!(room.desk.deliveries.tried.len(), 1);
        // A turn after that one is another matter.
        room.turn("sid", turn(200, "这次做完了"));
        room.run(10);
        assert_eq!(room.ids(), ["t1:result:1", "t2:result:1"]);
        // Cut off with nothing to show for it: there is nothing to wait for.
        let mut room = Room::claude("left-mid-turn");
        room.turn("sid", mid_turn(100));
        room.queue(OP, "sid", "选蓝色");
        room.run(10);
        assert_eq!(room.desk.deliveries.tried.len(), 1);
        assert!(room.ids().is_empty());
    }

    /// A reply stops a session and then fails to wake it. If that session had
    /// just finished, what it came to is still not told, and the message that
    /// waits must not take its place.
    #[test]
    fn a_result_not_told_yet_goes_first_after_a_reply_that_failed() {
        let mut room = Room::claude("say-failed-after-done");
        let more = OpRow {
            before: Some(stopped_at(100, "done")),
            ..room.row()
        };
        room.op(OpKind::Say, OpPhase::Begin, OP2, more);
        let receipt = Some(json!({"ok":false,"code":"wake_failed","retry":"check","sent":null}));
        let more = OpRow {
            receipt,
            ..room.row()
        };
        room.op(OpKind::Say, OpPhase::End, OP2, more);
        room.now += Duration::from_secs(2);
        room.cli("sid", json!({"state":"stopped"}));
        room.turn("sid", turn(100, "结论"));
        room.queue(OP, "sid", "选蓝色");
        room.run(3);
        assert!(room.desk.deliveries.tried.is_empty(), "not told yet");
        room.run(10);
        let events = room.events();
        let told: Vec<&str> = events
            .iter()
            .filter(|e| e.kind == Kind::Result)
            .map(|e| &*e.text)
            .collect();
        assert_eq!(told, ["结论"]);
        assert_eq!(room.desk.deliveries.tried.len(), 1);
    }

    /// It cannot be told whether a turn was over when its session went: not
    /// telling what it said would lose it, calling it done could be wrong, and
    /// waiting to find out would be for ever. It is only told once, whichever
    /// way it was seen before.
    #[test]
    fn a_reply_that_may_not_be_the_last_word_is_not_called_done() {
        let unsure = |reply: &str| Turn {
            ended: Known::Unsure,
            ..turn(100, reply)
        };
        let mut room = Room::claude("unsure");
        room.turn("sid", unsure("说到这里"));
        room.queue(OP, "sid", "选蓝色");
        room.run(2);
        assert!(room.desk.deliveries.tried.is_empty(), "not told yet");
        room.run(8);
        let events = room.events();
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].kind, events[0].outcome), (Kind::Waiting, None));
        let text = &events[0].text;
        assert!(
            text.starts_with("需要你处理\n") && text.ends_with("说到这里"),
            "{text}"
        );
        assert!(
            !["排队", "送", "做完了", "已完成"]
                .iter()
                .any(|w| text.contains(w)),
            "{text}"
        );
        assert_eq!(room.desk.deliveries.tried.len(), 1);

        // It comes back, or its end can be told after all. Nothing was sent,
        // and nothing more was said: that is no news, but no wait either. It
        // left that state for long enough for other waits to be told again.
        for restart in [false, true] {
            room.cli("sid", cli(BUSY));
            room.turn("sid", mid_turn(100));
            room.run(60);
            if restart {
                room.restart();
            }
            room.sessions.clear();
            room.since_poll = 0;
            room.turn("sid", unsure("说到这里"));
            room.run(20);
            room.turn("sid", turn(100, "说到这里"));
            room.run(20);
            room.cli("sid", cli(IDLE));
            room.run(20);
            assert_eq!(room.ids().len(), 1, "{:?}", room.ids());
            // Idle for being long ago, and no longer waiting.
            assert_eq!(room.task("sid").group, TaskGroup::Idle);
            assert_eq!(room.task("sid").outcome, Some(Outcome::Done));
        }
        // What it says after that is.
        room.turn("sid", turn(100, "这次做完了"));
        room.run(10);
        let last = room.events().pop().unwrap();
        assert_eq!((last.kind, &*last.text), (Kind::Result, "这次做完了"));
        assert_eq!(room.ids().len(), 2);

        // One that asks is told as what it asks, which is so either way.
        let asks = "查完了。\n\n问：红还是蓝";
        let mut room = Room::claude("unsure-question");
        room.turn("sid", unsure(asks));
        room.queue(OP, "sid", "选蓝色");
        room.run(10);
        assert_eq!(room.events()[0].text, "问：红还是蓝");
        room.cli("sid", cli(IDLE));
        room.turn("sid", turn(100, asks));
        room.run(60);
        assert_eq!(room.ids().len(), 1, "{:?}", room.ids());

        // What a prompt stopped is another matter: it has been answered, and
        // the turn is over, with no more to say than before.
        let mut room = Room::claude("attention-then-done");
        room.cli("sid", json!({"status":"idle","state":"blocked","pid":10}));
        room.turn("sid", turn(100, "等一下"));
        room.run(10);
        let kinds = |room: &Room| room.events().iter().map(|e| e.kind).collect::<Vec<_>>();
        assert_eq!(kinds(&room), [Kind::Waiting]);
        room.cli("sid", cli(IDLE));
        room.run(10);
        assert_eq!(kinds(&room), [Kind::Waiting, Kind::Result]);

        // Told as a result while it was still listed, or as a question.
        for reply in [
            "做完了",
            "查完了。

问：红还是蓝",
        ] {
            for later in [turn(100, reply), unsure(reply)] {
                let mut room = Room::claude("heard");
                room.cli("sid", cli(IDLE));
                room.turn("sid", turn(100, reply));
                room.run(10);
                assert_eq!(room.ids().len(), 1);
                room.sessions.clear();
                room.since_poll = 0;
                room.turn("sid", later);
                room.restart();
                room.queue(OP, "sid", "选蓝色");
                room.run(10);
                assert_eq!(room.ids().len(), 1, "{:?}", room.ids());
                assert_eq!(room.desk.deliveries.tried.len(), 1);
            }
        }
    }

    /// Two files have the conversation, and it cannot be told which is going
    /// on. Taking that for "nothing new" would leave an archived task out of
    /// the list with a new message in it, and for good.
    #[test]
    fn an_archived_task_whose_transcript_cannot_be_told_is_still_followed() {
        let mut room = Room::claude("two-transcripts");
        let more = OpRow {
            at: unix(room.now) - 1000,
            receipt: Some(json!({"ok":true})),
            ..room.row()
        };
        room.op(OpKind::Finish, OpPhase::End, OP2, more);
        let spoke = (unix(room.now) - 500) * 1000;
        room.turn("sid", turn(spoke, "又做了一点"));
        // Found and nothing new, so it is not even read.
        room.desk.outside.written = Box::new(|_, _| Ok(None));
        room.run(2);
        assert!(room.task("sid").archived);
        room.desk.archived.clear();
        room.desk.outside.written = Box::new(|_, _| Err(io::Error::other("2 份都有对话")));
        for _ in 0..3 {
            room.desk.archived.clear();
            room.run(2);
            assert!(!room.task("sid").archived);
        }
        assert_eq!(room.desk.said, 1, "said once");
        assert!(room.ids().is_empty());
    }

    /// The window looks, and a moment later the delivery does, with a lock in
    /// between. Told which reply was settled, the delivery can find out that
    /// there is another by then, which the window has to tell of first.
    #[cfg(unix)]
    #[test]
    fn a_delivery_is_told_which_reply_was_settled() {
        let print = r#"echo "[${AGENT_OFFICE_TOLD-none}]" >> told; echo '{"ok":true,"op":"deliver","queued":true,"blocked_by":"locked","other":null}'"#;
        let mut room = idle_with("told", print);
        room.queue(OP, "sid", "选蓝色");
        let next = |room: &mut Room, n: usize, what: &str| -> String {
            due(room);
            room.run(8);
            until(room, what, |r| {
                r.desk.deliveries.out.is_empty() && calls(r, "say --deliver") >= n
            });
            let told = std::fs::read_to_string(room.dir.join("told")).unwrap();
            told.lines().last().unwrap().to_owned()
        };
        let key = |reply: &str| format!("[{}]", Text::new(reply).key);
        assert_eq!(next(&mut room, 1, "a result"), key("好"));
        // All of the reply, where the event goes by its question alone.
        let reply = "查完了。\n\n问：红还是蓝";
        room.turn("sid", turn(100, reply));
        assert_eq!(next(&mut room, 2, "a question"), key(reply));
        let again = "又一个做完了。\n\n问：红还是蓝";
        room.turn("sid", turn(100, again));
        assert_eq!(next(&mut room, 3, "the question again"), key(again));
        let told = room
            .events()
            .iter()
            .filter(|e| e.kind == Kind::Waiting)
            .count();
        assert_eq!(told, 1, "told once, and settled both times");
        // Nothing said is empty, which is not the same as not being told.
        room.sessions.clear();
        room.since_poll = 0;
        room.turn("sid", mid_turn(100));
        assert_eq!(next(&mut room, 4, "no reply"), "[]");
    }

    /// Some failures will never pass: the conversation is gone, or the folder.
    /// The delivery ends those, and its owner hears of it once, with the text.
    #[test]
    fn a_message_that_can_never_be_sent_is_told_once() {
        for code in ["no_such_task", "unsupported", "bad_request"] {
            let mut room = Room::claude(&format!("never-{code}"));
            room.queue(OP, "sid", "选蓝色");
            room.run(1);
            let retry = if code == "bad_request" {
                "new_op"
            } else {
                "never"
            };
            ended(
                &room,
                &json!({"ok":false,"code":code,"retry":retry,"sent":false,"error":"原因"}),
            );
            for _ in 0..3 {
                room.restart();
                room.run(20);
            }
            let events = room.events();
            assert_eq!(events.len(), 1, "{code}: {events:?}");
            let text = &events[0].text;
            assert!(text.starts_with("排队的消息没有送到\n原因\n"), "{text}");
            assert!(text.ends_with("原文：选蓝色"), "{text}");
            assert!(room.task("sid").queued.is_none(), "{code}");
        }
    }

    /// A message can fail before anything is known of its session. Its owner
    /// hears of that as turn 1, and an answer to turn 1 was refused for a
    /// snapshot that still said 0.
    #[test]
    fn a_failure_of_a_session_nothing_is_known_of_names_the_snapshot_s_turn() {
        let mut room = Room::claude("turn-of-failure");
        room.queue(OP, "sid", "选蓝色");
        room.run(1);
        ended(
            &room,
            &json!({"ok":false,"code":"no_such_task","retry":"never","sent":false,"error":"原因"}),
        );
        for _ in 0..2 {
            room.run(5);
            let (events, task) = (room.events(), room.task("sid"));
            assert_eq!((events.len(), events[0].turn, task.turn), (1, 1, 1));
            assert_eq!(task.run, RunState::Unknown);
            room.restart();
        }
    }

    /// Told that it is stuck, a run has not ended. Its process can go right
    /// after the window looked and before the delivery does, which then sends
    /// the message: what that run came to would never be told. The delivery
    /// cannot tell either: Cursor has no reply to compare, and a DSH turn that
    /// ends in an error has no new one.
    #[test]
    fn a_stuck_turn_holds_a_queued_message_until_its_end_is_told() {
        let me = std::process::id() as i32;
        let start = pixtuoid_core::source::pid_start_marker(me).unwrap();
        let running = |stuck: bool| {
            let mut fact = hooked(Hook::Running, UNIX_EPOCH);
            fact.claude = false;
            fact.stuck = stuck.then_some(Stuck::Quiet(7));
            fact
        };
        let human = json!({"type":"user","timestamp":"2027-01-15T07:59:00.000Z",
            "message":{"content":"写接口"}});
        for (host, recovers) in [
            ("cursor", false),
            ("cursor", true),
            ("dsh", false),
            ("dsh", true),
        ] {
            let name = format!("{host}-{recovers}");
            let mut room = Room::new(&format!("stuck-{name}"));
            room.dispatched(host, "sid", &[]);
            let log = match host {
                "cursor" => room.dir.join("cursor-sid.log"),
                _ => crate::tasks::task_log(&room.dir.join("dsh"), "sid"),
            };
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            let begun = match host {
                "cursor" => String::new(),
                _ => format!("{human}\n"),
            };
            std::fs::write(&log, &begun).unwrap();
            if host == "cursor" {
                cursor_run(&room, OP2, 0, (me, start));
            }
            room.facts.insert("sid".into(), running(true));
            room.queue(OP, "sid", "选蓝色");
            room.run(90);
            let kinds = |room: &Room| room.events().iter().map(|e| e.kind).collect::<Vec<_>>();
            assert_eq!(kinds(&room), [Kind::Stuck], "{name}");
            assert!(room.desk.deliveries.tried.is_empty(), "{name}: it is stuck");
            if recovers {
                room.facts.insert("sid".into(), running(false));
                room.run(30);
                assert!(room.desk.deliveries.tried.is_empty(), "{name}: at work");
            }

            let (end, outcome) = match (host, recovers) {
                ("cursor", false) => (None, Outcome::Failed),
                ("cursor", true) => (
                    Some(json!({"type":"result","is_error":false,"result":"做完了"})),
                    Outcome::Done,
                ),
                (_, recovers) => {
                    let reason = if recovers { "completed" } else { "error" };
                    let end = json!({"type":"agent-office","event":"turn_end","reason":reason,
                        "timestamp":"2027-01-15T08:00:00.000Z"});
                    let outcome = if recovers {
                        Outcome::Done
                    } else {
                        Outcome::Failed
                    };
                    (Some(end), outcome)
                }
            };
            let end = end.map_or(String::new(), |end| format!("{end}\n"));
            std::fs::write(&log, begun + &end).unwrap();
            if host == "cursor" {
                // Its number is another process's now.
                cursor_run(&room, OP2, 0, (me, start + 1));
            }
            room.run(5);
            assert_eq!(kinds(&room), [Kind::Stuck], "{name}: not held for long");
            assert!(room.desk.deliveries.tried.is_empty(), "{name}: not told");
            room.run(5);
            let events = room.events();
            assert_eq!(kinds(&room), [Kind::Stuck, Kind::Result], "{name}");
            assert_eq!(events[1].outcome, Some(outcome), "{name}");
            assert_eq!(room.desk.deliveries.tried.len(), 1, "{name}");
            room.run(10);
            assert_eq!(kinds(&room).len(), 2, "{name}: told once");
        }
    }

    /// Two tasks whose logs fail in different ways took turns as the last
    /// error seen, and each was printed again every second, for good.
    #[test]
    fn each_session_reports_its_own_error_once() {
        let mut room = Room::new("reports");
        for sid in ["a", "b"] {
            room.dispatched("cursor", sid, &[]);
            let more = OpRow {
                session_id: Some(sid.into()),
                run: Some(OpRun {
                    pid: 1,
                    start: 1,
                    log_from: if sid == "a" { 0 } else { 10 },
                }),
                ..room.row()
            };
            let op_id = if sid == "a" { OP } else { OP2 };
            room.op(OpKind::Dispatch, OpPhase::Spawned, op_id, more);
        }
        // One is a folder, the other is shorter than where its run began.
        std::fs::create_dir(room.dir.join("cursor-a.log")).unwrap();
        std::fs::write(room.dir.join("cursor-b.log"), "short").unwrap();
        room.run(5);
        let first = room.desk.said;
        assert_eq!(first, 2, "one each");
        room.run(30);
        assert_eq!(room.desk.said, first, "and not again");
        // One that works again and then fails the same way is news.
        std::fs::write(room.dir.join("cursor-b.log"), "long enough by now\n").unwrap();
        room.run(2);
        std::fs::write(room.dir.join("cursor-b.log"), "short").unwrap();
        room.run(5);
        assert_eq!(room.desk.said, first + 1);
    }

    /// Waiting for something to tell where nothing is to come would keep a
    /// message for good, with its owner told that it will be sent.
    #[test]
    fn a_session_with_nothing_to_tell_does_not_hold_a_message_for_ever() {
        let sent = |mut room: Room, name: &str, told: usize| {
            room.queue(OP, "sid", "选蓝色");
            room.run(10);
            assert_eq!(room.desk.deliveries.tried.len(), 1, "{name}");
            assert_eq!(room.ids().len(), told, "{name}: {:?}", room.ids());
        };
        let claude = |name: &str| Room::claude(&format!("silent-{name}"));
        let other = |host: &str, name: &str| {
            let room = Room::new(&format!("silent-{host}-{name}"));
            room.dispatched(host, "sid", &[]);
            room
        };

        let mut room = claude("told-long-ago");
        room.cli("sid", cli(IDLE));
        room.turn("sid", turn(100, "好"));
        room.run(60);
        room.now += Duration::from_secs(3600);
        room.restart();
        sent(room, "told long ago", 1);

        let mut room = claude("baseline");
        let dir = room.dir.clone();
        let migrated = json!({"v":1,"ledger_bytes":0,"cutover_at":unix(room.now)});
        std::fs::write(dir.join("migration.json"), migrated.to_string()).unwrap();
        room.cli("sid", cli(IDLE));
        room.turn("sid", turn(100, "升级前的结果"));
        sent(room, "from before the switch", 0);

        let room = claude("unlisted");
        room.turn("sid", turn(100, "好"));
        sent(room, "not listed any more, its result never told", 1);
        sent(claude("no-transcript"), "nothing is left of it", 0);

        // A reply stopped it and then failed. Its own failure is the news.
        let mut room = claude("after-a-say");
        let more = OpRow {
            before: Some(stopped_at(100, "working")),
            ..room.row()
        };
        room.op(OpKind::Say, OpPhase::Begin, OP2, more);
        let receipt = Some(json!({"ok":false,"code":"wake_failed","retry":"check","sent":null}));
        let more = OpRow {
            receipt,
            ..room.row()
        };
        room.op(OpKind::Say, OpPhase::End, OP2, more);
        room.now += Duration::from_secs(2);
        room.cli("sid", json!({"state":"stopped"}));
        room.turn("sid", mid_turn(100));
        sent(room, "stopped by a reply that failed", 1);

        // Archived, and nothing written since: nobody looks at those.
        let mut room = claude("archived");
        let more = OpRow {
            at: unix(room.now) - 1000,
            receipt: Some(json!({"ok":true})),
            ..room.row()
        };
        room.op(OpKind::Finish, OpPhase::End, OP2, more);
        room.cli("sid", json!({"state":"done"}));
        room.turn("sid", turn(100, "好"));
        sent(room, "archived", 1);

        sent(other("cursor", "no-run"), "cursor, no run recorded", 0);
        let room = other("cursor", "no-log");
        cursor_run(&room, OP2, 0, (1, 1));
        sent(room, "cursor, its log gone", 0);
        sent(other("dsh", "no-log"), "dsh, no log", 0);

        // These may all have something to tell yet.
        let held = |mut room: Room, name: &str| {
            room.queue(OP, "sid", "选蓝色");
            room.run(120);
            assert!(room.desk.deliveries.tried.is_empty(), "{name}");
        };
        let mut room = claude("never-answered");
        room.answers = false;
        room.turn("sid", turn(100, "好"));
        held(room, "claude never answered");
        let mut room = claude("working");
        room.cli("sid", cli(BUSY));
        room.turn("sid", mid_turn(100));
        held(room, "at work");
        let mut room = claude("unclear");
        room.cli("sid", cli(IDLE));
        let unclear = Turn {
            ended: Known::Unsure,
            ..turn(100, "好")
        };
        room.turn("sid", unclear);
        held(room, "not known to have ended");
    }

    /// The answer to a question, queued and not yet sent, when the session's
    /// process ends for being idle eight hours, with no window to see it. The
    /// next one has to send it, once, to the same session: nothing else will.
    #[cfg(unix)]
    #[test]
    fn an_answer_still_arrives_once_after_its_session_ended_idle() {
        // Only a blocked one might come back, so only it is stopped first.
        answered_after_an_idle_end("asleep", "blocked", 1);
    }

    /// The CLI may call it done although it asks. It is as much waited for.
    #[cfg(unix)]
    #[test]
    fn an_answer_to_a_question_called_done_arrives_once_too() {
        answered_after_an_idle_end("asleep-done", "done", 0);
    }

    #[cfg(unix)]
    fn answered_after_an_idle_end(name: &str, state: &str, stops: usize) {
        let b = Building::replied(name, "查完了。\n\n问：红还是蓝");
        let window = b.open_process();
        b.wait("the question", || !b.events().is_empty());
        b.wait("a try while it is busy", || b.delivers() > 0);
        b.close_process(window);
        assert!(b.ended().is_none() && b.read("did").is_empty());

        b.fall_asleep(state);

        let window = b.open_process();
        b.wait("the delivery", || b.ended().is_some());
        b.close_process(window);
        b.arrived_once(stops, (Kind::Waiting, "问：红还是蓝"));
        // Neither the idle end nor our own stop was told as anything.
    }

    /// Nobody has seen yet that a stop works on a session hours after its
    /// process ended. Where it says it did and did nothing, the answer is not
    /// sent, and the CLI's own words do not hold it: only what the window put
    /// aside does, and its owner has to hear of it, once, to send it again.
    #[cfg(unix)]
    #[test]
    fn an_answer_whose_stop_did_nothing_is_told_once_with_its_whole_text() {
        let b = Building::replied("stop-fails", "查完了。\n\n问：红还是蓝");
        b.write("stop-does-nothing", "");
        b.fall_asleep("blocked");
        let window = b.open_process();
        b.wait("the end", || b.ended().is_some());
        b.close_process(window);
        let receipt = b.ended().unwrap();
        assert_eq!(
            (&receipt["ok"], &receipt["code"]),
            (&false.into(), &"stop_timeout".into())
        );
        assert!(!receipt.to_string().contains("选蓝色"), "{receipt}");
        for _ in 0..3 {
            b.look_again();
        }
        assert_eq!(b.read("did"), "stop\n", "never woken, and stopped once");
        let events: Vec<OfficeEvent> = read_jsonl(&b.root.join("state/events.jsonl")).unwrap();
        let told: Vec<&OfficeEvent> = events.iter().filter(|e| e.kind == Kind::Stuck).collect();
        assert_eq!(told.len(), 1, "{told:?}");
        let text = &told[0].text;
        assert_eq!(told[0].key, format!("queue:{OP}"));
        assert!(text.ends_with(&b.text), "{text}");
        assert!(text.contains(receipt["error"].as_str().unwrap()), "{text}");
        // It was not sent, and yet not to be sent again without a look: all
        // of it says the same.
        assert_eq!(
            (&receipt["sent"], &receipt["retry"]),
            (&false.into(), &"check".into())
        );
        assert!(text.starts_with("排队的消息没有送到"), "{text}");
        assert!(!text.contains("有没有送到"), "{text}");
        assert!(text.contains("先看会话现在的状态，不要直接重发"), "{text}");
        assert!(!text.contains("可以重新发送"), "{text}");
        assert!(!b.saved().contains("选蓝色"));
        // As a window shows it now, not as the first one left it.
        b.remove("state/remote-state.json");
        let window = b.open_process();
        // It says what it last knew at once, and what can be done about it only
        // when `claude` has answered.
        b.wait("the question to show", || {
            b.shown().is_some_and(|t| !t.can.is_empty())
        });
        b.close_process(window);
        let task = b.shown().unwrap();
        assert_eq!(task.group, TaskGroup::Waiting);
        assert_eq!((task.run, task.outcome), (RunState::Unknown, None));
        assert!(task.queued.is_none() && task.can.contains(&Action::Say));

        // It is still open, and told once a window has seen it for long
        // enough. The short ones above never do, and cannot show that it is
        // not told again either.
        let told =
            || -> Vec<OfficeEvent> { read_jsonl(&b.root.join("state/events.jsonl")).unwrap() };
        let waits = || told().iter().filter(|e| e.kind == Kind::Waiting).count();
        let window = b.open_process();
        b.wait("the question to be told", || waits() > 0);
        b.close_process(window);
        b.watch_again();
        let events = told();
        assert_eq!(waits(), 1, "{events:?}");
        assert!(events.iter().all(|e| e.kind != Kind::Result), "{events:?}");
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(b.read("did"), "stop\n");
    }

    /// The whole of it, with the real reading of the files: a subagent that
    /// never wrote its end, in a session that has gone quiet. At 30 seconds,
    /// with no file changed, the result is told, a reply is offered, and the
    /// message that waited ends unsent, as it would bring the subagent back.
    /// Before that it might be at work, and each of those would be wrong.
    #[cfg(unix)]
    #[test]
    fn half_a_minute_of_silence_settles_a_lost_subagent_once() {
        let b = Building::new("quiet");
        let log = b.root.join(format!("claude/projects/p/{SID}.jsonl"));
        let launched = json!({"type":"user","toolUseResult":{"status":"async_launched",
            "isAsync":true,"agentId":"a1"},"message":{"content":[
            {"type":"tool_result","tool_use_id":"t1"}]}});
        let text = std::fs::read_to_string(&log).unwrap();
        let (human, rest) = text.split_once('\n').unwrap();
        std::fs::write(&log, format!("{human}\n{launched}\n{rest}")).unwrap();
        b.settle();
        let wrote = SystemTime::now() - Duration::from_secs(12);
        let file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.set_modified(wrote).unwrap();
        let before = build_of(&log).unwrap();
        let quiet_at = wrote + Duration::from_secs(30);
        let results = || {
            let path = b.root.join("state/events.jsonl");
            let events: Vec<OfficeEvent> = read_jsonl(&path).unwrap();
            events
        };

        let window = b.open_process();
        b.wait("a first look", || {
            b.shown().is_some_and(|t| t.run != RunState::Unknown)
        });
        // As long as a turn that were over would have to hold for.
        std::thread::sleep(Duration::from_secs(6));
        // Read before the clock is: both are then from before that moment.
        let (task, told, ended) = (b.shown().unwrap(), results(), b.ended());
        assert!(
            SystemTime::now() < quiet_at - Duration::from_secs(1),
            "too slow a machine to see what is so before 29 seconds"
        );
        assert!(task.background && task.resumes_agents);
        assert!(!task.can.contains(&Action::Say), "{:?}", task.can);
        assert!(told.is_empty() && ended.is_none(), "{told:?}");
        assert_eq!(b.delivers(), 0, "it may be at work, and has told nothing");

        b.wait("the reply to be offered", || {
            b.shown().is_some_and(|t| t.can.contains(&Action::Say))
        });
        b.wait("the message to end", || b.ended().is_some());
        b.wait("both to be told", || results().len() >= 2);
        b.close_process(window);
        b.watch_again();
        assert_eq!(build_of(&log).unwrap(), before, "no file had to change");

        let end = b.store().ops().unwrap().pop().unwrap();
        let receipt = end.receipt.unwrap();
        assert_eq!(receipt["code"], "resumes_agents");
        assert!(end.at >= unix(quiet_at), "ended {} too early", end.at);
        let told = results();
        let kinds: Vec<Kind> = told.iter().map(|e| e.kind).collect();
        assert_eq!(kinds.len(), 2, "each once: {told:?}");
        let result = told.iter().find(|e| e.kind == Kind::Result).unwrap();
        assert!(result.at >= unix(quiet_at) + 5, "told at {}", result.at);
        assert!(end.at >= result.at, "its result came first");
        let stuck = told.iter().find(|e| e.kind == Kind::Stuck).unwrap();
        assert_eq!(stuck.key, format!("queue:{OP}"));
        assert!(stuck.text.ends_with(&b.text));
        let task = b.shown().unwrap();
        assert!(!task.background && task.resumes_agents && task.queued.is_none());
        assert!(task.can.contains(&Action::Say) && task.can.contains(&Action::Redirect));
        assert!(!task.can.contains(&Action::Queue));
        assert_eq!(b.read("did"), "", "nothing was stopped or woken");
    }

    // ── the scene ────────────────────────────────────────────────────────

    fn scene_at(
        at: SystemTime,
        sessions: &[(&str, Option<&str>, ActivityState)],
    ) -> Arc<SceneState> {
        let id = |sid: &str| AgentId::from_parts(crate::pipeline::CC_SOURCE, sid);
        let mut scene = SceneState::uniform(8);
        let mut reducer = Reducer::new();
        for (sid, parent, state) in sessions {
            let event = AgentEvent::SessionStart {
                agent_id: id(sid),
                source: crate::pipeline::CC_SOURCE.into(),
                session_id: (*sid).into(),
                cwd: "/repo".into(),
                parent_id: parent.map(id),
            };
            reducer.apply(&mut scene, event, at, Transport::Hook);
            let slot = scene.agents.get_mut(&id(sid)).unwrap();
            (slot.state, slot.state_started_at, slot.last_event_at) = (state.clone(), at, at);
        }
        Arc::new(scene)
    }

    fn waits(reason: &str) -> ActivityState {
        ActivityState::RequiresAction {
            reason: Some(reason.into()),
        }
    }

    fn state_of(scene: &SceneState, sid: &str) -> (ActivityState, SystemTime) {
        let slot = scene
            .agents
            .values()
            .find(|s| &*s.session_id == sid)
            .unwrap();
        (slot.state.clone(), slot.state_started_at)
    }

    /// The hooks miss the end of a wait, and a restart misses all of it. What
    /// `claude` says puts both right, but only where it is the newer word: a
    /// stale answer would hide a prompt that has just opened.
    #[test]
    fn the_scene_waits_as_claude_says_unless_a_hook_is_newer() {
        let hook_at = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let later = |s: u64| hook_at + Duration::from_secs(s);
        let wrote = hook_at - Duration::from_secs(500);
        let running = ActivityState::Running { item: None };
        let draw = |was: &ActivityState, pose: &Pose, at, now| {
            let scene = scene_at(hook_at, &[("sid", None, was.clone())]);
            let poses = HashMap::from([("sid".to_owned(), (pose.clone(), Some(wrote)))]);
            let cal = Calibration {
                at: Some(at),
                poses,
            };
            state_of(&calibrate(&scene, &cal, now), "sid")
        };
        let prompt = Pose::Prompt("用哪种颜色？".into());
        let cases = [
            (
                ActivityState::Idle,
                prompt.clone(),
                waits("用哪种颜色？"),
                wrote,
            ),
            (waits("permission"), prompt, waits("permission"), hook_at),
            (waits("permission"), Pose::Working, running.clone(), hook_at),
            (
                waits("permission"),
                Pose::Resting,
                ActivityState::Idle,
                wrote,
            ),
            (running.clone(), Pose::Asks, ActivityState::Idle, wrote),
            (running.clone(), Pose::Resting, running.clone(), hook_at),
            (
                ActivityState::Idle,
                Pose::Working,
                ActivityState::Idle,
                hook_at,
            ),
        ];
        for (was, pose, want, since) in cases {
            let what = format!("{was:?} {pose:?}");
            assert_eq!(
                draw(&was, &pose, later(1), later(2)),
                (want, since),
                "{what}"
            );
            let same = (was.clone(), hook_at);
            assert_eq!(draw(&was, &pose, hook_at, later(2)), same, "older: {what}");
            assert_eq!(
                draw(&was, &pose, later(1), later(32)),
                same,
                "stale: {what}"
            );
        }
    }

    /// `claude` says the session waits when it is its subagent that does, and
    /// the subagent's own figure already counts: twice is one wait too many.
    #[test]
    fn a_subagents_prompt_is_counted_once() {
        let at = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let sessions = [
            ("sid", None, ActivityState::Idle),
            ("child", Some("sid"), waits("permission")),
        ];
        let scene = scene_at(at, &sessions);
        let pose = Pose::Prompt("x".into());
        let now = at + Duration::from_secs(1);
        let cal = Calibration {
            at: Some(now),
            poses: HashMap::from([
                ("sid".to_owned(), (pose, None)),
                ("child".to_owned(), (Pose::Resting, None)),
            ]),
        };
        let drawn = calibrate(&scene, &cal, now);
        assert_eq!(state_of(&drawn, "sid").0, ActivityState::Idle);
        assert_eq!(state_of(&drawn, "child").0, waits("permission"));
    }

    /// The panel, the page and the push must say the same of one session, so
    /// the scene is put right from the very phases the events come from.
    #[test]
    fn what_the_scene_is_put_right_by_comes_from_the_same_phases() {
        let mut room = Room::claude("poses");
        let blocked = r#"{"status":"idle","state":"blocked","pid":10}"#;
        let waiting = r#"{"status":"waiting","waitingFor":"permission prompt","pid":10}"#;
        let asking = Turn {
            ask: Some(ask()),
            ..mid_turn(100)
        };
        let cases = [
            (BUSY, mid_turn(100), Pose::Working),
            (IDLE, turn(100, "好"), Pose::Resting),
            (BUSY, turn(100, "问：哪个"), Pose::Asks),
            (
                blocked,
                turn(100, "缺权限"),
                Pose::Prompt("需要你处理：缺权限".into()),
            ),
            (waiting, asking, Pose::Prompt("用哪种颜色？".into())),
            (waiting, mid_turn(100), Pose::Prompt("permission".into())),
        ];
        let at = UNIX_EPOCH;
        room.facts.insert("sid".into(), hooked(Hook::Idle, at));
        for (answer, turn, pose) in cases {
            room.cli("sid", cli(answer));
            room.turn("sid", turn);
            let asked = room.now;
            room.run(1);
            let cal = Arc::clone(&lock(&room.desk.shared.cal));
            assert_eq!(
                (cal.at, &cal.poses["sid"].0),
                (Some(asked), &pose),
                "{answer}"
            );
        }
        let id = TaskKey::Session("sid".into());
        assert!(find_task(&Store::at(&room.dir).ledger().unwrap(), &id).is_some());
    }

    /// A session opened by hand has no `state`, and Claude Code's own "waiting
    /// for your input" reads as a prompt on it. Left standing it holds the
    /// guest chair and the badge for an answer nobody needs; taken away by an
    /// older answer, a real prompt would go unseen.
    #[test]
    fn a_false_wait_on_a_session_opened_by_hand_is_cleared_by_a_newer_answer() {
        for (asked_after, want) in [
            (2, ActivityState::Idle),
            (0, waits("waiting for your input")),
        ] {
            let mut room = Room::new(&format!("by-hand-{asked_after}"));
            let hook_at = room.now;
            room.now += Duration::from_secs(asked_after);
            room.cli(
                "sid",
                cli(r#"{"id":null,"kind":"interactive","status":"idle","pid":10}"#),
            );
            room.turn("sid", turn(100, "好"));
            let reason = Some("waiting for your input".to_owned());
            room.facts
                .insert("sid".into(), hooked(Hook::Waiting(reason), hook_at));
            room.run(1);
            let scene = scene_at(hook_at, &[("sid", None, waits("waiting for your input"))]);
            let drawn = calibrate(&scene, &lock(&room.desk.shared.cal), room.now);
            assert_eq!(state_of(&drawn, "sid").0, want, "{asked_after}");
        }
    }

    /// The task that ran all night was opened on the Mac, so it was on no
    /// ledger, and a banner there reaches nobody who is asleep or out. An
    /// ordinary chat is left to the banner, or the phone would be muted. The
    /// window calls all of these stuck, but no stuck event goes out for one
    /// off the ledger or one whose host cannot be asked: they keep the stall.
    #[test]
    fn a_task_opened_on_the_mac_has_its_alarms_told_and_a_chat_does_not() {
        let now = UNIX_EPOCH + Duration::from_secs(crate::store::now());
        let busy = || ActivityState::Running { item: None };
        let sids = ["pm", "chat", "sid"];
        let raw = scene_at(now, &sids.map(|sid| (sid, None, busy())));
        let mut views = HashMap::new();
        let mut alarms = Vec::new();
        for slot in raw.agents.values() {
            let role = (&*slot.session_id != "chat").then_some(crate::roles::Role::Pm);
            let view = TaskView {
                role,
                line: Some("改造厨房".into()),
                stuck: Some(Stuck::Quiet(20)),
                ..TaskView::default()
            };
            views.insert(slot.agent_id, view);
            alarms.extend(["over:1:1", "stalled:1"].map(|key| Alarm {
                agent: slot.agent_id,
                key: key.into(),
                text: "提醒".into(),
            }));
        }
        let mut room = Room::claude("stray");
        room.facts = seen(&raw, &raw, &Arc::new(views), &HashMap::new(), &alarms, now).facts;
        room.run(3);
        room.restart();
        room.run(3);
        let timed = |sid: &str| -> Vec<OfficeEvent> {
            let of = |e: &OfficeEvent| e.session_id == sid && e.key.starts_with("timer:");
            room.events().into_iter().filter(of).collect()
        };
        let told = timed("pm");
        assert_eq!(told.len(), 2, "each once, across a restart: {told:?}");
        for e in &told {
            assert_eq!((e.task_ref, e.turn), (0, 0), "nothing to answer by");
            assert_eq!((e.host.as_str(), e.role.as_str()), ("claude", "pm"));
            assert_eq!(e.task, "改造厨房");
            assert!(e.text.contains("回 Mac"), "{}", e.text);
        }
        assert!(timed("chat").is_empty());
        let ledger = timed("sid");
        assert_eq!(ledger.len(), 2, "its host cannot be asked: {ledger:?}");
        assert!(ledger.iter().all(|e| e.task_ref > 0));
        assert_eq!(Store::at(&room.dir).ledger().unwrap().len(), 1);
    }

    /// Two pushes for one hang, worded differently, read as two problems. A
    /// task that has run too long as well is still told of as that.
    #[test]
    fn a_hang_told_as_stuck_is_not_told_again_as_a_stall() {
        let mut room = Room::new("stall-once");
        room.dispatched("dsh", "sid", &[]);
        let log = crate::tasks::task_log(&room.dir.join("dsh"), "sid");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let human = json!({"type":"user","timestamp":"2027-01-15T07:59:00.000Z",
            "message":{"content":"写接口"}});
        std::fs::write(&log, format!("{human}\n")).unwrap();
        let mut fact = hooked(Hook::Running, UNIX_EPOCH);
        fact.claude = false;
        fact.stuck = Some(Stuck::Quiet(20));
        fact.alarms = ["over:1:1", "stalled:1"]
            .map(|key| Alarm {
                agent: pixtuoid_core::AgentId::from_parts("dsh", "sid"),
                key: key.into(),
                text: "提醒".into(),
            })
            .to_vec();
        room.facts.insert("sid".into(), fact);
        room.run(20);
        let mut keys: Vec<String> = room.events().into_iter().map(|e| e.key).collect();
        keys.sort();
        assert_eq!(keys, ["quiet", "timer:over:1:1"]);
    }

    /// After a restart the hooks have said nothing, and the figure reads idle
    /// since the window opened. The question is still open all the same.
    #[test]
    fn a_wait_still_shows_after_a_restart() {
        let opened = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let raw = scene_at(opened, &[("sid", None, ActivityState::Idle)]);
        let views = TaskViews::default();
        let first = seen(&raw, &raw, &views, &HashMap::new(), &[], opened);
        assert!(!first.waiting && first.facts["sid"].claude);
        let cal = Calibration {
            at: Some(opened + Duration::from_secs(1)),
            poses: HashMap::from([(
                "sid".to_owned(),
                (
                    Pose::Prompt("选一个".into()),
                    Some(opened - Duration::from_secs(900)),
                ),
            )]),
        };
        let drawn = calibrate(&raw, &cal, opened + Duration::from_secs(2));
        let then = seen(&raw, &drawn, &views, &HashMap::new(), &[], opened);
        assert!(then.waiting);
        assert_eq!(then.agents[0].group, TaskGroup::Waiting);
        assert_eq!(then.agents[0].since, unix(opened) - 900);
        // What the hooks said is kept apart from what was made of it.
        assert_eq!(then.facts["sid"].hook, Hook::Idle);
    }
}
