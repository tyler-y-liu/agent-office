//! Remote control of dispatched sessions: the one way in for the bridge and
//! for Hermes. Each operation answers with one JSON line on stdout.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use pixtuoid_core::source::pid_start_marker;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude_cli::{self, Field, Lineage, RunError, Session};
use crate::claude_state::{self, Known, Takes, Text, Turn};
use crate::dsh_bridge::{ControlError, ControlOp, ControlRequest, ControlResult};
use crate::roles::Role;
use crate::store::{
    Action, Begun, Cancelled, DeliverStart, LedgerRow, OpKind, OpPhase, OpRow, OpRun, OpStart,
    OpState, Operation, ProcessId, Queued, QueuedMessage, RunState, SessionOps, StopSnapshot,
    Store, Task, TaskKey, UNKNOWN_SOURCE, find_task, fingerprint, is_uuid, now, session_ops,
};

/// A snapshot older than this is from an office that stopped running: three
/// heartbeats and a margin, as the bridge counts it.
const SNAPSHOT_STALE: Duration = Duration::from_secs(95);

/// Why an operation did not do what was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    BadRequest,
    NoSuchTask,
    NotDispatched,
    WrongHost,
    Interactive,
    Unsupported,
    Busy,
    Waiting,
    Background,
    SiblingBusy,
    Locked,
    OfficeDown,
    HostDown,
    HostArchived,
    QueuePending,
    QueueFull,
    ResumesAgents,
    Stale,
    AlreadySent,
    Cancelled,
    Identity,
    StopTimeout,
    Raced,
    Leftover,
    CopyStopped,
    CopyRunning,
    WakeFailed,
    StillRunning,
    OpRunning,
    OpConflict,
    Unknown,
}

impl Code {
    /// What a caller may do next. [`Receipt::retry`] can be set apart from it
    /// where one code covers two cases: a `wake_failed` is `new_op` only once
    /// it is proven that nothing was delivered.
    pub fn retry(self) -> Retry {
        match self {
            Self::BadRequest
            | Self::NoSuchTask
            | Self::NotDispatched
            | Self::WrongHost
            | Self::Interactive
            | Self::Unsupported
            | Self::Identity
            | Self::AlreadySent
            | Self::OpConflict => Retry::Never,
            Self::Busy
            | Self::Waiting
            | Self::Background
            | Self::SiblingBusy
            | Self::Locked
            | Self::OfficeDown
            | Self::HostDown
            | Self::HostArchived
            | Self::QueuePending
            | Self::QueueFull
            | Self::ResumesAgents
            | Self::Stale
            | Self::Cancelled => Retry::NewOp,
            Self::StopTimeout
            | Self::Raced
            | Self::Leftover
            | Self::CopyStopped
            | Self::CopyRunning
            | Self::WakeFailed
            | Self::StillRunning
            | Self::Unknown => Retry::Check,
            Self::OpRunning => Retry::SameOp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    /// Certainly not delivered.
    NewOp,
    /// Still running: ask again with the same id.
    SameOp,
    /// Look at the session first. Never retried automatically.
    Check,
    /// The request itself cannot be carried out.
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerifiedBy {
    ClaudeAgents,
    Process,
    DshHost,
    Ledger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leftover {
    pub pid: i32,
    /// The executable's name alone: arguments can hold a prompt or a key.
    pub command: String,
}

/// What a queued message is waiting for. Any other reason is a refusal, and
/// nothing is queued for it. The names are the matching [`Code`]s'.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedBy {
    Busy,
    Background,
    SiblingBusy,
    Waiting,
    Interactive,
    Locked,
}

/// The related session that is busy, with `sibling_busy`. No task number
/// means it was not dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Other {
    pub task: Option<u64>,
    pub session_id: String,
    pub title: String,
}

/// What the session was found to be after the operation, not what the
/// operation meant to leave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Final {
    pub run: RunState,
    pub archived: bool,
    pub pid: Option<i32>,
    pub cli_state: Option<String>,
    pub verified_by: VerifiedBy,
    pub checked_at: u64,
    pub leftover: Vec<Leftover>,
    pub note: Option<String>,
}

/// The line an operation answers with. Built by [`Receipt::success`],
/// [`Receipt::queued`] and [`Receipt::failure`], which give each outcome its
/// own fields.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Receipt {
    pub ok: bool,
    pub op: &'static str,
    pub op_id: Option<String>,
    pub task: Option<u64>,
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replayed: Option<bool>,
    /// On a failure too, when a turn had already been cut off by then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Code>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    /// Kept to be sent later. Nothing has reached the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<BlockedBy>,
    /// A stop also dropped the message waiting, which would have started the
    /// session again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_cancelled: Option<bool>,
    /// With `sibling_busy` and on every queued receipt, where null says there
    /// is none; left out elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other: Option<Option<Other>>,
    /// Only on a say and a redirect: whether the message was handed over.
    /// `true` is not yet a task done. Null is not known, and so is a receipt
    /// from before there was this field. Whether to send it again is what
    /// `retry` says: one that was not sent can still need a look first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent: Option<Option<bool>>,
    #[serde(rename = "final")]
    pub final_state: Option<Final>,
}

impl Receipt {
    pub fn success(
        op: &'static str,
        op_id: &str,
        row: &crate::store::LedgerRow,
        interrupted: bool,
        final_state: Final,
    ) -> Self {
        Self {
            ok: true,
            op,
            op_id: Some(op_id.to_owned()),
            task: Some(row.task_ref),
            session_id: Some(row.session_id.clone()),
            host: Some(row.host.clone()),
            copy: Some(false),
            replayed: Some(false),
            interrupted: Some(interrupted),
            final_state: Some(final_state),
            ..Self::default()
        }
    }

    /// A `say` kept for later. `final_state` is how the session is now.
    pub fn queued(
        op_id: &str,
        row: &crate::store::LedgerRow,
        blocked_by: BlockedBy,
        other: Option<Other>,
        final_state: Final,
    ) -> Self {
        Self {
            queued: Some(true),
            blocked_by: Some(blocked_by),
            other: Some(other),
            sent: Some(Some(false)),
            ..Self::success("say", op_id, row, false, final_state)
        }
    }

    /// How a queued message that was cancelled ends, whoever cancelled it: its
    /// sender has to see that it was never delivered. The cancelling command
    /// answers for itself.
    pub fn cancelled(op_id: &str, row: &crate::store::LedgerRow) -> Self {
        Self {
            queued: Some(false),
            sent: Some(Some(false)),
            ..Self::failure(
                "say",
                Some(op_id),
                Some(row),
                Code::Cancelled,
                "排队的消息已取消，没有送达",
            )
        }
    }

    /// `op_id` is `None` only when the request had no usable one.
    pub fn failure(
        op: &'static str,
        op_id: Option<&str>,
        row: Option<&crate::store::LedgerRow>,
        code: Code,
        error: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            op,
            op_id: op_id.map(str::to_owned),
            task: row.map(|r| r.task_ref),
            session_id: row.map(|r| r.session_id.clone()),
            code: Some(code),
            error: Some(error.into()),
            retry: Some(code.retry()),
            ..Self::default()
        }
    }

    /// The last thing done to a receipt, before it is recorded or printed:
    /// what got there, or may have, is never offered for sending again.
    fn settled(mut self) -> Self {
        self.retry = match (self.sent, self.retry) {
            (Some(Some(true)), Some(Retry::NewOp | Retry::SameOp))
            | (Some(None), Some(Retry::NewOp)) => Some(Retry::Check),
            (_, retry) => retry,
        };
        self
    }
}

// ── the command line ─────────────────────────────────────────────────────

/// One control operation, as typed.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    kind: OpKind,
    op_id: String,
    task: TaskKey,
    text: String,
    /// `say --queue`: wait for a busy session instead of failing.
    queue: bool,
    /// Send even though old subagents may start again. Never with `queue`:
    /// that consent is for now, not for whenever the message gets its turn.
    allow_resume: bool,
    expect_turn: Option<u64>,
    /// The queued operation a `cancel` is for.
    target: Option<String>,
    /// The host and folder an older bridge names along with the session.
    /// Both have to be what the ledger says.
    from: Option<(String, PathBuf)>,
}

/// What every command here takes: options, then words after `--`.
#[derive(Debug, Default, PartialEq)]
struct Options<'a> {
    op_id: Option<&'a str>,
    task: Option<&'a str>,
    target: Option<&'a str>,
    host: Option<&'a str>,
    session: Option<&'a str>,
    dir: Option<&'a str>,
    expect_turn: Option<&'a str>,
    queue: bool,
    allow_resume: bool,
    all: bool,
    json: bool,
    text: Option<String>,
}

fn parse_options<'a>(args: &[&'a str]) -> Result<Options<'a>, String> {
    let mut o = Options::default();
    let mut it = args.iter().copied();
    while let Some(arg) = it.next() {
        match arg {
            "--" => {
                o.text = Some(it.collect::<Vec<_>>().join(" "));
                break;
            }
            // Given twice, either could be the one meant.
            "--task" if o.task.is_none() => {
                o.task = Some(it.next().ok_or("--task 后面要有任务编号或完整会话 id")?);
            }
            "--op-id" if o.op_id.is_none() => {
                o.op_id = Some(it.next().ok_or("--op-id 后面要有 UUID")?);
            }
            "--target" if o.target.is_none() => {
                o.target = Some(it.next().ok_or("--target 后面要有排队消息的操作 id")?);
            }
            "--host" if o.host.is_none() => {
                o.host = Some(it.next().ok_or("--host 后面要有宿主")?);
            }
            "--session" if o.session.is_none() => {
                o.session = Some(it.next().ok_or("--session 后面要有会话 id")?);
            }
            "--dir" if o.dir.is_none() => {
                o.dir = Some(it.next().ok_or("--dir 后面要有目录")?);
            }
            "--expect-turn" if o.expect_turn.is_none() => {
                o.expect_turn = Some(it.next().ok_or("--expect-turn 后面要有轮次")?);
            }
            "--queue" if !o.queue => o.queue = true,
            "--allow-resume" if !o.allow_resume => o.allow_resume = true,
            "--all" if !o.all => o.all = true,
            "--json" if !o.json => o.json = true,
            other => return Err(format!("不认识的参数，或者重复了：{other}")),
        }
    }
    Ok(o)
}

/// The id a failed request is answered under, so its caller can match the
/// two even when the rest of the request is wrong.
pub(crate) fn named_op_id(args: &[&str]) -> Option<String> {
    args.iter()
        .take_while(|a| **a != "--")
        .skip_while(|a| **a != "--op-id")
        .nth(1)
        .filter(|id| is_uuid(id))
        .map(|id| id.to_ascii_lowercase())
}

fn parse_request(kind: OpKind, args: &[&str]) -> Result<Request, String> {
    let o = parse_options(args)?;
    if o.all || o.json {
        return Err(format!("{} 不接受 --all 或 --json", kind.as_str()));
    }
    if o.queue && kind != OpKind::Say {
        return Err("只有 say 能带 --queue".into());
    }
    if o.allow_resume && !matches!(kind, OpKind::Say | OpKind::Redirect) {
        return Err("只有 say 和 redirect 能带 --allow-resume".into());
    }
    if o.allow_resume && o.queue {
        return Err("--allow-resume 不能和 --queue 一起用：排队的消息不能恢复旧的子代理".into());
    }
    let expect_turn = match o.expect_turn {
        None => None,
        Some(_) if !speaks(kind) => {
            return Err("只有 say 和 redirect 能带 --expect-turn".into());
        }
        Some(n) => match n.parse() {
            Ok(turn) if turn > 0 && n.bytes().all(|b| b.is_ascii_digit()) => Some(turn),
            _ => return Err(format!("--expect-turn 不是正整数：{n}")),
        },
    };
    let target = match o.target {
        Some(id) if kind == OpKind::Cancel && is_uuid(id) => Some(id.to_ascii_lowercase()),
        None if kind != OpKind::Cancel => None,
        _ => return Err("cancel 要用 --target 写排队消息的操作 id，其他操作不带它".into()),
    };
    let (task, from) = match (o.task, o.host, o.session, o.dir) {
        (Some(task), None, None, None) => {
            let key = TaskKey::parse(task)
                .ok_or_else(|| format!("任务不对：{task}（只认编号或完整会话 id）"))?;
            (key, None)
        }
        (None, Some(host), Some(session), Some(dir)) if kind == OpKind::Say => {
            named_session(host, session, dir)?
        }
        _ if kind == OpKind::Say => {
            return Err(
                "要有 --task <编号或完整会话 id>，或者一起写 --host、--session 和 --dir".into(),
            );
        }
        _ => return Err("缺 --task：写任务编号或完整会话 id，不能带别的来指定会话".into()),
    };
    let speaks = matches!(kind, OpKind::Say | OpKind::Redirect);
    let text = match o.text {
        Some(text) if speaks && !text.trim().is_empty() => text,
        None if !speaks => String::new(),
        _ if speaks => return Err("消息是空的：写在 -- 后面".into()),
        _ => return Err(format!("{} 不带消息", kind.as_str())),
    };
    let op_id = match o.op_id {
        Some(id) if is_uuid(id) => id.to_ascii_lowercase(),
        Some(id) => return Err(format!("--op-id 不是 UUID：{id}")),
        None => crate::roles::uuid_v4().map_err(|e| format!("生成操作 id 失败：{e}"))?,
    };
    Ok(Request {
        kind,
        op_id,
        task,
        text,
        queue: o.queue,
        allow_resume: o.allow_resume,
        expect_turn,
        target,
        from,
    })
}

/// The form an older bridge sends. The id ends up in an argument and a file
/// name, so nothing like `-` or `../x` may pass for one.
fn named_session(
    host: &str,
    session: &str,
    dir: &str,
) -> Result<(TaskKey, Option<(String, PathBuf)>), String> {
    let host = match host {
        "claude" | "claude-code" => "claude",
        "cursor" => "cursor",
        "dsh" => "dsh",
        other => return Err(format!("{other} 的会话不能从这里续聊")),
    };
    let valid = if host == "dsh" {
        crate::store::valid_id(session)
    } else {
        is_uuid(session)
    };
    if !valid {
        return Err(format!("会话 id 不对：{session}"));
    }
    let from = Some((host.to_owned(), PathBuf::from(dir)));
    Ok((TaskKey::Session(session.to_owned()), from))
}

/// `agent-office say|stop|redirect|finish|unarchive|cancel|tasks|op …`. Returns the
/// exit code, zero exactly when the line printed says `ok:true`.
pub fn cli(cmd: &str, args: &[&str]) -> anyhow::Result<i32> {
    let started = Instant::now();
    let store = Store::from_env();
    let kind = match cmd {
        "tasks" => return finish(tasks(&store, args)),
        "op" => return finish(op_status(&store, args)),
        // Not a command of its own: the window runs whatever program is
        // installed just then, and an older one opens a window for a command
        // it does not know. Its `say` stops at this first argument, with
        // nothing done.
        "say" if args.first() == Some(&"--deliver") => {
            return finish(deliver(&args[1..], started));
        }
        "say" => OpKind::Say,
        "stop" => OpKind::Stop,
        "redirect" => OpKind::Redirect,
        "finish" => OpKind::Finish,
        "unarchive" => OpKind::Unarchive,
        "cancel" => OpKind::Cancel,
        other => anyhow::bail!("没有 {other} 这个操作"),
    };
    let receipt = match parse_request(kind, args) {
        Ok(req) => match execute(&req, started) {
            Ok(receipt) => receipt,
            Err(said) if said["ok"] == true => return finish(Ok(said)),
            Err(said) => return finish(Err(said)),
        },
        Err(error) => {
            let op_id = named_op_id(args);
            let op = kind.as_str();
            let refused = Receipt::failure(op, op_id.as_deref(), None, Code::BadRequest, error);
            Receipt {
                sent: speaks(kind).then(|| sent_before(&store, op_id.as_deref())),
                ..refused
            }
        }
    };
    let ok = receipt.ok;
    let line = serde_json::to_value(receipt.settled())?;
    finish(if ok { Ok(line) } else { Err(line) })
}

fn speaks(kind: OpKind) -> bool {
    matches!(kind, OpKind::Say | OpKind::Redirect)
}

/// What is known of the message under `op_id` by a request that was refused
/// before it had claimed that id. It sent nothing itself, but it may be the
/// retry of one that did.
pub(crate) fn sent_before(store: &Store, op_id: Option<&str>) -> Option<bool> {
    let Some(op_id) = op_id else {
        return Some(false);
    };
    match store.op_status(op_id) {
        Ok((OpState::None | OpState::Queued, _)) => Some(false),
        Ok(_) | Err(_) => None,
    }
}

/// Print the one line. A failure says its sentence on stderr as well: that is
/// the only part an older bridge shows.
fn finish(answer: Result<Value, Value>) -> anyhow::Result<i32> {
    let (line, code) = match answer {
        Ok(line) => (line, 0),
        Err(line) => {
            eprintln!("{}", line["error"].as_str().unwrap_or_default());
            (line, 1)
        }
    };
    println!("{line}");
    std::io::Write::flush(&mut std::io::stdout())?;
    Ok(code)
}

fn query_failed(op: &'static str, args: &[&str], code: Code, error: String) -> Value {
    let receipt = Receipt::failure(op, named_op_id(args).as_deref(), None, code, error);
    serde_json::to_value(receipt).unwrap_or_default()
}

/// The operation id of a command that takes nothing else.
fn only_op_id(args: &[&str]) -> Result<String, String> {
    let o = parse_options(args)?;
    let only = Options {
        op_id: o.op_id,
        ..Options::default()
    };
    match o.op_id {
        Some(id) if o == only && is_uuid(id) => Ok(id.to_ascii_lowercase()),
        _ => Err("只能带 --op-id <UUID>".into()),
    }
}

/// What became of one operation. It never runs or finishes one: asking by
/// repeating the request would carry out one that had never arrived.
fn op_status(store: &Store, args: &[&str]) -> Result<Value, Value> {
    let op_id = only_op_id(args).map_err(|e| query_failed("op", args, Code::BadRequest, e))?;
    let (state, receipt) = store.op_status(&op_id).map_err(|e| {
        query_failed(
            "op",
            args,
            Code::Unknown,
            format!("查不到操作结果，别重发：{e}"),
        )
    })?;
    let mut line = serde_json::json!({
        "ok": true,
        "op": "op",
        "op_id": op_id,
        "state": state,
        "receipt": receipt,
    });
    if state == OpState::Queued {
        line["blocked_by"] = line["receipt"]["blocked_by"].clone();
        line["other"] = line["receipt"]["other"].clone();
    }
    Ok(line)
}

/// Every dispatched task in number order, archived ones only with `--all`. A
/// fresh snapshot knows how each is doing; the ledger has them all, also the
/// ones the snapshot had no room for.
fn tasks(store: &Store, args: &[&str]) -> Result<Value, Value> {
    let bad = |error: String| query_failed("tasks", args, Code::BadRequest, error);
    let o = parse_options(args).map_err(bad)?;
    let only = Options {
        json: true,
        all: o.all,
        ..Options::default()
    };
    if o != only {
        return Err(bad("用法：agent-office tasks --json [--all]".into()));
    }
    let list = || -> std::io::Result<Vec<Task>> {
        let (rows, ops) = (store.ledger()?, store.ops()?);
        let seen = snapshot_tasks(store);
        Ok(rows
            .iter()
            .map(|row| {
                let filed = Task::from_files(store, row, &rows, &ops);
                match seen.iter().find(|t| t.session_id == row.session_id) {
                    Some(live) => Task {
                        // The snapshot may be from before the last operation.
                        archived: filed.archived && (live.archived || archived(row, &ops)),
                        ..with_queue(live.clone(), filed.queued)
                    },
                    None => filed,
                }
            })
            .filter(|t| o.all || !t.archived)
            .collect())
    };
    match list() {
        Ok(tasks) => Ok(serde_json::json!({ "ok": true, "tasks": tasks })),
        Err(e) => Err(query_failed(
            "tasks",
            args,
            Code::Unknown,
            format!("读任务列表失败：{e}"),
        )),
    }
}

/// `live` with the message waiting right now: a cancel needs its id before
/// the window has rewritten the snapshot. What holds that message up is the
/// snapshot's to say, which sees each attempt to send it.
fn with_queue(mut live: Task, queued: Option<Queued>) -> Task {
    let before = std::mem::replace(&mut live.queued, queued);
    match (&mut live.queued, before) {
        (Some(now), Some(before)) if now.op_id == before.op_id => {
            now.blocked_by = before.blocked_by;
            now.other = before.other;
        }
        (Some(_), None) => {
            live.can.retain(|a| *a != Action::Queue);
            live.can.push(Action::Cancel);
        }
        (None, Some(_)) => live.can.retain(|a| *a != Action::Cancel),
        _ => {}
    }
    live
}

/// The running office's tasks; none when it is not running, or when its
/// snapshot cannot be read. The ledger answers then, claiming no run state.
fn snapshot_tasks(store: &Store) -> Vec<Task> {
    #[derive(Deserialize)]
    struct Snapshot {
        #[serde(default)]
        tasks: Vec<Task>,
    }
    let path = store.snapshot_path();
    let read = || -> std::io::Result<Vec<Task>> {
        let written = std::fs::metadata(&path)?.modified()?;
        if SystemTime::now()
            .duration_since(written)
            .is_ok_and(|age| age > SNAPSHOT_STALE)
        {
            return Ok(Vec::new());
        }
        let snap: Snapshot = serde_json::from_slice(&std::fs::read(&path)?)?;
        Ok(snap.tasks)
    };
    match read() {
        Ok(tasks) => tasks,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            eprintln!("agent-office: {} 读不了：{e}", path.display());
            Vec::new()
        }
    }
}

// ── carrying an operation out ────────────────────────────────────────────

/// The page gives up after this. The answer should be there by then.
const BUDGET: Duration = Duration::from_secs(45);
/// What must be left of it before anything is stopped: from there on the
/// operation goes to its end whatever the time.
const STOP_NEEDS: Duration = Duration::from_secs(25);
const SESSION_WAIT: Duration = Duration::from_secs(5);
const LIST_RUN: Duration = Duration::from_secs(5);
const STOP_RUN: Duration = Duration::from_secs(10);
const WAKE_RUN: Duration = Duration::from_secs(30);
/// A stopped process takes about a second. One that takes this long is stuck.
const EXIT_WAIT: Duration = Duration::from_secs(15);
/// The daemon restarts a crashed session after 10 to 13 seconds, so one
/// without a process is watched past that before it counts as stopped.
const RESTART_WATCH: Duration = Duration::from_secs(15);
const SETTLE_WAIT: Duration = Duration::from_secs(3);
/// The daemon takes about half a second to start.
const DAEMON_WAIT: Duration = Duration::from_secs(5);
const LEFTOVER_WAIT: Duration = Duration::from_secs(5);
const CONFIRM_WAIT: Duration = Duration::from_secs(10);
const KILL_WAIT: Duration = Duration::from_secs(5);
const DSH_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);
const LIST_POLL: Duration = Duration::from_millis(250);

const MAY_RESUME: &str = "再次续聊时，之前的子代理会恢复，可能重复执行命令";
const MIGHT_RESUME: &str =
    "不能确认之前的子代理都已结束；再次续聊时，没结束的会恢复，可能重复执行命令";
const RESUMING: &str =
    "旧子代理会先恢复，再由主会话尝试停掉，期间可能重复执行命令；这里不能确认它们是否已停下";
const FULL: &str = "这个会话已经有一条排队的消息，先等它送达或取消它";
const NO_RECORD: &str = "不能确认没有残留命令";

/// One operation on one task.
struct Job<'a> {
    store: &'a Store,
    op: &'static str,
    op_id: &'a str,
    kind: OpKind,
    row: &'a LedgerRow,
    rows: &'a [LedgerRow],
    text: &'a str,
    allow_resume: bool,
    expect_turn: Option<u64>,
    /// A queued message getting its turn, which its receipt then says.
    delivering: bool,
    /// [`Receipt::sent`] as it is at this step. It moves only with what is
    /// done: not known from right before something is started that could
    /// deliver the message, until it is proven either way.
    sent: &'a Cell<Option<bool>>,
    /// When this process started on it.
    started: Instant,
}

impl Job<'_> {
    fn speaks(&self) -> bool {
        speaks(self.kind)
    }

    fn fail(&self, code: Code, error: impl Into<String>) -> Receipt {
        Receipt {
            sent: self.speaks().then(|| self.sent.get()),
            ..Receipt::failure(self.op, Some(self.op_id), Some(self.row), code, error)
        }
    }

    fn success(&self, interrupted: bool, mut now: Final) -> Receipt {
        match self.kind {
            OpKind::Finish => now.archived = true,
            OpKind::Say | OpKind::Redirect | OpKind::Unarchive => now.archived = false,
            _ => {}
        }
        Receipt {
            sent: self.speaks().then(|| self.sent.get()),
            ..Receipt::success(self.op, self.op_id, self.row, interrupted, now)
        }
    }

    fn refused(&self, refusal: Refusal) -> Receipt {
        let mut receipt = self.fail(refusal.code, refusal.error);
        receipt.other = (refusal.code == Code::SiblingBusy).then_some(refusal.other);
        receipt.final_state = refusal.now;
        receipt
    }

    fn in_time(&self) -> Result<(), Refusal> {
        if self.started.elapsed() + STOP_NEEDS > BUDGET {
            return Err(Refusal::new(
                Code::Locked,
                "前面的检查花了太久，剩下的时间不够安全地停止，什么都没做。稍后再试",
            ));
        }
        Ok(())
    }
}

/// Why nothing was done.
struct Refusal {
    code: Code,
    error: String,
    other: Option<Other>,
    now: Option<Final>,
}

impl Refusal {
    fn new(code: Code, error: impl Into<String>) -> Self {
        Self {
            code,
            error: error.into(),
            other: None,
            now: None,
        }
    }

    /// What a message can wait for. Anything else is for a person to settle.
    fn blocked_by(&self) -> Option<BlockedBy> {
        Some(match self.code {
            Code::Busy => BlockedBy::Busy,
            Code::Background | Code::QueuePending => BlockedBy::Background,
            Code::SiblingBusy => BlockedBy::SiblingBusy,
            Code::Waiting => BlockedBy::Waiting,
            Code::Interactive => BlockedBy::Interactive,
            Code::Locked => BlockedBy::Locked,
            _ => return None,
        })
    }
}

/// What every check passed on, with nothing done yet.
enum Plan {
    Claude(Box<ClaudePlan>),
    Cursor(Box<CursorPlan>),
    Dsh(DshPlan),
}

impl Plan {
    /// Only when a stop follows: see [`crate::store::Operation::begin`].
    fn before(&self) -> Option<StopSnapshot> {
        match self {
            Self::Claude(plan) => plan.before.clone(),
            Self::Cursor(plan) => plan.before.clone(),
            Self::Dsh(plan) => plan.before.clone(),
        }
    }
}

fn plan(job: &Job, ops: &[OpRow]) -> Result<Plan, Refusal> {
    if job.speaks() {
        if !crate::roles::office_up() {
            return Err(Refusal::new(
                Code::OfficeDown,
                "agent-office 没在运行，没有发送：先开着它，进度才能送出来",
            ));
        }
        if !Path::new(&job.row.dir).is_dir() {
            return Err(Refusal::new(
                Code::BadRequest,
                format!("目录 {} 已经不在了，没有发送", job.row.dir),
            ));
        }
    }
    let plan = match job.row.host.as_str() {
        "claude" => plan_claude(job, ops).map(|p| Plan::Claude(Box::new(p))),
        "cursor" => plan_cursor(job, ops).map(|p| Plan::Cursor(Box::new(p))),
        "dsh" => plan_dsh(job, ops).map(Plan::Dsh),
        host => Err(Refusal::new(
            Code::WrongHost,
            format!("不认识的宿主：{host}"),
        )),
    };
    plan.map_err(|mut refusal| {
        if let Some(now) = &mut refusal.now {
            now.archived = archived(job.row, ops);
        }
        refusal
    })
}

/// Do what `plan` allows and record how it ended. The caller holds the
/// session lock until this returns.
fn carry_out(job: &Job, ops: &[OpRow], plan: Plan, mut begun: Begun) -> Receipt {
    let mut copies = Vec::new();
    let receipt = match plan {
        Plan::Claude(plan) => run_claude(job, ops, &plan, &mut copies),
        Plan::Cursor(plan) => run_cursor(job, ops, &plan, &mut begun),
        Plan::Dsh(_) => run_dsh(job, ops),
    };
    end(job, begun, copies, receipt)
}

fn end(job: &Job, begun: Begun, copies: Vec<String>, mut receipt: Receipt) -> Receipt {
    receipt.queued = job.delivering.then_some(false);
    let receipt = receipt.settled();
    match begun.end(Some(&job.row.session_id), copies, &receipt) {
        Ok(()) => receipt,
        Err(e) => unrecorded(job, receipt, &e),
    }
}

/// What a retry will hear from now on, with what is known after all.
fn unrecorded(job: &Job, receipt: Receipt, e: &std::io::Error) -> Receipt {
    let said = receipt.error.map_or_else(
        || "操作已经执行".to_owned(),
        |error| format!("操作没有成功（{error}）"),
    );
    Receipt {
        interrupted: receipt.interrupted,
        queue_cancelled: receipt.queue_cancelled,
        final_state: receipt.final_state,
        ..job.fail(
            Code::Unknown,
            format!("{said}，但结果没能记下来：{e}。先看会话现在的状态，别重发"),
        )
    }
}

/// `Err` is a receipt given before, exactly as it was said then.
fn execute(req: &Request, started: Instant) -> Result<Receipt, Value> {
    let op = req.kind.as_str();
    let fail = |row, code, error: String| {
        let id = Some(req.op_id.as_str());
        let before = || sent_before(&Store::from_env(), id);
        Ok(Receipt {
            sent: speaks(req.kind).then(before),
            ..Receipt::failure(op, id, row, code, error)
        })
    };
    let opened = Store::open().and_then(|store| Ok((store.ledger()?, store)));
    let (rows, store) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            return fail(None, Code::Locked, format!("读派活台账失败，没有执行：{e}"));
        }
    };
    let Some(row) = find_task(&rows, &req.task) else {
        let code = if req.from.is_some() {
            Code::NotDispatched
        } else {
            Code::NoSuchTask
        };
        return fail(None, code, "台账里没有这个任务".into());
    };
    if let Some((host, dir)) = &req.from {
        if *host != row.host {
            let error = format!("宿主和台账不一致：台账里是 {}，没有执行", row.host);
            return fail(Some(row), Code::WrongHost, error);
        }
        if !same_dir(dir, Path::new(&row.dir)) {
            let error = format!("目录和台账不一致：台账里是 {}，没有执行", row.dir);
            return fail(Some(row), Code::BadRequest, error);
        }
    }
    // Until the id is claimed as a new one, it may have been used.
    let sent = Cell::new(None);
    let job = Job {
        store: &store,
        op,
        op_id: &req.op_id,
        kind: req.kind,
        row,
        rows: &rows,
        text: &req.text,
        allow_resume: req.allow_resume,
        expect_turn: req.expect_turn,
        delivering: false,
        sent: &sent,
        started,
    };
    // A consent is part of what was asked, and so is a cancel's target.
    let mut asked = serde_json::json!([req.text, req.allow_resume, req.target]);
    // Only when given: what was asked before there was one stays the same.
    if let (Some(turn), Some(asked)) = (req.expect_turn, asked.as_array_mut()) {
        asked.push(turn.into());
    }
    let asked = asked.to_string();
    let fp = fingerprint(
        req.kind,
        &row.host,
        &row.role,
        &row.dir,
        &row.session_id,
        &asked,
    );
    let claimed = match store.start_op(&req.op_id, req.kind, &fp) {
        Ok(OpStart::New(claimed)) => claimed,
        Ok(OpStart::Replayed(said) | OpStart::Queued(said)) => return Err(said),
        Ok(other) => {
            let (code, error) = not_started(&other);
            return Ok(job.fail(code, error));
        }
        Err(e) => return Ok(job.fail(Code::Locked, format!("拿不到操作锁，没有执行：{e}"))),
    };
    sent.set(Some(false));
    Ok(match &req.target {
        Some(target) => cancel(&job, &claimed, target),
        None => operate(&job, &claimed, req.queue),
    })
}

/// Why an operation id cannot be used, for the cases that have no receipt.
pub(crate) fn not_started(start: &OpStart) -> (Code, &'static str) {
    match start {
        OpStart::Conflict => (Code::OpConflict, "这个操作 id 已经用在别的请求上，没有执行"),
        OpStart::Running => (Code::OpRunning, "这个操作还在执行，稍后用同一个 id 查结果"),
        _ => (
            Code::Unknown,
            "上次执行到一半中断了，结果未知，没有重新执行。先看现在的状态，别重发",
        ),
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Only the journal lock: a delivery may be holding the message's operation
/// and waiting for the session.
fn cancel(job: &Job, claimed: &Operation, target: &str) -> Receipt {
    let begun = match claimed.begin(Some(&job.row.session_id), None) {
        Ok(begun) => begun,
        Err(e) => return not_begun(job, &e),
    };
    let receipt = match job.store.cancel_queued(job.row, target) {
        Ok(Cancelled::Yes) => {
            let ops = job.store.ops().unwrap_or_default();
            job.success(false, unlooked(job, &ops))
        }
        Ok(Cancelled::AlreadySent) => job.fail(
            Code::AlreadySent,
            "这条消息已经开始送达，取消不了。先看会话现在的状态",
        ),
        Ok(Cancelled::NotQueued) => job.fail(
            Code::BadRequest,
            "这个任务没有这条排队的消息：可能已经送达、已经取消，或者不属于它",
        ),
        Err(e) => job.fail(
            Code::Unknown,
            format!("不确定有没有取消：{e}。先查这条消息的状态"),
        ),
    };
    end(job, begun, Vec::new(), receipt)
}

fn not_begun(job: &Job, e: &std::io::Error) -> Receipt {
    job.fail(
        Code::Unknown,
        format!("没有执行，但操作日志写失败，这个操作 id 不能再用：{e}"),
    )
}

fn operate(job: &Job, claimed: &Operation, queue: bool) -> Receipt {
    let sid = &job.row.session_id;
    let has_queued = |ops: &[OpRow]| session_ops(ops, sid).queued.is_some();
    // Before the lock too: a delivery under way has it, and says the same.
    match job.store.ops() {
        Ok(ops) if job.kind == OpKind::Say && has_queued(&ops) => {
            return job.fail(Code::QueueFull, FULL);
        }
        Ok(_) => {}
        Err(e) => return job.fail(Code::Locked, format!("读操作日志失败，没有执行：{e}")),
    }
    // A queued one has to be for the turn that a message on its way starts,
    // so that one is waited for, as long as a stop still fits in after it.
    let wait = match queue {
        true => (BUDGET - STOP_NEEDS - LIST_RUN).saturating_sub(job.started.elapsed()),
        false => Duration::ZERO,
    };
    let refuse = |job: &Job, refusal: Refusal| match refusal.blocked_by() {
        Some(blocked_by) if queue => enqueue(job, claimed, blocked_by, refusal),
        _ => job.refused(refusal),
    };
    let _lock = match claimed.lock_session(sid, wait.max(SESSION_WAIT)) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            let error = "另一个操作正在处理这个会话，没有执行";
            // What turn this would be queued for is about to change.
            let refusal = Refusal::new(Code::Locked, error);
            return match job.store.ops() {
                Ok(ops) if !is_sending(&ops, sid) => refuse(job, refusal),
                _ => job.refused(refusal),
            };
        }
        Err(e) => return job.fail(Code::Locked, format!("拿不到会话锁，没有执行：{e}")),
    };
    // As they are now that nobody else can change this session.
    let (rows, ops) = match job.store.ledger().and_then(|l| Ok((l, job.store.ops()?))) {
        Ok(now) => now,
        Err(e) => return job.fail(Code::Locked, format!("读任务记录失败，没有执行：{e}")),
    };
    let Some(row) = rows.iter().find(|r| r.session_id == *sid) else {
        return job.fail(Code::NoSuchTask, "台账里没有这个任务");
    };
    let job = &Job {
        row,
        rows: &rows,
        ..*job
    };
    if job.kind == OpKind::Say && has_queued(&ops) {
        return job.fail(Code::QueueFull, FULL);
    }
    if let Some(refusal) = another_turn(job) {
        return job.refused(refusal);
    }
    if job.kind == OpKind::Unarchive {
        return match claimed.begin(Some(sid), None) {
            Ok(begun) => end(
                job,
                begun,
                Vec::new(),
                job.success(false, unlooked(job, &ops)),
            ),
            Err(e) => not_begun(job, &e),
        };
    }
    let plan = match plan(job, &ops) {
        Ok(plan) => plan,
        Err(refusal) => return refuse(job, refusal),
    };
    match claimed.begin(Some(sid), plan.before()) {
        Ok(begun) => carry_out(job, &ops, plan, begun),
        Err(e) => not_begun(job, &e),
    }
}

/// Whether a message to this session has begun and not ended.
fn is_sending(ops: &[OpRow], sid: &str) -> bool {
    let unfinished = session_ops(ops, sid).unfinished;
    ops.iter()
        .any(|r| r.phase != OpPhase::Queued && speaks(r.kind) && unfinished.contains(&r.op_id))
}

/// The turn the message answers is over, or may be. A look up to some seconds
/// old cannot see the very last one, which the checks after this one do; this
/// is for an answer to something asked long before.
fn another_turn(job: &Job) -> Option<Refusal> {
    let expected = job.expect_turn?;
    let seen = snapshot_tasks(job.store);
    let task = seen.iter().find(|t| t.session_id == job.row.session_id);
    (task.map(|t| t.turn) != Some(expected)).then(|| {
        let error = "它已经到了新的一轮（或者不能确认），没有送到。看过再决定要不要发";
        Refusal::new(Code::Stale, error)
    })
}

fn enqueue(job: &Job, claimed: &Operation, blocked_by: BlockedBy, refusal: Refusal) -> Receipt {
    // Also without the session's lock.
    if let Some(refusal) = another_turn(job) {
        return job.refused(refusal);
    }
    let ops = match job.store.ops() {
        Ok(ops) => ops,
        Err(e) => return job.fail(Code::Locked, format!("读操作日志失败，没有排队：{e}")),
    };
    let (turn_key, question_key) = asked_now(job.row, &ops);
    if turn_key.is_none() {
        // Nothing to compare with later, so it could never be sent.
        return job.refused(Refusal {
            error: format!("{}；读不到对话进度，也没有排队", refusal.error),
            ..refusal
        });
    }
    let now = refusal.now.unwrap_or_else(|| unlooked(job, &ops));
    let receipt = Receipt::queued(job.op_id, job.row, blocked_by, refusal.other, now);
    match claimed.queue(
        &job.row.session_id,
        job.text,
        turn_key,
        question_key,
        &receipt,
    ) {
        Ok(true) => receipt,
        Ok(false) => job.fail(Code::QueueFull, FULL),
        Err(e) => {
            // If it is queued after all, the window may be sending it by now.
            job.sent.set(None);
            job.fail(
                Code::Unknown,
                format!("不确定有没有排上队：{e}。先查这条消息的状态"),
            )
        }
    }
}

/// The turn a message sent now would answer, and its question.
fn asked_now(row: &LedgerRow, ops: &[OpRow]) -> (Option<String>, Option<String>) {
    let sid = &row.session_id;
    let turn = match row.host.as_str() {
        "claude" | "dsh" => turn_now(row),
        _ => {
            // Each run is a turn of its own.
            let run = ops
                .iter()
                .rev()
                .find(|r| r.run.is_some() && r.session_id.as_deref() == Some(sid));
            let question = run
                .and_then(|r| cursor_result(sid, r.run.as_ref()?))
                .and_then(|reply| Some(Text::new(claude_state::question_in(&reply)?).key));
            return (run.map(|r| r.op_id.clone()), question);
        }
    };
    (turn.turn_key, turn.question.map(|q| q.key))
}

/// What its transcript or log says now. Cursor's tells less.
fn turn_now(row: &LedgerRow) -> claude_state::Turn {
    let sid = &row.session_id;
    match row.host.as_str() {
        "claude" => claude_state::inspect(sid, None),
        "dsh" => crate::dsh::transcripts_dir()
            .map(|dir| claude_state::inspect_log(&crate::tasks::task_log(&dir, sid)))
            .unwrap_or_default(),
        _ => claude_state::Turn::default(),
    }
}

/// Set by the window for a delivery: the key of the last reply it has told
/// the owner of, empty for none. Not for what this starts.
pub(crate) const TOLD: &str = "AGENT_OFFICE_TOLD";

/// Whether that is still the last one. A reply written since has to be told
/// first, and one that cannot be read may be such a reply. Each Cursor run is
/// a turn of its own, so there it is never asked.
fn is_told(row: &LedgerRow, told: Option<&str>) -> bool {
    let Some(told) = told.filter(|_| row.host != "cursor") else {
        return true;
    };
    let turn = turn_now(row);
    turn.transcript_at.is_some() && turn.reply.map_or(String::new(), |r| r.key) == told
}

/// What the files alone say, with no look at the session itself.
fn unlooked(job: &Job, ops: &[OpRow]) -> Final {
    Final {
        run: RunState::Unknown,
        archived: archived(job.row, ops),
        pid: None,
        cli_state: None,
        verified_by: VerifiedBy::Ledger,
        checked_at: now(),
        leftover: Vec::new(),
        note: None,
    }
}

/// A person's message after the finish brought it back.
fn archived(row: &LedgerRow, ops: &[OpRow]) -> bool {
    let Some(at) = session_ops(ops, &row.session_id).archived_at else {
        return false;
    };
    let (turn_key, _) = asked_now(row, ops);
    let spoke = turn_key.and_then(|ms| ms.parse::<u64>().ok());
    spoke.is_none_or(|ms| ms / 1000 <= at)
}

/// After a confirmed stop: the message waiting would start it right again.
/// `Ok` says whether there was one.
fn drop_queued(job: &Job) -> std::io::Result<bool> {
    if !matches!(job.kind, OpKind::Stop | OpKind::Redirect | OpKind::Finish) {
        return Ok(false);
    }
    let Some(queued) = session_ops(&job.store.ops()?, &job.row.session_id).queued else {
        return Ok(false);
    };
    Ok(job.store.cancel_queued(job.row, &queued)? == Cancelled::Yes)
}

fn queue_stuck(job: &Job, e: &std::io::Error) -> Receipt {
    let own = if job.speaks() {
        "。这次的消息没有发送"
    } else {
        ""
    };
    job.fail(
        Code::Unknown,
        format!("会话已停下，但不确定排队的消息有没有取消，它可能会让会话再次开工：{e}{own}"),
    )
}

/// Send one queued message if its session can take it now. The window runs
/// it. Whatever cannot be told leaves it queued.
fn deliver(args: &[&str], started: Instant) -> Result<Value, Value> {
    let told = std::env::var_os(TOLD).map(|key| key.to_string_lossy().into_owned());
    let op_id = only_op_id(args).map_err(|error| {
        let mut line = query_failed("deliver", args, Code::BadRequest, error);
        let named = named_op_id(args);
        line["sent"] = sent_before(&Store::from_env(), named.as_deref()).into();
        line
    })?;
    let still = |blocked_by: BlockedBy, other: Option<Other>| {
        Ok(serde_json::json!({
            "ok": true,
            "op": "deliver",
            "op_id": op_id,
            "queued": true,
            "blocked_by": blocked_by,
            "other": other,
        }))
    };
    let gone = |store: &Store| {
        // Another process may have just ended it. What the journal says
        // without an end is not known.
        let ended = store.ops().is_ok_and(|ops| {
            ops.iter()
                .any(|r| r.op_id == op_id && r.phase == OpPhase::End && r.receipt.is_some())
        });
        Ok(serde_json::json!({
            "ok": true,
            "op": "deliver",
            "op_id": op_id,
            "queued": false,
            "state": if ended { OpState::Done } else { OpState::Unknown },
        }))
    };
    let report = |e: std::io::Error| eprintln!("agent-office: {op_id} 继续排队：{e}");
    let store = match Store::open() {
        Ok(store) => store,
        Err(e) => {
            report(e);
            return still(BlockedBy::Locked, None);
        }
    };
    let delivery = match store.start_delivery(&op_id) {
        Ok(DeliverStart::Ready(delivery)) => delivery,
        Ok(DeliverStart::NotQueued) => return gone(&store),
        Ok(DeliverStart::Running) => return still(BlockedBy::Locked, None),
        Err(e) => {
            report(e);
            return still(BlockedBy::Locked, None);
        }
    };
    let sid = delivery.message.session_id.clone();
    let text = delivery.message.text.clone();
    let _lock = match delivery.op.lock_session(&sid, SESSION_WAIT) {
        Ok(Some(lock)) => lock,
        Ok(None) => return still(BlockedBy::Locked, None),
        Err(e) => {
            report(e);
            return still(BlockedBy::Locked, None);
        }
    };
    let (rows, ops) = match store.ledger().and_then(|l| Ok((l, store.ops()?))) {
        Ok(now) => now,
        Err(e) => {
            report(e);
            return still(BlockedBy::Locked, None);
        }
    };
    let Some(row) = rows.iter().find(|r| r.session_id == sid) else {
        return still(BlockedBy::Locked, None);
    };
    // Claimed while it was still waiting, so nobody has sent it.
    let sent = Cell::new(Some(false));
    let job = Job {
        store: &store,
        op: "say",
        op_id: &op_id,
        kind: OpKind::Say,
        row,
        rows: &rows,
        text: &text,
        allow_resume: false,
        expect_turn: None,
        delivering: true,
        sent: &sent,
        started,
    };
    let answer = |mut receipt: Receipt| {
        receipt.queued = Some(false);
        let ok = receipt.ok;
        let line = serde_json::to_value(receipt.settled()).unwrap_or_default();
        if ok { Ok(line) } else { Err(line) }
    };

    let first = fresh(&job, &ops, &delivery.message);
    let unsure = matches!(first, Freshness::Unsure);
    let refusal = match first {
        Freshness::Stale => Refusal::new(
            Code::Stale,
            "没有送到：排队之后有了新消息或新问题。看过再决定要不要重发",
        ),
        // A conversation that is gone is always unsure, and only this tells.
        Freshness::Fresh | Freshness::Unsure => match plan(&job, &ops) {
            Ok(plan) => {
                // Checked against what the checks above went on, which were
                // only then read: a question can have come up in between.
                if !matches!(fresh(&job, &ops, &delivery.message), Freshness::Fresh)
                    || !is_told(row, told.as_deref())
                {
                    return still(BlockedBy::Locked, None);
                }
                return match delivery.begin(plan.before()) {
                    Ok(Some(begun)) => answer(carry_out(&job, &ops, plan, begun)),
                    Ok(None) => gone(&store),
                    Err(e) => answer(not_begun(&job, &e)),
                };
            }
            Err(refusal) => refusal,
        },
    };
    let over = match refusal.code {
        Code::Stale | Code::ResumesAgents => !unsure,
        code if never_passes(code) => {
            // A folder can be moved aside for a moment.
            std::thread::sleep(AGAIN);
            plan(&job, &ops).is_err_and(|again| again.code == code)
        }
        _ => false,
    };
    if !over {
        if unsure {
            return still(BlockedBy::Locked, None);
        }
        let blocked_by = refusal.blocked_by().unwrap_or(BlockedBy::Locked);
        if refusal.blocked_by().is_none() {
            eprintln!("agent-office: {op_id} 继续排队：{}", refusal.error);
        }
        return still(blocked_by, refusal.other);
    }
    let mut receipt = job.refused(refusal);
    receipt.queued = Some(false);
    if receipt.code == Some(Code::ResumesAgents) {
        receipt.error = Some("没有送到：再次续聊会恢复之前的子代理，需要你确认".into());
    }
    let receipt = receipt.settled();
    match delivery.end_unsent(&receipt) {
        Ok(true) => answer(receipt),
        Ok(false) => gone(&store),
        Err(e) => {
            report(e);
            still(BlockedBy::Locked, None)
        }
    }
}

/// How long before a queued message is given up for what never passes.
const AGAIN: Duration = Duration::from_secs(1);

/// What keeps a queued message from ever being sent. Anything else may pass:
/// a sign-in, a host that is not running, a look that failed or took too
/// long. There a message waits, as giving up cannot be taken back.
fn never_passes(code: Code) -> bool {
    match code {
        Code::BadRequest | Code::NoSuchTask | Code::WrongHost | Code::Unsupported => true,
        Code::NotDispatched
        | Code::Interactive
        | Code::Busy
        | Code::Waiting
        | Code::Background
        | Code::SiblingBusy
        | Code::Locked
        | Code::OfficeDown
        | Code::HostDown
        | Code::HostArchived
        | Code::QueuePending
        | Code::QueueFull
        | Code::ResumesAgents
        | Code::Stale
        | Code::AlreadySent
        | Code::Cancelled
        | Code::Identity
        | Code::StopTimeout
        | Code::Raced
        | Code::Leftover
        | Code::CopyStopped
        | Code::CopyRunning
        | Code::WakeFailed
        | Code::StillRunning
        | Code::OpRunning
        | Code::OpConflict
        | Code::Unknown => false,
    }
}

enum Freshness {
    Fresh,
    /// Something was said or asked since, and this is no answer to that.
    Stale,
    Unsure,
}

fn fresh(job: &Job, ops: &[OpRow], message: &QueuedMessage) -> Freshness {
    let (turn_key, question_key) = asked_now(job.row, ops);
    let (Some(turn_key), Some(asked_in)) = (&turn_key, &message.turn_key) else {
        return Freshness::Unsure;
    };
    // A question that is gone again can still be answered.
    let another = question_key.is_some() && question_key != message.question_key;
    if turn_key != asked_in || another {
        Freshness::Stale
    } else {
        Freshness::Fresh
    }
}

// ── processes ────────────────────────────────────────────────────────────

/// One row of `ps`.
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    zombie: bool,
    /// The executable's name, or with [`processes`]`(true)` its whole
    /// command line, which never leaves this process.
    command: String,
}

/// Who a signal is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    One(i32),
    /// The group this process leads.
    Group(i32),
}

/// The system calls that choose whom a signal goes to, and the signal. A test
/// stands in for them: it cannot have a real number reused at a given moment.
trait System {
    /// Every process, or an error: a missing row would read as one that
    /// exited.
    fn processes(&self, with_args: bool) -> Result<Vec<Process>, String>;
    /// `None` when it cannot be told, which is no proof that it is gone.
    fn start(&self, pid: i32) -> Option<u64>;
    /// Only a clear "no such process" is a no.
    fn exists(&self, pid: i32) -> bool;
    fn signal(&self, to: Target, kill: bool);
    fn pause(&self);
}

struct Real;

impl System for Real {
    fn processes(&self, with_args: bool) -> Result<Vec<Process>, String> {
        processes(with_args)
    }

    fn start(&self, pid: i32) -> Option<u64> {
        (pid > 0).then(|| pid_start_marker(pid)).flatten()
    }

    #[cfg(unix)]
    fn exists(&self, pid: i32) -> bool {
        use rustix::{io::Errno, process};
        // Zero and below stand for groups. Signal 0 only asks.
        pid > 0
            && process::Pid::from_raw(pid)
                .is_some_and(|pid| process::test_kill_process(pid) != Err(Errno::SRCH))
    }

    #[cfg(not(unix))]
    fn exists(&self, pid: i32) -> bool {
        pid > 0
    }

    #[cfg(unix)]
    fn signal(&self, to: Target, kill: bool) {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        let signal = if kill { Signal::KILL } else { Signal::TERM };
        let (Target::One(pid) | Target::Group(pid)) = to;
        // 0 is this process's own group, 1 is launchd, and below are groups.
        let Some(id) = (pid > 1).then(|| Pid::from_raw(pid)).flatten() else {
            return;
        };
        // It may have just gone, which is what this is for.
        let _ = match to {
            Target::One(_) => kill_process(id, signal),
            Target::Group(_) => kill_process_group(id, signal),
        };
    }

    #[cfg(not(unix))]
    fn signal(&self, _: Target, _: bool) {}

    fn pause(&self) {
        std::thread::sleep(POLL);
    }
}

fn processes(with_args: bool) -> Result<Vec<Process>, String> {
    let columns = if with_args {
        "pid=,ppid=,pgid=,stat=,args="
    } else {
        // Not `comm`: a process can write its arguments there.
        "pid=,ppid=,pgid=,stat=,ucomm="
    };
    let out = claude_cli::run(
        Path::new("/bin/ps"),
        &["-axww", "-o", columns],
        None,
        LIST_RUN,
    )
    .map_err(|e| format!("查不到系统进程：{e}"))?;
    let rows: Option<Vec<Process>> = out.stdout.lines().map(process).collect();
    match rows {
        Some(rows) if out.status.success() && !rows.is_empty() => Ok(rows),
        _ => Err("查不到系统进程：ps 的结果读不了".into()),
    }
}

fn process(line: &str) -> Option<Process> {
    let mut rest = line;
    let mut next = || {
        let (word, after) = rest
            .trim_start()
            .split_once(char::is_whitespace)
            .unwrap_or((rest.trim_start(), ""));
        rest = after;
        word
    };
    let (pid, parent, group, stat) = (next(), next(), next(), next());
    Some(Process {
        pid: pid.parse().ok()?,
        parent: parent.parse().ok()?,
        group: group.parse().ok()?,
        zombie: stat.starts_with('Z'),
        command: rest.trim().to_owned(),
    })
}

/// Whether `one` is still running. Only proof that it is not counts.
fn alive(one: &ProcessId) -> bool {
    alive_on(&Real, one)
}

fn alive_on(sys: &dyn System, one: &ProcessId) -> bool {
    if !sys.exists(one.pid) {
        return false;
    }
    match sys.start(one.pid) {
        Some(start) => start == one.start,
        // Gone since, or a zombie, which macOS has no start for.
        None => match sys.processes(false) {
            Ok(all) => all.iter().any(|p| p.pid == one.pid && !p.zombie),
            Err(_) => true,
        },
    }
}

/// Whether `pid` is gone or a zombie, by a fresh look.
fn ended(sys: &dyn System, pid: i32) -> bool {
    let running = |all: Vec<Process>| all.iter().any(|p| p.pid == pid && !p.zombie);
    !sys.exists(pid) || sys.processes(false).is_ok_and(|all| !running(all))
}

/// Everything below `pid` as it is now. `None` when that cannot be told.
fn below(sys: &dyn System, pid: i32) -> Option<Vec<ProcessId>> {
    // One that starts or ends something in between is looked at again.
    (0..10).find_map(|_| descendants(sys, pid))
}

/// One look at what is below `pid`. Whatever it lists may be sent a signal,
/// and a number may have been reused between the list it was read in and the
/// start that was read for it. So the list and the start are read again, and
/// one that does not match, parent included, makes the whole look worthless.
fn descendants(sys: &dyn System, pid: i32) -> Option<Vec<ProcessId>> {
    if pid <= 1 {
        return None;
    }
    let all = sys.processes(false).ok()?;
    // Each with its start, if it could be read, and its parent.
    let mut found: Vec<(i32, Option<u64>, i32)> = Vec::new();
    let mut parents = vec![pid];
    while let Some(parent) = parents.pop() {
        for p in all.iter().filter(|p| p.parent == parent && !p.zombie) {
            if p.pid <= 1 || p.pid == pid {
                return None;
            }
            if !found.iter().any(|(seen, ..)| *seen == p.pid) {
                parents.push(p.pid);
                found.push((p.pid, sys.start(p.pid), parent));
            }
        }
    }
    if found.is_empty() {
        return Some(Vec::new());
    }
    let again = sys.processes(false).ok()?;
    let mut same = Vec::new();
    for (pid, start, parent) in found {
        let now = match again.iter().find(|p| p.pid == pid) {
            // Nobody has that number, or only what has ended and waits to be
            // collected, by whoever is its parent by now. It cannot be sent
            // anything, and what was below it has another parent itself.
            None => continue,
            Some(p) if p.zombie => continue,
            Some(p) => p,
        };
        match (start, sys.start(pid)) {
            (Some(was), Some(is)) if was == is && now.parent == parent => {
                same.push(ProcessId { pid, start: was });
            }
            // It may have ended just now. Only that makes this no mismatch.
            (_, None) if ended(sys, pid) => {}
            _ => return None,
        }
    }
    Some(same)
}

/// Which of `recorded` are still running after `wait`.
fn left_running(recorded: &[ProcessId], wait: Duration) -> Vec<Leftover> {
    let start = Instant::now();
    let mut left: Vec<&ProcessId> = recorded.iter().collect();
    loop {
        left.retain(|p| alive(p));
        if left.is_empty() || start.elapsed() >= wait {
            break;
        }
        std::thread::sleep(POLL);
    }
    if left.is_empty() {
        return Vec::new();
    }
    let all = processes(false).unwrap_or_default();
    left.into_iter()
        .map(|p| Leftover {
            pid: p.pid,
            command: all
                .iter()
                .find(|q| q.pid == p.pid)
                .map_or_else(|| "?".to_owned(), |q| q.command.clone()),
        })
        .collect()
}

fn named(left: &[Leftover]) -> String {
    let each: Vec<String> = left
        .iter()
        .map(|l| format!("{}（{}）", l.command, l.pid))
        .collect();
    each.join("、")
}

fn note(parts: &[Option<&str>]) -> Option<String> {
    let parts: Vec<&str> = parts.iter().flatten().copied().collect();
    (!parts.is_empty()).then(|| parts.join("；"))
}

// ── Claude ───────────────────────────────────────────────────────────────

/// What the CLI's list says a session is at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    /// Its process, which the list names.
    Live(i32),
    /// No process, and not meant to have one.
    Down,
    /// No process, and yet not down: it crashed and the daemon may be about
    /// to start it again, or it waited for an answer until it ended by itself.
    /// The list does not tell the two apart.
    NoProcess,
    /// Not on the list at all.
    Absent,
}

struct ClaudePlan {
    bin: PathBuf,
    at: At,
    /// Its row when it was looked at.
    was: Option<Session>,
    turn: Turn,
    before: Option<StopSnapshot>,
    /// Still running from before an earlier stop.
    left: Vec<Leftover>,
    /// Whether that list could be made.
    left_known: bool,
    /// The arguments that send the message, and the message.
    send: Option<(Vec<String>, String)>,
    /// The message is typed into the running session rather than sent by
    /// stopping and resuming it, which would kill what it left running.
    live: bool,
}

fn word(field: &Field<String>) -> Option<&str> {
    match field {
        Field::Is(word) => Some(word),
        _ => None,
    }
}

fn unreadable(what: &str) -> Refusal {
    Refusal::new(
        Code::Locked,
        format!("claude agents 的列表里，这个会话的{what}无法识别，什么都没做"),
    )
}

/// The session's own row, if this build understands all of it.
fn find_session(list: &[Session], sid: &str) -> Result<(At, Option<Session>), Refusal> {
    let mut mine = list.iter().filter(|s| s.session_id == sid);
    let Some(first) = mine.next() else {
        return Ok((At::Absent, None));
    };
    let rest: Vec<&Session> = mine.collect();
    if first.kind != "background" || rest.iter().any(|s| s.kind != "background") {
        return Err(Refusal::new(
            Code::Interactive,
            "它在 Mac 上手动打开着，远程不能操作：在 Mac 上处理，或者先关掉那个窗口",
        ));
    }
    if !rest.is_empty() {
        return Err(unreadable("记录（有两条）"));
    }
    if first.id.as_deref().is_none_or(str::is_empty) {
        return Err(unreadable("短 id"));
    }
    if !matches!(&first.status, Field::Missing)
        && !matches!(word(&first.status), Some("busy" | "idle" | "waiting"))
    {
        return Err(unreadable("状态"));
    }
    let Some(state @ ("working" | "blocked" | "done" | "stopped")) = word(&first.state) else {
        return Err(unreadable("状态"));
    };
    let down = matches!(state, "stopped" | "done") && first.status == Field::Missing;
    let at = match first.pid {
        Field::Unreadable => return Err(unreadable("进程号")),
        Field::Is(_) if state == "stopped" => {
            return Err(Refusal::new(Code::Locked, "它正在停下，什么都没做"));
        }
        Field::Is(pid) => At::Live(pid),
        Field::Missing if down => At::Down,
        Field::Missing => At::NoProcess,
    };
    Ok((at, Some(first.clone())))
}

fn list(bin: &Path) -> Result<Vec<Session>, Refusal> {
    claude_cli::list(bin, LIST_RUN)
        .map_err(|e| Refusal::new(Code::Locked, format!("{e}，什么都没做")))
}

/// How long one look at where sessions came from may take. It leaves most of
/// the budget, and what is not read by then is in doubt.
const FAMILY_LOOK: Duration = Duration::from_secs(10);

/// Another session with the same conversation behind it, at work right now:
/// both would change the same files. What cannot be read counts as at work,
/// and one that may be such a session is waited for, with no name to give.
fn busy_sibling(job: &Job, list: &[Session]) -> Result<(), Refusal> {
    let until = Instant::now() + FAMILY_LOOK;
    let family_of = |sid: &str| {
        let Lineage {
            ids: mut family,
            sure,
            ..
        } = claude_cli::lineage(sid, until);
        if let Some(row) = job.rows.iter().find(|r| r.session_id == sid) {
            family.extend(row.lineage.iter().cloned());
            family.extend(row.copy_of.iter().cloned());
        }
        family.push(sid.to_owned());
        family.retain(|id| id != UNKNOWN_SOURCE);
        (family, sure)
    };
    let mut mine = None;
    let mut doubt = false;
    for s in list.iter().filter(|s| s.session_id != job.row.session_id) {
        let working = match (&s.status, &s.state, &s.pid) {
            (Field::Unreadable, ..) | (_, Field::Unreadable, _) | (.., Field::Unreadable) => true,
            (Field::Is(status), ..) => status != "idle" && status != "waiting",
            (Field::Missing, Field::Is(state), _) => state == "working",
            (Field::Missing, Field::Missing, pid) => *pid != Field::Missing,
        };
        if !working {
            continue;
        }
        let (mine, sure) = mine.get_or_insert_with(|| family_of(&job.row.session_id));
        let (theirs, theirs_sure) = family_of(&s.session_id);
        if !theirs.iter().any(|id| mine.contains(id)) {
            // A later one may be proven to be a relative.
            doubt |= !*sure || !theirs_sure;
            continue;
        }
        let row = job.rows.iter().find(|r| r.session_id == s.session_id);
        let title = row.map_or("", |r| &r.task);
        return Err(Refusal {
            other: Some(Other {
                task: row.map(|r| r.task_ref).filter(|n| *n > 0),
                session_id: s.session_id.clone(),
                title: title.to_owned(),
            }),
            ..Refusal::new(
                Code::SiblingBusy,
                format!("同一来源的另一个会话正在干活（{title}），两边同时改文件会冲突，没有执行"),
            )
        });
    }
    if doubt {
        let error = "不能确认另一个正在干活的会话是不是同一件事，没有执行。稍后再试";
        return Err(Refusal::new(Code::Locked, error));
    }
    Ok(())
}

fn claude_final(
    s: Option<&Session>,
    leftover: Vec<Leftover>,
    note: Option<String>,
    stopped: bool,
) -> Final {
    let pid = match s.map(|s| &s.pid) {
        Some(Field::Is(pid)) => Some(*pid),
        _ => None,
    };
    let run = match s {
        _ if stopped => RunState::Stopped,
        None => RunState::Unknown,
        Some(s) => match find_session(std::slice::from_ref(s), &s.session_id) {
            Ok((At::Live(_), _)) => match word(&s.status) {
                Some("busy") => RunState::Running,
                Some("waiting") => RunState::Waiting,
                Some("idle") => RunState::Idle,
                _ => RunState::Unknown,
            },
            Ok((At::Down, _)) if word(&s.state) == Some("stopped") => RunState::Stopped,
            Ok((At::Down, _)) => RunState::Exited,
            _ => RunState::Unknown,
        },
    };
    Final {
        run,
        archived: false,
        pid,
        cli_state: s.and_then(|s| word(&s.state)).map(str::to_owned),
        verified_by: VerifiedBy::ClaudeAgents,
        checked_at: now(),
        leftover,
        note,
    }
}

fn plan_claude(job: &Job, ops: &[OpRow]) -> Result<ClaudePlan, Refusal> {
    let sid = job.row.session_id.as_str();
    let bin = crate::roles::claude_bin()
        .ok_or_else(|| Refusal::new(Code::HostDown, "找不到 claude 命令：装好 Claude Code"))?;
    if job.speaks() {
        crate::roles::claude_signed_in(&bin).map_err(|e| Refusal::new(Code::HostDown, e))?;
    }
    let first = list(&bin)?;
    let (at, was) = find_session(&first, sid)?;
    let turn = claude_state::inspect(sid, was.as_ref().and_then(|s| s.id.as_deref()));
    let seen = session_ops(ops, sid);
    let recorded = seen
        .before_stop
        .as_ref()
        .and_then(|b| b.descendants.as_ref());
    let mut plan = ClaudePlan {
        left: recorded.map_or_else(Vec::new, |r| left_running(r, Duration::ZERO)),
        left_known: recorded.is_some(),
        send: None,
        before: None,
        bin,
        at,
        was,
        turn,
        live: false,
    };
    let refuse = |plan: &ClaudePlan, code, error: String| Refusal {
        now: Some(claude_final(
            plan.was.as_ref(),
            plan.left.clone(),
            None,
            false,
        )),
        ..Refusal::new(code, error)
    };
    if job.speaks() {
        match claude_cli::find_transcript(sid) {
            Ok(None) if at == At::Absent => {
                return Err(Refusal::new(
                    Code::NoSuchTask,
                    "这个会话已经不在了：列表里没有，对话记录也没有，没有发送",
                ));
            }
            Ok(_) => {}
            Err(e) => {
                let error = format!("不能确定哪一份是它的对话记录：{e}。什么都没做");
                return Err(refuse(&plan, Code::Locked, error));
            }
        }
        busy_sibling(job, &first)?;
        if job.kind == OpKind::Say {
            plan.live = can_take(&plan, &plan.turn)
                .map_err(|(code, error)| refuse(&plan, code, error.into()))?;
        } else if !plan.left.is_empty() {
            let error = format!("上次停下后还有命令在跑：{}，没有发送", named(&plan.left));
            return Err(refuse(&plan, Code::Leftover, error));
        }
        // After the above: agreeing to old ones coming back is no leave to cut
        // off any that are at work.
        // Typed in, nothing is woken, so nothing old comes back.
        if !plan.live
            && !job.allow_resume
            && claude_state::resumes_agents(&seen, plan.was.as_ref(), &plan.turn)
        {
            let error = "再次续聊会恢复之前的子代理（或者不能确认它们都已结束），可能重复执行命令，需要你确认。什么都没做";
            return Err(refuse(&plan, Code::ResumesAgents, error.into()));
        }
        if plan.turn.transcript_at.is_none() {
            let error = "读不到对话记录，发现不了同时发来的消息，什么都没做";
            return Err(refuse(&plan, Code::Locked, error.into()));
        }
        plan.send = Some(message(job, &plan)?);
    }
    if matches!(at, At::Live(_) | At::NoProcess) && !plan.live {
        plan.before = Some(snapshot(job, &plan)?);
    }
    Ok(plan)
}

/// Whether the session can take a message now, by the rule the window also
/// waits for before it tries a queued one. `Ok(true)`: only by typing it into
/// the running session, as its turn is over but what it started runs on.
fn can_take(plan: &ClaudePlan, turn: &Turn) -> Result<bool, (Code, &'static str)> {
    // Off the list, it has no process.
    let Some(was) = &plan.was else {
        return Ok(false);
    };
    match claude_state::takes(was, turn) {
        Takes::Now => Ok(false),
        Takes::Waiting => Err((
            Code::Waiting,
            "它在 Mac 上等你选择或授权，没有发送。到 Mac 上处理，或者停下改方向",
        )),
        // Typed in, it cuts nothing off, so not knowing what runs is no bar.
        Takes::Background if matches!(plan.at, At::Live(_)) && claude_state::types_in(was, turn) => {
            Ok(true)
        }
        Takes::Background => Err((
            Code::Background,
            "它的后台任务或子代理还没结束（或者不能确认已经结束），没有发送",
        )),
        Takes::Busy if plan.at == At::NoProcess => Err((
            Code::Busy,
            "它的进程不在，上一轮又没有结束（或者不能确认），可能马上自动重启，没有发送。等它恢复，或者先停止",
        )),
        Takes::Busy => Err((
            Code::Busy,
            "它还在干这一轮（或者不能确认已经结束），没有发送",
        )),
    }
}

/// Everything a wake must not change is kept by the session itself, but only
/// when it is given nothing else. One that is off the list kept nothing.
fn message(job: &Job, plan: &ClaudePlan) -> Result<(Vec<String>, String), Refusal> {
    let sid = job.row.session_id.as_str();
    let text = if job.allow_resume {
        stop_first(&plan.turn.agent_ids) + job.text
    } else {
        job.text.to_owned()
    };
    let mut args: Vec<String> = ["--bg", "--resume", sid].map(str::to_owned).into();
    if plan.at == At::Absent {
        // A plain session was started with no agent, so it resumes with none.
        let agent = match role_of(job) {
            Some(crate::roles::PLAIN) => None,
            role => Some(role.and_then(Role::of_id).ok_or_else(|| {
                Refusal::new(
                    Code::Unsupported,
                    "这个会话不在 claude agents 列表里，又不知道它的角色，续聊会改变它的身份，没有发送",
                )
            })?),
        };
        args.extend(
            [
                "--permission-mode",
                "bypassPermissions",
                "--disallowedTools=AskUserQuestion",
            ]
            .map(str::to_owned),
        );
        if let Some(role) = agent {
            args.extend(["--agent".to_owned(), role.agent_name()]);
        }
    }
    // A message is text: `- 列表` or `--add-dir=/` must not parse as a flag.
    args.extend(["--".to_owned(), text.clone()]);
    Ok((args, text))
}

/// The role it was recorded with: a role's id, [`crate::roles::PLAIN`], or
/// anything else an unknown one. A copy was recorded without its role, so its
/// source's is used.
fn role_of<'a>(job: &Job<'a>) -> Option<&'a str> {
    let row = job.row;
    let sources = row.copy_of.iter().chain(row.lineage.iter().rev());
    let known = sources.filter_map(|id| job.rows.iter().find(|r| r.session_id == *id));
    std::iter::once(row)
        .chain(known)
        .map(|r| r.role.as_str())
        .find(|role| !role.is_empty())
}

/// Put in front of a message that may wake old subagents. Naming them keeps
/// the model from looking through other sessions for them.
fn stop_first(agents: &[String]) -> String {
    let safe: Vec<&str> = agents
        .iter()
        .map(String::as_str)
        .filter(|id| {
            let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            (1..=64).contains(&id.len()) && id.chars().all(ok)
        })
        .collect();
    let known = if safe.is_empty() {
        String::new()
    } else {
        format!("（已知的子代理：{}）", safe.join("、"))
    };
    format!(
        "只处理本会话自己启动的子代理和后台任务，不要查看、联系或停止其他会话。{known}先用 TaskStop 逐个停掉本会话恢复的子代理和后台任务；如果 TaskStop 说找不到，它可能还没恢复，再试两次；仍找不到就继续做下面的要求，之后一收到它恢复的通知就马上停掉它。TaskList 返回空不代表已经停下。按下面的要求做：\n"
    )
}

/// The last look before a stop, and the record of what is about to be lost.
fn snapshot(job: &Job, plan: &ClaudePlan) -> Result<StopSnapshot, Refusal> {
    let changed = || Refusal::new(Code::Busy, "它的状态刚刚变了，什么都没做。再试一次");
    let again = list(&plan.bin)?;
    let (at, now) = find_session(&again, &job.row.session_id)?;
    let was = plan.was.as_ref();
    if at != plan.at || now.as_ref().map(|s| &s.id) != was.map(|s| &s.id) {
        return Err(changed());
    }
    if job.speaks() {
        busy_sibling(job, &again)?;
    }
    // One that is to be interrupted anyway may move on; one that is to take a
    // message when idle may not.
    if job.kind == OpKind::Say {
        if now.as_ref() != was {
            return Err(changed());
        }
        let short = was.and_then(|s| s.id.as_deref());
        let turn = claude_state::inspect(&job.row.session_id, short);
        // One that now could only be typed into is not to be stopped.
        if can_take(plan, &turn).map_err(|(code, error)| Refusal::new(code, error))? {
            return Err(changed());
        }
    }
    let (pid, start, below) = match at {
        At::Live(pid) => {
            let start = pid_start_marker(pid).ok_or_else(|| {
                let error = "核实不了它的进程，没法确认它会不会真的退出，什么都没做";
                Refusal::new(Code::Locked, error)
            })?;
            (Some(pid), Some(start), below(&Real, pid))
        }
        _ => (None, None, None),
    };
    if below.is_none()
        && let Some(refusal) = unlisted(job.kind, at, plan.turn.shells)
    {
        return Err(refusal);
    }
    job.in_time()?;
    let turn = &plan.turn;
    Ok(StopSnapshot {
        status: now
            .as_ref()
            .and_then(|s| word(&s.status))
            .map(str::to_owned),
        state: now.as_ref().and_then(|s| word(&s.state)).map(str::to_owned),
        pid,
        start,
        turn_key: turn.turn_key.clone(),
        question_key: turn.question.as_ref().map(|q| q.key.clone()),
        transcript_at: turn.transcript_at,
        descendants: below,
        unfinished_agents: match claude_state::unfinished_agents(now.as_ref(), turn) {
            Known::Yes => Some(true),
            Known::No => Some(false),
            Known::Unsure => None,
        },
        settling: turn.settling.then_some(true),
    })
}

/// What not being able to list a session's commands rules out. Nothing says
/// afterwards which of them are left, so nothing may be sent over them. A
/// stop may go ahead, and its receipt says that it does not know.
fn unlisted(kind: OpKind, at: At, shells: Known) -> Option<Refusal> {
    let why = "查不清它启动了哪些命令，停下后没法核对它们有没有结束，什么都没做。稍后再试";
    match kind {
        // Without a process there are none to list, and a wake leaves what
        // an old one started alone. The receipt says it does not know.
        OpKind::Say if at == At::NoProcess => None,
        OpKind::Say => Some(Refusal::new(Code::Locked, why)),
        OpKind::Redirect if matches!(at, At::Live(_)) || shells != Known::No => {
            Some(Refusal::new(Code::Background, format!("{why}，或者先停止")))
        }
        _ => None,
    }
}

struct HaltError {
    code: Code,
    error: String,
    /// Nothing was asked of the session.
    untouched: bool,
}

impl HaltError {
    fn new(code: Code, error: impl Into<String>) -> Self {
        Self {
            code,
            error: error.into(),
            untouched: false,
        }
    }
}

/// How `claude stop` itself came back.
struct StopRun {
    ok: bool,
    /// Its status and what it said, for a person.
    said: String,
}

/// What the session was found to be once it had been watched.
#[derive(Debug)]
enum After {
    /// `stopped` or `done`, twice the same, with no process.
    Down(Session),
    /// Twice the same with no process too, but in another state.
    Unmoved(Session),
    /// It has a process again, or somebody opened it.
    Back,
    /// Its process was still there after the wait, or had been told nothing.
    Running,
    /// Why that could not be told.
    Unclear(String),
}

/// Whether a session that was told to stop counts as down, so that it may be
/// woken or archived. This is the only place that decides it. The caller
/// wakes it only while its row stays what this returns.
fn judge_stop(stop: &StopRun, after: After) -> Result<Session, HaltError> {
    let said = if stop.ok {
        "claude stop 成功了"
    } else {
        &format!("claude stop 失败（{}）", stop.said)
    };
    let not_down = |why: &str| HaltError::new(Code::StopTimeout, format!("{said}，{why}"));
    Err(match after {
        After::Down(session) if stop.ok => return Ok(session),
        After::Back => HaltError::new(Code::Raced, "停止期间它又开始运行了，不能说它已停下"),
        After::Down(_) => not_down("它现在没有在运行，但不能确认不会自动重启"),
        // Not yet seen on one that ended by itself long ago. Should a stop
        // turn out to leave it like this, with or without an error, this is
        // where it would be let through.
        After::Unmoved(session) => not_down(&format!(
            "但它的状态仍是 {}，没有进程，不能确认它已停下",
            word(&session.state).unwrap_or("未知")
        )),
        After::Running => not_down("但它的进程还没退出"),
        After::Unclear(why) => not_down(&format!("不能确认它已停下：{why}")),
    })
}

fn ask_to_stop(bin: &Path, short: &str) -> Result<StopRun, HaltError> {
    match claude_cli::run(bin, &["stop", short], None, STOP_RUN) {
        Ok(out) => {
            let said = match crate::roles::last_line(&out.stderr) {
                said if said.is_empty() => crate::roles::last_line(&out.stdout),
                said => said,
            };
            let said = if said.is_empty() {
                out.status.to_string()
            } else {
                format!("{}：{said}", out.status)
            };
            let ok = out.status.success();
            Ok(StopRun { ok, said })
        }
        Err(e @ RunError::Spawn(_)) => Err(HaltError {
            untouched: true,
            ..HaltError::new(Code::HostDown, format!("{e}，什么都没做"))
        }),
        Err(e) => {
            let error = format!("{e}，不知道停止有没有生效。先看它现在的状态");
            Err(HaltError::new(Code::Unknown, error))
        }
    }
}

/// Ask again with a daemon to ask, if that is all the first one lacked. Only
/// for a session that waited until it ended, and only if the daemon brings
/// none back: this one could be at work by the second stop, which would cut it
/// off, and others are none of this operation's business. It is looked at
/// before every try all the same.
fn ask_with_daemon(
    bin: &Path,
    sid: &str,
    short: &str,
    mut stop: StopRun,
) -> Result<StopRun, HaltError> {
    // `None` when that could not be told.
    let asleep = || {
        let all = claude_cli::list(bin, LIST_RUN).ok()?;
        Some(matches!(
            find_session(&all, sid),
            Ok((At::NoProcess, Some(s))) if word(&s.state) == Some("blocked")
        ))
    };
    let unreached = !stop.ok && stop.said.contains(claude_cli::NO_DAEMON);
    if !unreached || asleep() != Some(true) {
        return Ok(stop);
    }
    if !claude_cli::nothing_to_bring_back() {
        stop.said += "；后台服务没在运行，启动它可能会让别的会话也重新运行（或者不能确认不会），所以没有启动";
        return Ok(stop);
    }
    if let Err(e) = claude_cli::start_daemon(bin) {
        stop.said += &format!("；启动后台服务也失败了：{e}");
        return Ok(stop);
    }
    let start = Instant::now();
    // On its way up it fails a stop in more than one way.
    while !stop.ok && start.elapsed() < DAEMON_WAIT {
        std::thread::sleep(LIST_POLL);
        match asleep() {
            Some(true) => {}
            Some(false) => break,
            None => continue,
        }
        stop = ask_to_stop(bin, short).map_err(|e| HaltError {
            error: format!(
                "启动了后台服务，再次停止时出错，不能确认它已停下：{}",
                e.error
            ),
            code: Code::Unknown,
            untouched: false,
        })?;
    }
    if !stop.ok {
        stop.said += "；已经试过启动后台服务";
    }
    Ok(stop)
}

/// `claude stop`, which is done well before the process is, and then proof
/// that the session is down. Never a signal. What `root` still starts while
/// it goes is added to `under`.
fn halt(
    bin: &Path,
    sid: &str,
    short: &str,
    root: Option<&ProcessId>,
    under: &mut Vec<ProcessId>,
) -> Result<Session, HaltError> {
    let mut stop = ask_to_stop(bin, short)?;
    if root.is_none() {
        stop = ask_with_daemon(bin, sid, short, stop)?;
    }
    let after = match root {
        // It was told nothing, so its process has no reason to go.
        Some(_) if !stop.ok => After::Running,
        Some(root) if !exits(root, under) => After::Running,
        Some(_) => settle(bin, sid),
        None => watch(bin, sid).unwrap_or_else(|| settle(bin, sid)),
    };
    judge_stop(&stop, after)
}

/// Whether `root` goes in time. What it still starts is added to `under`.
fn exits(root: &ProcessId, under: &mut Vec<ProcessId>) -> bool {
    let start = Instant::now();
    while alive(root) {
        if start.elapsed() >= EXIT_WAIT {
            return false;
        }
        for p in descendants(&Real, root.pid).into_iter().flatten() {
            // Read before it went, or its pid may be somebody else's.
            if !under.contains(&p) && alive(root) {
                under.push(p);
            }
        }
        std::thread::sleep(POLL);
    }
    true
}

/// Keep looking at a session without a process for as long as it takes the
/// daemon to restart one. `None` when nothing came up in that time.
fn watch(bin: &Path, sid: &str) -> Option<After> {
    let start = Instant::now();
    while start.elapsed() < RESTART_WATCH {
        match claude_cli::list(bin, LIST_RUN).map(|all| find_session(&all, sid)) {
            Ok(Ok((At::Down | At::NoProcess, _))) => {}
            Ok(Ok((At::Live(_), _))) => return Some(After::Back),
            Ok(Ok((At::Absent, _))) => return Some(After::Unclear("它从列表里消失了".into())),
            Ok(Err(refusal)) if refusal.code == Code::Interactive => return Some(After::Back),
            Ok(Err(refusal)) => return Some(After::Unclear(refusal.error)),
            Err(e) => return Some(After::Unclear(e)),
        }
        std::thread::sleep(LIST_POLL);
    }
    None
}

/// What the list comes to rest on. It can lag either way for a moment.
fn settle(bin: &Path, sid: &str) -> After {
    let start = Instant::now();
    let mut last: Option<Session> = None;
    loop {
        let found = claude_cli::list(bin, LIST_RUN).map(|all| find_session(&all, sid));
        let (now, so_far) = match found {
            Ok(Ok((At::Live(_), _))) => return After::Back,
            Ok(Err(refusal)) if refusal.code == Code::Interactive => return After::Back,
            Ok(Ok((at, Some(now)))) if last.as_ref() == Some(&now) => {
                if at == At::Down {
                    return After::Down(now);
                }
                (Some(now.clone()), After::Unmoved(now))
            }
            Ok(Ok((_, Some(now)))) => (Some(now), After::Unclear("它的状态一直在变".into())),
            Ok(Ok((_, None))) => (None, After::Unclear("它从列表里消失了".into())),
            Ok(Err(refusal)) => (None, After::Unclear(refusal.error)),
            Err(e) => (None, After::Unclear(e)),
        };
        if start.elapsed() >= SETTLE_WAIT {
            return so_far;
        }
        last = now;
        std::thread::sleep(LIST_POLL);
    }
}

/// The session as it is now, for a receipt. Nothing is decided on it.
fn look(bin: &Path, sid: &str) -> Option<Session> {
    let all = claude_cli::list(bin, LIST_RUN).ok()?;
    all.into_iter().find(|s| s.session_id == sid)
}

fn run_claude(job: &Job, ops: &[OpRow], plan: &ClaudePlan, copies: &mut Vec<String>) -> Receipt {
    if plan.live {
        return type_claude(job, ops, plan);
    }
    let sid = job.row.session_id.as_str();
    let mut left = plan.left.clone();
    let mut left_known = plan.left_known;
    let mut interrupted = false;
    let mut down = plan.was.clone();
    let archived = archived(job.row, ops);
    let with = |mut receipt: Receipt, interrupted: bool, dropped: bool, now: Final| {
        receipt.interrupted = interrupted.then_some(true).or(receipt.interrupted);
        receipt.queue_cancelled = dropped.then_some(true);
        receipt.final_state = Some(Final { archived, ..now });
        receipt
    };
    if let (Some(before), Some(short)) = (
        &plan.before,
        plan.was.as_ref().and_then(|s| s.id.as_deref()),
    ) {
        let root = match (before.pid, before.start) {
            (Some(pid), Some(start)) => Some(ProcessId { pid, start }),
            _ => None,
        };
        let mut below = before.descendants.clone().unwrap_or_default();
        let after = match halt(&plan.bin, sid, short, root.as_ref(), &mut below) {
            Ok(after) => after,
            Err(e) => {
                let error = if job.speaks() {
                    format!("{}。消息没有发送", e.error)
                } else {
                    e.error
                };
                let mut receipt = job.fail(e.code, error);
                if e.untouched {
                    receipt.retry = Some(Retry::NewOp);
                }
                let now = claude_final(look(&plan.bin, sid).as_ref(), Vec::new(), None, false);
                return with(receipt, false, false, now);
            }
        };
        interrupted = cut_off(plan, before, &after, sid);
        left_known = before.descendants.is_some();
        // Without a process, what an earlier stop left is all that is known.
        left = if plan.at == At::NoProcess {
            let earlier = session_ops(ops, sid).before_stop;
            let recorded = earlier.and_then(|b| b.descendants).unwrap_or_default();
            left_running(&recorded, Duration::ZERO)
        } else {
            left_running(&below, LEFTOVER_WAIT)
        };
        down = Some(after);
    }
    let unsure = (!left_known).then_some(NO_RECORD);
    let stopped = |left: &[Leftover], more: Option<&str>| {
        let all = note(&[unsure, more]);
        let mut now = claude_final(down.as_ref(), left.to_vec(), all, plan.before.is_some());
        if plan.at == At::Absent {
            // The list names everything that runs.
            now.run = RunState::Exited;
        }
        now
    };
    let dropped = match drop_queued(job) {
        Ok(dropped) => dropped,
        Err(e) => {
            return with(
                queue_stuck(job, &e),
                interrupted,
                false,
                stopped(&left, None),
            );
        }
    };
    // A session at work can have started one after the record was made, and
    // what that could not tell may be clear now.
    let resumes_now = || {
        let short = plan.was.as_ref().and_then(|s| s.id.as_deref());
        let turn = claude_state::inspect(sid, short);
        let recorded = SessionOps {
            before_stop: plan.before.clone(),
            ..SessionOps::default()
        };
        claude_state::resumes_agents(&recorded, down.as_ref(), &turn)
    };
    let Some((args, text)) = &plan.send else {
        let resumes = match plan.before.as_ref().map(|b| b.unfinished_agents) {
            Some(Some(true)) => Some(MAY_RESUME),
            Some(_) => resumes_now().then_some(MIGHT_RESUME),
            None => {
                let seen = session_ops(ops, sid);
                claude_state::resumes_agents(&seen, plan.was.as_ref(), &plan.turn)
                    .then_some(MIGHT_RESUME)
            }
        };
        let now = stopped(&left, resumes);
        if job.kind == OpKind::Finish && !left.is_empty() {
            let error = format!("会话已停下，但还有命令在跑：{}，没有归档", named(&left));
            return with(job.fail(Code::Leftover, error), interrupted, dropped, now);
        }
        let mut receipt = job.success(interrupted, Final { archived, ..now });
        receipt.queue_cancelled = dropped.then_some(true);
        return receipt;
    };
    let halted = |code, error: String| {
        with(
            job.fail(code, error),
            interrupted,
            dropped,
            stopped(&left, None),
        )
    };
    if plan.before.is_some() && plan.at != At::NoProcess && !left.is_empty() {
        let error = format!("会话已停下，但还有命令在跑：{}，没有发送", named(&left));
        return halted(Code::Leftover, error);
    }
    if job.kind == OpKind::Say && interrupted {
        let error = "停止时打断了刚开始的一轮，没有发送。先看它现在的状态";
        return halted(Code::Raced, error.into());
    }

    // Last thing before it wakes: whoever else got there first has the turn.
    let unsent = |e: &str| {
        let error = format!("{e}，没有发送");
        Receipt {
            retry: Some(Retry::NewOp),
            ..halted(Code::WakeFailed, error)
        }
    };
    let known = match claude_cli::list(&plan.bin, LIST_RUN) {
        Ok(known) => known,
        Err(e) => return unsent(&e),
    };
    match find_session(&known, sid) {
        Ok((at, now)) if now == down && !matches!(at, At::Live(_)) => {}
        Ok(_) | Err(_) => {
            let now = claude_final(look(&plan.bin, sid).as_ref(), left, None, false);
            let error = "发送之前它又有了变化，没有发送。先看它现在的状态";
            return with(job.fail(Code::Raced, error), interrupted, dropped, now);
        }
    }
    if let Err(refusal) = busy_sibling(job, &known) {
        let mut receipt = halted(refusal.code, refusal.error);
        receipt.other = (refusal.code == Code::SiblingBusy).then_some(refusal.other);
        return receipt;
    }
    let since = plan
        .turn
        .transcript_at
        .and_then(|at| claude_state::activity_since(sid, at));
    let moved = match since {
        None => Some("读不到停止期间的对话记录，不能确认有没有新消息"),
        // An interruption that was asked for leaves its own records.
        Some(seen) if job.kind == OpKind::Redirect && !seen.human => None,
        Some(seen) if !seen.any => None,
        Some(_) => Some("期间对话有了新内容"),
    };
    if let Some(why) = moved {
        let error = format!("{why}，没有发送。先看它现在的状态");
        return halted(Code::Raced, error);
    }
    if !job.allow_resume && resumes_now() {
        let error = "停止之前它又派出了子代理（或者不能确认没有），再次续聊会恢复它们，可能重复执行命令，需要你确认。会话已停下，没有发送";
        return halted(Code::ResumesAgents, error.into());
    }

    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let dir = Path::new(&job.row.dir);
    job.sent.set(None);
    let ran = claude_cli::run(&plan.bin, &args, Some(dir), WAKE_RUN);
    if let Err(e @ RunError::Spawn(_)) = &ran {
        job.sent.set(Some(false));
        return unsent(&e.to_string());
    }
    let woke = after_wake(job, plan, &known, text, ran);
    if woke.failed.is_none() {
        job.sent.set(Some(true));
    }
    copies.extend(woke.copies.iter().map(|c| c.session_id.clone()));
    let mut suspects = String::new();
    if !woke.suspects.is_empty() {
        suspects = format!(
            "同时出现了不能证明是这次开出的会话：{}，没有动它们",
            woke.suspects.join("、")
        );
    }
    let suspects = Some(suspects.as_str()).filter(|s| !s.is_empty());
    let still = (!left.is_empty()).then(|| format!("之前的命令还在跑：{}", named(&left)));
    let all = note(&[
        unsure,
        still.as_deref(),
        job.allow_resume.then_some(RESUMING),
        suspects,
    ]);
    let now = claude_final(woke.session.as_ref(), left.clone(), all, false);
    match woke.failed {
        None => {
            let mut receipt = job.success(interrupted, now);
            receipt.queue_cancelled = dropped.then_some(true);
            receipt
        }
        Some((code, error)) => with(job.fail(code, error), interrupted, dropped, now),
    }
}

/// Send a reply by typing it into the running session. Its process and what
/// it left running stay as they are.
fn type_claude(job: &Job, ops: &[OpRow], plan: &ClaudePlan) -> Receipt {
    let sid = job.row.session_id.as_str();
    let archived = archived(job.row, ops);
    let now = |s: Option<&Session>| Final {
        archived,
        ..claude_final(s, Vec::new(), None, false)
    };
    let fail = |code, error: String, s: Option<&Session>| Receipt {
        final_state: Some(now(s)),
        ..job.fail(code, error)
    };
    let unsent = |code, error: String, s: Option<&Session>| Receipt {
        retry: Some(Retry::NewOp),
        ..fail(code, format!("{error}，没有发送"), s)
    };
    let Some(short) = plan.was.as_ref().and_then(|s| s.id.as_deref()) else {
        return unsent(Code::Unknown, "不知道它的短编号".into(), plan.was.as_ref());
    };
    // Last look before typing: the same process, and nobody spoke meanwhile.
    let known = match claude_cli::list(&plan.bin, LIST_RUN) {
        Ok(known) => known,
        Err(e) => return unsent(Code::Unknown, e, plan.was.as_ref()),
    };
    let up = find_session(&known, sid).ok();
    let looked = up.as_ref().and_then(|(_, s)| s.as_ref());
    let from = plan.turn.transcript_at.unwrap_or_default();
    // What it began meanwhile, a turn or a prompt, would take the keys.
    let still = || match claude_state::activity_since(sid, from) {
        None => Err("读不到它的对话记录，不能确认有没有新消息"),
        Some(seen) if seen.human => Err("期间有人给它发了新消息"),
        Some(seen) if seen.main => Err("期间它又开始干活了"),
        Some(_) => Ok(()),
    };
    let fresh = claude_state::inspect(sid, Some(short));
    let moved = match (&up, looked) {
        (Some((at, _)), Some(s)) if *at == plan.at => {
            let takes = claude_state::takes(s, &fresh);
            if takes == Takes::Now || claude_state::types_in(s, &fresh) {
                still().err()
            } else {
                Some("它的状态变了")
            }
        }
        _ => Some("它的进程变了"),
    };
    if let Some(why) = moved {
        return unsent(Code::Raced, format!("{why}。先看它现在的状态"), looked);
    }
    let text = job.text;
    let landed = |typed: &str| claude_state::told_since(sid, from, typed);
    job.sent.set(None);
    let typed = claude_cli::type_into(&plan.bin, short, text, still, landed);
    let after = look(&plan.bin, sid);
    match typed {
        claude_cli::Typed::Landed => {
            job.sent.set(Some(true));
            job.success(false, now(after.as_ref()))
        }
        claude_cli::Typed::Unconfirmed => {
            let error = "打进了正在运行的会话，但没在对话记录里看到这条消息，不能确认送到：先看任务，别重发";
            fail(Code::Unknown, error.into(), after.as_ref())
        }
        claude_cli::Typed::NotSent(why) => {
            job.sent.set(Some(false));
            unsent(Code::WakeFailed, why, after.as_ref())
        }
        claude_cli::Typed::Moved(why) => {
            job.sent.set(Some(false));
            unsent(Code::Raced, format!("{why}。先看它现在的状态"), after.as_ref())
        }
    }
}

/// Whether the stop cut the main session's turn off, and not only what runs
/// beside it. A reply is held back by any activity, which is looked at again
/// before the wake. A blocked session that was idle turns
/// `stopped` too; one that was done does so only if a new turn had begun.
fn cut_off(plan: &ClaudePlan, before: &StopSnapshot, after: &Session, sid: &str) -> bool {
    if word(&after.state) != Some("stopped") {
        return false;
    }
    let moved = || {
        let at = before.transcript_at?;
        Some(claude_state::activity_since(sid, at)?.main)
    };
    match plan.turn.ended {
        Known::Yes => before.state.as_deref() == Some("done") || moved() == Some(true),
        Known::No => true,
        Known::Unsure => before.status.as_deref() != Some("idle"),
    }
}

struct Woke {
    session: Option<Session>,
    /// The ones this very command started.
    copies: Vec<Session>,
    /// New ones of the same conversation that cannot be shown to be its.
    suspects: Vec<String>,
    failed: Option<(Code, String)>,
}

/// `started a copy as <short id>`, with the id if it can be read.
fn copy_notice(said: &str) -> Option<Option<String>> {
    let (_, after) = said.split_once("started a copy")?;
    let id = after.strip_prefix(" as ").map(|rest| {
        rest.chars()
            .take_while(char::is_ascii_hexdigit)
            .collect::<String>()
    });
    Some(id.filter(|id| !id.is_empty()))
}

/// What the wake came to. Success is only this session, under its own id,
/// with a process. A copy has full permissions and nobody watching it, so one
/// that is proven to be this command's is stopped again.
fn after_wake(
    job: &Job,
    plan: &ClaudePlan,
    known: &[Session],
    text: &str,
    ran: Result<claude_cli::Output, RunError>,
) -> Woke {
    let sid = job.row.session_id.as_str();
    let (said, clean, trouble) = match &ran {
        Ok(out) if out.status.success() => (format!("{}\n{}", out.stdout, out.stderr), true, None),
        Ok(out) => (
            format!("{}\n{}", out.stdout, out.stderr),
            false,
            Some((
                Code::WakeFailed,
                match crate::roles::last_line(&out.stderr) {
                    said if said.is_empty() => format!("claude {}", out.status),
                    said => said,
                },
            )),
        ),
        Err(RunError::TimedOut { stdout, stderr }) => (
            format!("{stdout}\n{stderr}"),
            false,
            Some((Code::Unknown, "claude 超时没有返回".to_owned())),
        ),
        Err(e) => (String::new(), false, Some((Code::Unknown, e.to_string()))),
    };
    let printed = claude_cli::bg_short_id(&said);
    let notice = copy_notice(&said);
    let expected = plan.was.as_ref().and_then(|s| s.id.clone());
    let start = Instant::now();
    let came_from = |s: &Session| claude_cli::lineage(&s.session_id, start + CONFIRM_WAIT);
    let ours = |s: &Session| {
        let named = |id: &Option<String>| id.is_some() && *id == s.id;
        s.kind == "background"
            && s.id.is_some()
            && (named(&printed)
                || notice.as_ref().is_some_and(named)
                || came_from(s).source.as_deref() == Some(sid)
                    && claude_state::last_message(&s.session_id)
                        .is_some_and(|last| last.trim() == text.trim()))
    };
    let mut woke = Woke {
        session: None,
        copies: Vec::new(),
        suspects: Vec::new(),
        failed: None,
    };
    let mut confirmed = false;
    // A new session that may be a copy. Nothing proves it is, so it is left
    // alone, and nothing proves that the message went only where it should.
    let mut doubt = false;
    loop {
        if let Ok(list) = claude_cli::list(&plan.bin, LIST_RUN) {
            doubt = false;
            let (copies, rest): (Vec<Session>, Vec<Session>) = list
                .iter()
                .filter(|s| s.session_id != sid)
                .filter(|s| !known.iter().any(|k| k.session_id == s.session_id))
                .cloned()
                .partition(&ours);
            woke.suspects = rest
                .into_iter()
                .filter(|s| {
                    let from = came_from(s);
                    let related = from.ids.iter().any(|id| id == sid);
                    doubt |= !related && !from.sure;
                    related || !from.sure
                })
                .map(|s| s.id.unwrap_or(s.session_id))
                .collect();
            woke.session = list.iter().find(|s| s.session_id == sid).cloned();
            if !copies.is_empty() {
                woke.copies = copies;
                break;
            }
            let up = find_session(&list, sid);
            confirmed = clean
                && notice.is_none()
                && printed.is_some()
                && woke.session.as_ref().is_some_and(|s| s.id == printed)
                && expected
                    .as_ref()
                    .is_none_or(|id| Some(id) == printed.as_ref())
                && matches!(up, Ok((At::Live(_), _)));
            if confirmed && !doubt {
                break;
            }
        }
        if start.elapsed() >= CONFIRM_WAIT {
            break;
        }
        std::thread::sleep(LIST_POLL);
    }

    let check = "先看任务和工作区，别重发";
    if !woke.copies.is_empty() {
        let mut running = Vec::new();
        for copy in &woke.copies {
            if !stop_copy(&plan.bin, copy) {
                running.push(copy.id.clone().unwrap_or_default());
            }
        }
        woke.session = look(&plan.bin, sid);
        woke.failed = Some(if running.is_empty() {
            let error = format!("消息进了新开的副本，已经把副本停掉。它可能改过文件：{check}");
            (Code::CopyStopped, error)
        } else {
            let error = format!(
                "消息进了新开的副本 {}，没能确认它停下，它可能还在改文件：{check}",
                running.join("、")
            );
            (Code::CopyRunning, error)
        });
    } else if !confirmed {
        let another = notice.clone().flatten().or_else(|| {
            let odd = |id: &String| expected.as_ref().is_some_and(|e| e != id);
            printed.clone().filter(odd)
        });
        woke.failed = Some(match (another, notice, trouble) {
            (Some(id), ..) => {
                let error =
                    format!("claude 说开了副本 {id}，但证明不了是哪个会话，没有动它：{check}");
                (Code::CopyRunning, error)
            }
            (None, Some(_), _) => {
                let error = format!("claude 说开了副本，但找不到是哪个，没有动任何会话：{check}");
                (Code::CopyRunning, error)
            }
            (None, None, Some((code, why))) => {
                let error = format!("续聊失败：{why}。不能确认消息有没有送到，{check}");
                (code, error)
            }
            (None, None, None) => {
                let error = format!("claude 说已经续上，但没有看到它的进程，不能确认：{check}");
                (Code::Unknown, error)
            }
        });
    } else if doubt {
        let error = format!("claude 说已经续上，但不能确认新出现的会话是不是副本：{check}");
        woke.failed = Some((Code::Unknown, error));
    }
    woke
}

fn stop_copy(bin: &Path, copy: &Session) -> bool {
    let Some(short) = copy.id.as_deref() else {
        return false;
    };
    let root = match copy.pid {
        Field::Is(pid) => match pid_start_marker(pid) {
            Some(start) => Some(ProcessId { pid, start }),
            // Gone already, or not to be told apart. The watch covers both.
            None => None,
        },
        _ => None,
    };
    halt(bin, &copy.session_id, short, root.as_ref(), &mut Vec::new()).is_ok()
}

// ── Cursor ───────────────────────────────────────────────────────────────

struct CursorPlan {
    /// What a message needs to start the next run.
    bin: Option<PathBuf>,
    /// The run to stop.
    run: Option<OpRun>,
    before: Option<StopSnapshot>,
    left: Vec<Leftover>,
}

/// Whether `command` is cursor-agent running the session `sid`. Our options
/// come before the message, so a message cannot pass for one.
fn runs_session(command: &str, sid: &str) -> bool {
    let Some((head, rest)) = [" --new-session-id ", " --resume "]
        .iter()
        .filter_map(|flag| command.split_once(flag))
        .min_by_key(|(head, _)| head.len())
    else {
        return false;
    };
    let names = rest
        .strip_prefix(sid)
        .is_some_and(|after| after.is_empty() || after.starts_with(' '));
    // Its launcher keeps its own path as the first word for the program it
    // turns into. Until then it is a script some shell runs.
    let file = |word: Option<&str>| word.and_then(|w| w.rsplit('/').next()).map(str::to_owned);
    let mut words = head.split(' ');
    let first = file(words.next());
    let shell = matches!(first.as_deref(), Some("sh" | "bash" | "zsh" | "dash"));
    let program = if shell { file(words.next()) } else { first };
    names && program.as_deref() == Some("cursor-agent")
}

/// All four must hold before any signal: the pid is the process that was
/// started, it leads its own group, it is cursor-agent, and it runs `sid`.
fn cursor_identity(sys: &dyn System, run: &OpRun, sid: &str) -> Result<(), &'static str> {
    let started = || run.pid > 1 && sys.start(run.pid) == Some(run.start);
    let reused = "启动时间对不上，这个进程号可能已经是别的程序";
    if !started() {
        return Err(reused);
    }
    let all = sys.processes(true).map_err(|_| "查不到系统进程")?;
    let Some(p) = all.iter().find(|p| p.pid == run.pid && !p.zombie) else {
        return Err("查不到这个进程");
    };
    if p.group != run.pid {
        return Err("进程组对不上");
    }
    if !runs_session(&p.command, sid) {
        return Err("程序或会话 id 对不上");
    }
    // On either side of the list, so the list is about this process.
    if started() { Ok(()) } else { Err(reused) }
}

/// Whether the recorded process is proven to be gone: its number is free, or
/// another process's, which started at another time. Its group is gone then
/// too, as its number is not given away while anything is in it.
fn is_over(sys: &dyn System, run: &OpRun) -> bool {
    !sys.exists(run.pid) || sys.start(run.pid).is_some_and(|start| start != run.start)
}

/// How one run of cursor-agent ended, from its own output. The window and the
/// commands both go by this.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CursorEnd {
    /// Its last `result` line: whether it failed, and what it said.
    pub(crate) result: Option<(bool, String)>,
    /// The last line that is no event, which is where an error is.
    pub(crate) stray: String,
}

impl CursorEnd {
    /// Take in the whole lines `bytes` starts with, and how many bytes they
    /// are. The rest counts as a line only once the process has `exited`:
    /// before that, more of it may come.
    pub(crate) fn read(&mut self, bytes: &[u8], exited: bool) -> usize {
        let end = match bytes.iter().rposition(|b| *b == b'\n') {
            _ if exited => bytes.len(),
            Some(end) => end + 1,
            None => 0,
        };
        for line in bytes[..end].split(|b| *b == b'\n') {
            if line.trim_ascii().is_empty() {
                continue;
            }
            match serde_json::from_slice::<Value>(line) {
                Ok(v) if v["type"] == "result" => {
                    let said = v["result"].as_str().unwrap_or_default().to_owned();
                    // Anything but a plain "no error" is not a success.
                    self.result = Some((v["is_error"] != false, said));
                }
                Ok(v) if v.is_object() => {}
                _ => {
                    let line = crate::text::one_line(&String::from_utf8_lossy(line));
                    self.stray = line.chars().take(300).collect();
                }
            }
        }
        end
    }
}

fn cursor_log(sid: &str, from: u64) -> std::io::Result<Vec<u8>> {
    let mut log = std::fs::File::open(crate::store::cursor_log_path(sid))?;
    std::io::Seek::seek(&mut log, std::io::SeekFrom::Start(from))?;
    let mut text = Vec::new();
    std::io::Read::read_to_end(&mut log, &mut text)?;
    Ok(text)
}

/// What `run` answered, once it has.
fn cursor_result(sid: &str, run: &OpRun) -> Option<String> {
    // Looked at first: its last line can come right before it exits.
    let exited = !alive(&ProcessId {
        pid: run.pid,
        start: run.start,
    });
    let mut end = CursorEnd::default();
    end.read(&cursor_log(sid, run.log_from).ok()?, exited);
    end.result.map(|(_, said)| said)
}

fn cursor_final(
    run: RunState,
    pid: Option<i32>,
    leftover: Vec<Leftover>,
    note: Option<String>,
) -> Final {
    Final {
        run,
        archived: false,
        pid,
        cli_state: None,
        verified_by: VerifiedBy::Process,
        checked_at: now(),
        leftover,
        note,
    }
}

fn plan_cursor(job: &Job, ops: &[OpRow]) -> Result<CursorPlan, Refusal> {
    let sid = job.row.session_id.as_str();
    if !is_uuid(sid) {
        let error = "会话 id 不是 Cursor 的格式，没有执行";
        return Err(Refusal::new(Code::BadRequest, error));
    }
    let bin = crate::cursor::bin();
    if job.speaks() && bin.is_none() {
        let error = "找不到 cursor-agent 命令：先装好 Cursor CLI";
        return Err(Refusal::new(Code::HostDown, error));
    }
    let all =
        processes(true).map_err(|e| Refusal::new(Code::Locked, format!("{e}，什么都没做")))?;
    let seen = session_ops(ops, sid);
    let recorded = seen
        .before_stop
        .as_ref()
        .and_then(|b| b.descendants.as_ref());
    let left = recorded.map_or_else(Vec::new, |r| left_running(r, Duration::ZERO));
    let running: Vec<&Process> = all
        .iter()
        .filter(|p| !p.zombie && runs_session(&p.command, sid))
        .collect();
    let mut plan = CursorPlan {
        bin,
        run: None,
        before: None,
        left,
    };
    let identity = |why: &str| {
        let error = format!("核实不了 Cursor 的进程（{why}），没有发任何信号");
        Refusal::new(Code::Identity, error)
    };
    let last = seen.last_run.as_ref();
    let held = last.filter(|run| {
        alive(&ProcessId {
            pid: run.pid,
            start: run.start,
        })
    });
    if job.kind == OpKind::Say {
        if let Some(p) = running.first() {
            return Err(Refusal {
                now: Some(cursor_final(
                    RunState::Running,
                    Some(p.pid),
                    Vec::new(),
                    None,
                )),
                ..Refusal::new(Code::Busy, "它还在干这一轮，没有发送")
            });
        }
        if let Some(run) = held {
            cursor_identity(&Real, run, sid).map_err(identity)?;
            return Err(Refusal::new(Code::Busy, "它还在干这一轮，没有发送"));
        }
    } else if let Some(run) = held {
        cursor_identity(&Real, run, sid).map_err(identity)?;
        if running.iter().any(|p| p.group != run.pid) {
            return Err(identity("同一个会话还有别的进程在跑"));
        }
        job.in_time()?;
        plan.before = Some(StopSnapshot {
            pid: Some(run.pid),
            start: Some(run.start),
            turn_key: asked_now(job.row, ops).0,
            descendants: below(&Real, run.pid),
            // A resumed run has only what is in its conversation.
            unfinished_agents: Some(false),
            ..StopSnapshot::default()
        });
        plan.run = Some(run.clone());
    } else if !running.is_empty() && last.is_none() {
        let error = "这次运行没有进程记录，远程停不了：到 Mac 上停掉它。没有发任何信号";
        return Err(Refusal::new(Code::Unsupported, error));
    } else if !running.is_empty() {
        return Err(identity("在跑的不是记录里的那个进程"));
    } else if last.is_some_and(|run| !is_over(&Real, run)) {
        return Err(identity("不能确认记录里的进程已经结束"));
    }
    if job.speaks() && !plan.left.is_empty() {
        let (code, left) = (
            match job.kind {
                OpKind::Say => Code::Background,
                _ => Code::Leftover,
            },
            named(&plan.left),
        );
        return Err(Refusal {
            now: Some(cursor_final(
                RunState::Exited,
                None,
                plan.left.clone(),
                None,
            )),
            ..Refusal::new(code, format!("上次停下后还有命令在跑：{left}，没有发送"))
        });
    }
    Ok(plan)
}

/// Stop `run` and what it started, which is added to `under`. `Ok` says if
/// that is sure to be all of it: the run itself is stopped either way. `Err`
/// says why it is not known to have stopped.
///
/// Every signal has its own check right before it: all four things for the
/// run and its group, the pid and the start for anything it started. Between
/// that check and the signal a few microseconds remain in which the process
/// can end and its number be given away, and macOS gives a start only to the
/// second, so a number reused within one looks the same. Nothing on macOS
/// closes either gap, but numbers come round again only after tens of
/// thousands of others.
fn stop_cursor(
    sys: &dyn System,
    sid: &str,
    run: &OpRun,
    under: &mut Vec<ProcessId>,
) -> Result<bool, HaltError> {
    let root = ProcessId {
        pid: run.pid,
        start: run.start,
    };
    if !alive_on(sys, &root) {
        return Ok(true);
    }
    let look = |under: &mut Vec<ProcessId>| {
        let found = below(sys, run.pid);
        let all = found.is_some();
        for p in found.into_iter().flatten() {
            if !under.contains(&p) {
                under.push(p);
            }
        }
        all
    };
    // Below the run only while this is the run.
    let untouched = |why: &str| HaltError {
        untouched: true,
        ..HaltError::new(
            Code::Identity,
            format!("核实不了 Cursor 的进程（{why}），没有发任何信号"),
        )
    };
    cursor_identity(sys, run, sid).map_err(untouched)?;
    let mut all = look(under);
    let groups = sys.processes(false).unwrap_or_default();
    cursor_identity(sys, run, sid).map_err(untouched)?;
    sys.signal(Target::Group(run.pid), false);
    let signal = |one: &ProcessId, kill| {
        if one.pid > 1 && sys.start(one.pid) == Some(one.start) {
            sys.signal(Target::One(one.pid), kill);
        }
    };
    let grouped = |p: &ProcessId| groups.iter().any(|q| q.pid == p.pid && q.group == run.pid);
    for p in under.iter().filter(|p| !grouped(p)) {
        signal(p, false);
    }
    let wait = |under: &[ProcessId]| {
        for _ in 0..KILL_WAIT.as_millis() / POLL.as_millis() {
            if !alive_on(sys, &root) && !under.iter().any(|p| alive_on(sys, p)) {
                return true;
            }
            sys.pause();
        }
        false
    };
    if !wait(under) {
        if cursor_identity(sys, run, sid).is_ok() {
            all &= look(under);
            if cursor_identity(sys, run, sid).is_ok() {
                sys.signal(Target::One(run.pid), true);
            }
        }
        for p in under.iter() {
            signal(p, true);
        }
        wait(under);
    }
    if alive_on(sys, &root) {
        let error = "已经要求停止，但它的进程还在";
        return Err(HaltError::new(Code::StillRunning, error));
    }
    // A group's number is not reused while anything is in it. These are only
    // listed: nothing is sent to them.
    let rest = sys
        .processes(false)
        .map_err(|e| HaltError::new(Code::StillRunning, format!("{e}，不能确认已经停下")))?;
    let leader = rest.iter().any(|p| p.pid == run.pid && !p.zombie);
    let members = rest.iter().filter(|p| p.group == run.pid && !p.zombie);
    for p in members.filter(|_| !leader) {
        match sys.start(p.pid) {
            Some(start) if !under.iter().any(|b| b.pid == p.pid) => {
                under.push(ProcessId { pid: p.pid, start });
            }
            _ => {}
        }
    }
    Ok(all)
}

fn run_cursor(job: &Job, ops: &[OpRow], plan: &CursorPlan, begun: &mut Begun) -> Receipt {
    let sid = job.row.session_id.as_str();
    let archived = archived(job.row, ops);
    let mut left = plan.left.clone();
    let mut unsure = None;
    let mut interrupted = false;
    if let Some(run) = &plan.run {
        let recorded = plan.before.as_ref().and_then(|b| b.descendants.clone());
        let recorded_all = recorded.is_some();
        let mut under = recorded.unwrap_or_default();
        let done = cursor_result(sid, run).is_some();
        let stopped = stop_cursor(&Real, sid, run, &mut under);
        left = left_running(&under, LEFTOVER_WAIT);
        let all = recorded_all && matches!(stopped, Ok(true));
        unsure = (!all).then_some(NO_RECORD);
        if let Err(e) = stopped {
            let mut receipt = job.fail(e.code, e.error);
            if e.untouched && job.speaks() {
                receipt.retry = Some(Retry::NewOp);
            }
            let root = ProcessId {
                pid: run.pid,
                start: run.start,
            };
            let state = if alive(&root) {
                RunState::Running
            } else {
                RunState::Unknown
            };
            let now = cursor_final(state, Some(run.pid), left, note(&[unsure]));
            receipt.final_state = Some(Final { archived, ..now });
            return receipt;
        }
        interrupted = !done;
        if !left.is_empty() {
            let error = format!("还有它启动的命令没停下：{}", named(&left));
            let mut receipt = job.fail(Code::StillRunning, error);
            let now = cursor_final(RunState::Unknown, None, left, note(&[unsure]));
            receipt.interrupted = interrupted.then_some(true);
            receipt.final_state = Some(Final { archived, ..now });
            return receipt;
        }
    }
    let state = if plan.run.is_some() {
        RunState::Stopped
    } else {
        RunState::Exited
    };
    let down = Final {
        archived,
        ..cursor_final(state, None, left, note(&[unsure]))
    };
    let dropped = match drop_queued(job) {
        Ok(dropped) => dropped,
        Err(e) => {
            let mut receipt = queue_stuck(job, &e);
            receipt.final_state = Some(down);
            return receipt;
        }
    };
    if job.kind == OpKind::Finish && !down.leftover.is_empty() {
        let error = format!("还有命令在跑：{}，没有归档", named(&down.leftover));
        let mut receipt = job.fail(Code::Leftover, error);
        receipt.queue_cancelled = dropped.then_some(true);
        receipt.final_state = Some(down);
        return receipt;
    }
    let mut receipt = match &plan.bin {
        Some(bin) if job.speaks() => match send_cursor(job, bin, begun) {
            Ok((run, pid)) => job.success(
                interrupted,
                cursor_final(run, pid, Vec::new(), note(&[unsure])),
            ),
            Err((code, error, retry)) => {
                let mut receipt = job.fail(code, error);
                receipt.retry = Some(retry.unwrap_or(code.retry()));
                receipt.final_state = Some(if code == Code::Unknown {
                    unlooked(job, ops)
                } else {
                    down
                });
                receipt
            }
        },
        _ => job.success(interrupted, down),
    };
    receipt.interrupted = interrupted.then_some(true).or(receipt.interrupted);
    receipt.queue_cancelled = dropped.then_some(true);
    receipt
}

fn cursor_args(sid: &str, text: &str) -> Vec<String> {
    let mut args: Vec<String> = ["--print", "--trust", "--force", "--output-format"]
        .map(str::to_owned)
        .into();
    args.extend(["stream-json", "--resume", sid, "--", text].map(str::to_owned));
    args
}

/// Start the next run, on record before it is waited on: without that nobody
/// could stop it.
#[cfg(unix)]
fn send_cursor(
    job: &Job,
    bin: &Path,
    begun: &mut Begun,
) -> Result<(RunState, Option<i32>), (Code, String, Option<Retry>)> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    let sid = job.row.session_id.as_str();
    let unsent = |what: &str, e: std::io::Error| {
        let error = format!("{what}失败，没有发送：{e}");
        (Code::WakeFailed, error, Some(Retry::NewOp))
    };
    // Appended: the runs before it stay for whoever reads what they said.
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(crate::store::cursor_log_path(sid))
        .map_err(|e| unsent("打开日志", e))?;
    let log_from = log.metadata().map_err(|e| unsent("读日志", e))?.len();
    let out = log.try_clone().map_err(|e| unsent("打开日志", e))?;
    job.sent.set(None);
    let mut child = std::process::Command::new(bin)
        .env_remove(TOLD)
        .args(cursor_args(sid, job.text))
        .current_dir(&job.row.dir)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| {
            job.sent.set(Some(false));
            unsent("启动 cursor-agent ", e)
        })?;
    record_cursor(&mut child, sid, log_from, begun).map_err(|e| (Code::Unknown, e, None))?;
    let pid = i32::try_from(child.id()).ok();
    // A turn runs for minutes; only a quick non-zero exit is a failure here.
    match crate::roles::wait_up_to(&mut child, Duration::from_secs(5)) {
        Ok(None) => {
            job.sent.set(Some(true));
            Ok((RunState::Running, pid))
        }
        Ok(Some(status)) if status.success() => {
            job.sent.set(Some(true));
            Ok((RunState::Exited, None))
        }
        Ok(Some(status)) => {
            // Only this run's lines: the last one before it is an old result.
            let said = cursor_log(sid, log_from).unwrap_or_default();
            let why = match crate::roles::last_line(&String::from_utf8_lossy(&said)) {
                line if line.is_empty() => status.to_string(),
                line => line,
            };
            let error = format!("cursor-agent 续聊失败：{why}。不能确认消息有没有送到，别重发");
            Err((Code::WakeFailed, error, None))
        }
        Err(e) => {
            let error = format!("cursor-agent 已启动，但查不到它的状态：{e}，别重发");
            Err((Code::Unknown, error, None))
        }
    }
}

#[cfg(not(unix))]
fn send_cursor(
    _: &Job,
    _: &Path,
    _: &mut Begun,
) -> Result<(RunState, Option<i32>), (Code, String, Option<Retry>)> {
    let error = "cursor 续聊只支持 macOS / Linux，没有发送".to_owned();
    Err((Code::Unsupported, error, None))
}

/// Write down which process runs `sid`. If that fails it is stopped again:
/// unlike any other process here, it is this one's own child.
#[cfg(unix)]
pub(crate) fn record_cursor(
    child: &mut std::process::Child,
    sid: &str,
    log_from: u64,
    begun: &mut Begun,
) -> Result<(), String> {
    let pid = i32::try_from(child.id()).map_err(|e| e.to_string())?;
    let recorded = match pid_start_marker(pid) {
        Some(start) => begun
            .spawned(
                sid,
                OpRun {
                    pid,
                    start,
                    log_from,
                },
            )
            .map_err(|e| e.to_string()),
        // Over already, so there is nothing to stop.
        None if matches!(child.try_wait(), Ok(Some(_))) => return Ok(()),
        None => Err("读不到它的启动时间".to_owned()),
    };
    let Err(e) = recorded else {
        return Ok(());
    };
    // This process's own child, made leader of its group as it started. Not
    // waited for yet, so neither number can be anyone else's.
    if matches!(child.try_wait(), Ok(None)) {
        Real.signal(Target::Group(pid), true);
    }
    let gone = matches!(
        crate::roles::wait_up_to(child, Duration::from_secs(5)),
        Ok(Some(_))
    );
    Err(if gone {
        format!("cursor-agent 启动了，但进程记不下来（{e}），已经停掉它。它可能执行过一点，别重发")
    } else {
        format!("cursor-agent 启动了，但进程记不下来（{e}），也没能停掉它，别重发")
    })
}

// ── DSH ──────────────────────────────────────────────────────────────────

struct DshPlan {
    before: Option<StopSnapshot>,
}

fn dsh(job: &Job, op: ControlOp) -> Result<ControlResult, ControlError> {
    let says = matches!(op, ControlOp::Say | ControlOp::Redirect);
    crate::dsh_bridge::control(
        ControlRequest {
            id: job.op_id.to_owned(),
            op,
            session_id: job.row.session_id.clone(),
            text: says.then(|| job.text.to_owned()),
        },
        DSH_WAIT,
    )
}

/// How many of what is running, or `None` when the Host cannot say. A
/// schedule only starts a turn some time later.
fn dsh_activity(result: &ControlResult) -> Option<Vec<String>> {
    let all = result.activity.as_ref()?;
    let running = all.iter().filter(|a| a["kind"] != "schedule");
    Some(
        running
            .map(|a| {
                let kind = match a["kind"].as_str() {
                    Some("job") => "后台任务",
                    Some("subagent") => "子代理",
                    _ => "其他活动",
                };
                format!("{kind} {} 个", a["count"].as_u64().unwrap_or(1))
            })
            .collect(),
    )
}

fn dsh_final(result: &ControlResult, stopped: bool) -> Final {
    let run = match result.running {
        Some(true) if result.pending_input.is_empty() => RunState::Running,
        Some(_) if result.active == Some(true) && !result.pending_input.is_empty() => {
            RunState::Waiting
        }
        Some(true) => RunState::Running,
        Some(false) if stopped => RunState::Stopped,
        Some(false) => RunState::Idle,
        None => RunState::Unknown,
    };
    let running = dsh_activity(result);
    let activity = match &running {
        None => Some("查不到后台任务和子代理，不能确认都停了".to_owned()),
        Some(some) if !some.is_empty() => Some(format!("还在运行：{}", some.join("、"))),
        Some(_) => None,
    };
    Final {
        run,
        archived: false,
        pid: None,
        cli_state: None,
        verified_by: VerifiedBy::DshHost,
        checked_at: now(),
        leftover: Vec::new(),
        note: activity,
    }
}

/// A Host looks for itself when it acts. This look comes first because a
/// message can only be queued while nothing has been begun.
fn plan_dsh(job: &Job, ops: &[OpRow]) -> Result<DshPlan, Refusal> {
    match dsh_used(job).try_exists() {
        Ok(false) => {}
        Ok(true) => {
            job.sent.set(None);
            return Err(Refusal::new(Code::Unknown, DSH_USED));
        }
        Err(e) => {
            let error = format!("查不到这个操作 id 有没有用过，什么都没做：{e}");
            return Err(Refusal::new(Code::Locked, error));
        }
    }
    let old = |r: &&OpRow| r.op_id == job.op_id && r.at.saturating_add(DSH_KEEP) <= now();
    if ops.iter().any(|r| old(&r)) {
        let error = "没有送到：这条消息已经排队超过 30 天，不再发给 DSH。看过再决定要不要重发";
        return Err(Refusal::new(Code::Stale, error));
    }
    let state = dsh(job, ControlOp::State).map_err(|e| Refusal {
        now: e.result.as_ref().map(|r| dsh_final(r, false)),
        // Nothing has been asked of it yet, whatever became of the question.
        ..Refusal::new(
            match e.code {
                Code::Unknown => Code::Locked,
                code => code,
            },
            e.error,
        )
    })?;
    let loaded = state.active == Some(true);
    if loaded && job.kind == OpKind::Say {
        let busy = match &state {
            s if !s.pending_input.is_empty() => Some((Code::Waiting, "它在 DSH 里等你回答")),
            s if s.running == Some(true) => Some((Code::Busy, "它还在干这一轮")),
            s if s.queue_remaining.is_some_and(|n| n > 0) => {
                Some((Code::QueuePending, "DSH 里还有排队的消息"))
            }
            s => match dsh_activity(s) {
                Some(running) if running.is_empty() => None,
                Some(_) => Some((Code::Background, "它的后台任务或子代理还没结束")),
                None => Some((Code::Background, "查不到它有没有后台任务或子代理")),
            },
        };
        if let Some((code, why)) = busy {
            return Err(Refusal {
                now: Some(dsh_final(&state, false)),
                ..Refusal::new(code, format!("{why}，没有发送"))
            });
        }
    }
    job.in_time()?;
    let idle = loaded && state.running == Some(false) && state.queue_remaining == Some(0);
    let stops = job.kind != OpKind::Say && !idle;
    Ok(DshPlan {
        before: stops.then(|| StopSnapshot {
            turn_key: asked_now(job.row, ops).0,
            // The Host starts nothing again when it takes a message.
            unfinished_agents: Some(false),
            descendants: None,
            ..StopSnapshot::default()
        }),
    })
}

/// How long DSH's side remembers a claimed request.
const DSH_KEEP: u64 = 30 * 24 * 60 * 60;

/// Says that `op_id` has been used with a Host. Never removed: both the
/// Host's claim and the journal's record of an ended operation go after 30
/// days, and the same id would then be carried out a second time.
fn dsh_used(job: &Job) -> PathBuf {
    let dir = job.store.ledger_path().with_file_name("dsh-used");
    dir.join(job.op_id)
}

/// On disk before the Host is asked. An error when it was there already.
fn use_for_dsh(job: &Job) -> std::io::Result<()> {
    let path = dsh_used(job);
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut make = std::fs::DirBuilder::new();
    make.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&path)?.sync_all()?;
    #[cfg(unix)]
    for dir in [Some(dir), dir.parent()].into_iter().flatten() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

const DSH_USED: &str = "这个操作 id 以前已经发给过 DSH，记录已过期，结果未知，没有再次执行。先看会话现在的状态，别重发";

fn run_dsh(job: &Job, ops: &[OpRow]) -> Receipt {
    let archived = archived(job.row, ops);
    if let Err(e) = use_for_dsh(job) {
        return if e.kind() == std::io::ErrorKind::AlreadyExists {
            job.sent.set(None);
            job.fail(Code::Unknown, DSH_USED)
        } else {
            let error = format!("记不下这次 DSH 操作，什么都没做：{e}");
            job.fail(Code::Locked, error)
        };
    }
    let op = match job.kind {
        OpKind::Say => ControlOp::Say,
        OpKind::Redirect => ControlOp::Redirect,
        _ => ControlOp::Stop,
    };
    job.sent.set(None);
    let answer = dsh(job, op);
    // The one place where a code can say it: the Host gives any other than
    // `unknown` only when it did not call `prompt`.
    job.sent.set(match &answer {
        Ok(result) => result.accepted.then_some(true),
        Err(e) if e.code == Code::Unknown => None,
        Err(_) => Some(false),
    });
    match answer {
        Ok(result) => {
            let stopped = op == ControlOp::Stop;
            let interrupted = result.interrupted == Some(true);
            let now = Final {
                archived,
                ..dsh_final(&result, stopped)
            };
            let dropped = match drop_queued(job) {
                Ok(dropped) => dropped,
                Err(e) if stopped => {
                    return Receipt {
                        final_state: Some(now),
                        ..queue_stuck(job, &e)
                    };
                }
                Err(e) => {
                    eprintln!("agent-office: 取消排队的消息失败：{e}");
                    false
                }
            };
            let running = dsh_activity(&result).is_some_and(|all| !all.is_empty());
            let mut receipt = if job.kind == OpKind::Finish && running {
                let error = "会话已停下，但后台还有任务在跑，没有归档";
                let mut receipt = job.fail(Code::Leftover, error);
                receipt.interrupted = interrupted.then_some(true);
                receipt.final_state = Some(now);
                receipt
            } else {
                job.success(interrupted, now)
            };
            receipt.queue_cancelled = dropped.then_some(true);
            receipt
        }
        Err(e) => {
            let mut receipt = job.fail(e.code, e.error);
            let unsent = matches!(
                e.code,
                Code::StopTimeout | Code::Raced | Code::Leftover | Code::WakeFailed
            );
            if unsent && job.speaks() {
                receipt.retry = Some(Retry::NewOp);
            }
            // That a turn was cut off does not say the session stopped. The
            // code has to allow it, and the Host has to have seen it.
            let result = e.result.as_ref();
            let cancelled = result.and_then(|r| r.interrupted);
            let stopped = cancelled.is_some()
                && result.is_some_and(|r| r.running == Some(false))
                && !matches!(e.code, Code::StopTimeout | Code::Unknown | Code::Raced);
            receipt.interrupted = cancelled;
            receipt.final_state = result.map(|r| {
                let mut now = dsh_final(r, stopped);
                let open = matches!(e.code, Code::StopTimeout | Code::Unknown);
                if open && now.run == RunState::Idle {
                    now.run = RunState::Unknown;
                }
                Final { archived, ..now }
            });
            if stopped {
                match drop_queued(job) {
                    Ok(dropped) => receipt.queue_cancelled = dropped.then_some(true),
                    Err(why) => {
                        return Receipt {
                            interrupted: receipt.interrupted,
                            final_state: receipt.final_state,
                            ..queue_stuck(job, &why)
                        };
                    }
                }
            }
            receipt
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waking old subagents repeats their commands, so it takes this one flag
    /// as an option. In the message it is only text, and dropping it on the
    /// way would refuse what the owner has just agreed to.
    #[test]
    fn allowing_agents_to_resume_is_an_option_and_never_part_of_the_message() {
        let allowed = |kind, args: &[&str]| parse_request(kind, args).unwrap().allow_resume;
        for kind in [OpKind::Say, OpKind::Redirect] {
            assert!(allowed(
                kind,
                &["--task", "17", "--allow-resume", "--", "x"]
            ));
            assert!(!allowed(kind, &["--task", "17", "--", "--allow-resume"]));
        }
    }

    /// Processes that change at a given step, which real ones cannot be made
    /// to do, and every signal that was sent.
    struct Fake {
        /// Pid, parent, group, start, command line.
        now: std::cell::RefCell<Vec<(i32, i32, i32, u64, String)>>,
        /// What to change when the list has been read this many times, or
        /// this many pauses have passed.
        lists: std::cell::Cell<u32>,
        pauses: std::cell::Cell<u32>,
        starts: std::cell::Cell<u32>,
        at_start: Option<(u32, fn(&Fake))>,
        at_list: Option<(u32, fn(&Fake))>,
        at_pause: Option<(u32, fn(&Fake))>,
        /// Whether every look finds another start for 102.
        unsettled: bool,
        /// Whether this one ends when asked to.
        obeys: fn(i32) -> bool,
        sent: std::cell::RefCell<Vec<(Target, bool)>>,
        /// Signals that reached a process that had only been given the number.
        hurt: std::cell::Cell<u32>,
        /// Linux still has the start of a zombie. macOS does not.
        linux: bool,
    }

    /// The start of any process that took over a number.
    const STRANGER: u64 = 999;

    /// The command line of one that has ended and is not yet collected.
    const ZOMBIE: &str = "<defunct>";

    impl Fake {
        fn end(&self, pid: i32, parent: i32) {
            for p in self.now.borrow_mut().iter_mut().filter(|p| p.0 == pid) {
                (p.1, p.4) = (parent, ZOMBIE.into());
            }
        }

        /// Another process has this number now.
        fn reuse(&self, pid: i32) {
            for p in self.now.borrow_mut().iter_mut().filter(|p| p.0 == pid) {
                *p = (pid, 1, pid, STRANGER, "/usr/bin/somebody-else".into());
            }
        }
    }

    impl System for Fake {
        fn processes(&self, _: bool) -> Result<Vec<Process>, String> {
            let rows = self.now.borrow();
            let all = rows.iter().map(|(pid, parent, group, _, command)| Process {
                pid: *pid,
                parent: *parent,
                group: *group,
                zombie: command == ZOMBIE,
                command: command.clone(),
            });
            let all = all.collect();
            drop(rows);
            self.lists.set(self.lists.get() + 1);
            if self.unsettled {
                let mut rows = self.now.borrow_mut();
                for p in rows.iter_mut().filter(|p| p.0 == 102) {
                    p.3 += 1;
                }
            }
            // After it was read: what it says is old from here on.
            if let Some((n, change)) = self.at_list
                && n == self.lists.get()
            {
                change(self);
            }
            Ok(all)
        }

        fn start(&self, pid: i32) -> Option<u64> {
            self.starts.set(self.starts.get() + 1);
            if let Some((n, change)) = self.at_start
                && n == self.starts.get()
            {
                change(self);
            }
            let rows = self.now.borrow();
            rows.iter()
                .find(|p| p.0 == pid && (self.linux || p.4 != ZOMBIE))
                .map(|p| p.3)
        }

        fn exists(&self, pid: i32) -> bool {
            self.now.borrow().iter().any(|p| p.0 == pid)
        }

        fn signal(&self, to: Target, kill: bool) {
            self.sent.borrow_mut().push((to, kill));
            self.now.borrow_mut().retain(|p| {
                let hit = match to {
                    Target::One(pid) => p.0 == pid,
                    Target::Group(group) => p.2 == group,
                };
                if hit && p.3 == STRANGER {
                    self.hurt.set(self.hurt.get() + 1);
                }
                !(hit && (kill || (self.obeys)(p.0)))
            });
        }

        fn pause(&self) {
            self.pauses.set(self.pauses.get() + 1);
            if let Some((n, change)) = self.at_pause
                && n == self.pauses.get()
            {
                change(self);
            }
        }
    }

    const RUN: &str = "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c";

    /// A run (100), a child in its group (101), and one that left it (102).
    fn cursor_run(obeys: fn(i32) -> bool) -> (Fake, OpRun) {
        let command = format!("/bin/cursor-agent --print --resume {RUN} -- x");
        let now = vec![
            (50, 1, 50, 5, "/usr/bin/bystander".to_owned()),
            (100, 1, 100, 10, command),
            (101, 100, 100, 11, "make".to_owned()),
            (102, 101, 102, 12, "server".to_owned()),
        ];
        let fake = Fake {
            now: now.into(),
            lists: 0.into(),
            pauses: 0.into(),
            starts: 0.into(),
            at_start: None,
            at_list: None,
            at_pause: None,
            unsettled: false,
            obeys,
            sent: Vec::new().into(),
            hurt: 0.into(),
            linux: false,
        };
        let run = OpRun {
            pid: 100,
            start: 10,
            log_from: 0,
        };
        (fake, run)
    }

    /// Whatever this lists may be sent a signal. A number that went to
    /// somebody else between the two looks must not be on it, nor may the
    /// numbers that stand for whole groups be looked under.
    #[test]
    fn a_number_reused_between_the_two_looks_makes_the_list_worthless() {
        let ids = |found: Option<Vec<ProcessId>>| {
            let found = found?.into_iter().map(|p| (p.pid, p.start));
            let mut found: Vec<(i32, u64)> = found.collect();
            found.sort_unstable();
            Some(found)
        };
        let (fake, _) = cursor_run(|_| true);
        assert_eq!(
            ids(descendants(&fake, 100)),
            Some(vec![(101, 11), (102, 12)])
        );
        // After either list was read, so before and after the start was.
        for after in [1, 2] {
            let (mut fake, _) = cursor_run(|_| true);
            fake.at_list = Some((after, |fake| fake.reuse(102)));
            assert_eq!(descendants(&fake, 100), None, "after list {after}");
        }
        // It moved to another parent, or a process took over the same place.
        let (mut fake, _) = cursor_run(|_| true);
        fake.at_list = Some((1, |fake| fake.now.borrow_mut()[3].1 = 1));
        assert_eq!(descendants(&fake, 100), None);
        let (mut fake, _) = cursor_run(|_| true);
        fake.at_list = Some((2, |fake| fake.now.borrow_mut()[3].3 = 999));
        assert_eq!(descendants(&fake, 100), None);
        // Over and done with is not a mismatch.
        let (mut fake, _) = cursor_run(|_| true);
        fake.at_list = Some((1, |fake| fake.now.borrow_mut().truncate(3)));
        assert_eq!(ids(descendants(&fake, 100)), Some(vec![(101, 11)]));
        for group in [1, 0, -1, -100] {
            assert_eq!(descendants(&fake, group), None, "{group}");
            assert!(!Real.exists(group) || group == 1, "{group}");
            assert!(Real.start(group).is_none() || group == 1, "{group}");
        }
    }

    /// A session off the `claude agents` list is resumed with what it was
    /// started as. A plain one had no agent: refusing it would leave the
    /// page's direct chat unable to reply, and giving it one would change who
    /// it is. A role it cannot name is still refused.
    #[test]
    fn a_plain_session_off_the_list_resumes_with_no_agent() {
        let dir = std::env::temp_dir().join(format!("ao-ctl-plain-{}", std::process::id()));
        let _ = std::fs::create_dir(&dir);
        let store = Store::at(&dir);
        let plan = ClaudePlan {
            bin: PathBuf::from("claude"),
            at: At::Absent,
            was: None,
            turn: Turn::default(),
            before: None,
            left: Vec::new(),
            left_known: true,
            send: None,
            live: false,
        };
        let sent = Cell::new(None);
        let resume = |rows: &[LedgerRow]| {
            let job = Job {
                store: &store,
                op: "say",
                op_id: RUN,
                kind: OpKind::Say,
                row: &rows[0],
                rows,
                text: "继续",
                allow_resume: false,
                expect_turn: None,
                delivering: false,
                sent: &sent,
                started: Instant::now(),
            };
            message(&job, &plan)
                .map(|(args, _)| args)
                .map_err(|e| e.code)
        };
        let row = |sid: &str, role: &str| LedgerRow::new(sid, "claude", role, "/r", "t");
        let plain = resume(&[row(RUN, "plain")]).unwrap();
        assert!(!plain.iter().any(|a| a == "--agent"), "{plain:?}");
        assert!(
            plain
                .iter()
                .any(|a| a == "--disallowedTools=AskUserQuestion")
        );
        assert_eq!(&plain[plain.len() - 2..], ["--", "继续"]);
        let role = resume(&[row(RUN, "qa")]).unwrap();
        assert!(
            role.windows(2).any(|w| w == ["--agent", "office-qa"]),
            "{role:?}"
        );
        // A copy of a plain session is plain too.
        let mut copy = row(RUN, "");
        copy.copy_of = Some("source".into());
        let copied = resume(&[copy, row("source", "plain")]).unwrap();
        assert!(!copied.iter().any(|a| a == "--agent"), "{copied:?}");
        for unknown in ["tester", ""] {
            let e = resume(&[row(RUN, unknown)]).unwrap_err();
            assert_eq!(e, Code::Unsupported, "{unknown:?}");
        }
    }

    /// "Not sent" makes its sender write it again. While the window may have
    /// the message and be sending it, that would deliver it twice.
    #[test]
    fn a_message_that_may_be_queued_after_all_may_have_been_sent() {
        let dir = std::env::temp_dir().join(format!("ao-ctl-maybe-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::at(&dir);
        let row = LedgerRow::new(RUN, "cursor", "qa", "/r", "t");
        let sent = Cell::new(Some(false));
        let job = Job {
            store: &store,
            op: "say",
            op_id: RUN,
            kind: OpKind::Say,
            row: &row,
            rows: std::slice::from_ref(&row),
            text: "x",
            allow_resume: false,
            expect_turn: None,
            delivering: false,
            sent: &sent,
            started: Instant::now(),
        };
        // A run to name the turn, as Cursor has no other.
        let other = "3e40b521-c145-48f3-a1fa-6ebe3a0d6d5c";
        let start = |id: &str| match store.start_op(id, OpKind::Say, "fp").unwrap() {
            OpStart::New(claimed) => claimed,
            other => panic!("{other:?}"),
        };
        let before = start(other);
        let mut begun = before.begin(Some(RUN), None).unwrap();
        let run = OpRun {
            pid: i32::MAX,
            start: 1,
            log_from: 0,
        };
        begun.spawned(RUN, run).unwrap();

        let claimed = start(RUN);
        // Its text can be written, and then the journal cannot be: whether
        // the last write got there is what an error leaves open.
        let locks = dir.join("locks");
        let refusal = || Refusal::new(Code::Busy, "忙");
        std::fs::remove_file(locks.join("journal.lock")).unwrap();
        std::fs::create_dir(locks.join("journal.lock")).unwrap();
        let receipt = enqueue(&job, &claimed, BlockedBy::Busy, refusal());
        assert_eq!(
            (receipt.code, receipt.sent),
            (Some(Code::Unknown), Some(None))
        );
        std::fs::remove_dir(locks.join("journal.lock")).unwrap();

        sent.set(Some(false));
        let receipt = enqueue(&job, &claimed, BlockedBy::Busy, refusal());
        assert_eq!(
            (receipt.queued, receipt.sent),
            (Some(true), Some(Some(false)))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    const ALL: [Code; 31] = [
        Code::BadRequest,
        Code::NoSuchTask,
        Code::NotDispatched,
        Code::WrongHost,
        Code::Interactive,
        Code::Unsupported,
        Code::Busy,
        Code::Waiting,
        Code::Background,
        Code::SiblingBusy,
        Code::Locked,
        Code::OfficeDown,
        Code::HostDown,
        Code::HostArchived,
        Code::QueuePending,
        Code::QueueFull,
        Code::ResumesAgents,
        Code::Stale,
        Code::AlreadySent,
        Code::Cancelled,
        Code::Identity,
        Code::StopTimeout,
        Code::Raced,
        Code::Leftover,
        Code::CopyStopped,
        Code::CopyRunning,
        Code::WakeFailed,
        Code::StillRunning,
        Code::OpRunning,
        Code::OpConflict,
        Code::Unknown,
    ];

    /// A table that lacks a code says nothing of it.
    #[test]
    fn the_list_of_codes_has_every_one() {
        assert_eq!(ALL.len(), Code::Unknown as usize + 1, "a code is missing");
        assert!(ALL.iter().enumerate().all(|(i, code)| *code as usize == i));
    }

    /// Given up, a message is gone for good; kept, its owner never hears that
    /// it cannot be sent. So each code is on one side on purpose.
    #[test]
    fn every_code_either_ends_a_waiting_message_or_lets_it_wait() {
        let ends: Vec<Code> = ALL.into_iter().filter(|c| never_passes(*c)).collect();
        // `stale` and `resumes_agents` end it too, without a second look.
        assert_eq!(
            ends,
            [
                Code::BadRequest,
                Code::NoSuchTask,
                Code::WrongHost,
                Code::Unsupported
            ]
        );
    }

    /// The page offers to send again on `new_op`, so that word and "it arrived"
    /// or "it may have" must never be in one receipt, whichever code it ends
    /// with. A retry hears what was recorded, so that has to say the same.
    #[test]
    fn what_arrived_or_may_have_is_never_offered_for_sending_again() {
        let retries = [Retry::NewOp, Retry::SameOp, Retry::Check, Retry::Never];
        for code in ALL {
            // Some steps set it apart from the code's own.
            for retry in retries.into_iter().chain([code.retry()]) {
                let settled = |sent| {
                    let receipt = Receipt {
                        sent,
                        retry: Some(retry),
                        ..Receipt::failure("say", None, None, code, "x")
                    };
                    receipt.settled().retry.unwrap()
                };
                let want = match retry {
                    Retry::Never => Retry::Never,
                    _ => Retry::Check,
                };
                assert_eq!(settled(Some(Some(true))), want, "{code:?} {retry:?}");
                let want = match retry {
                    Retry::NewOp => Retry::Check,
                    other => other,
                };
                assert_eq!(settled(Some(None)), want, "{code:?} {retry:?}");
                // Not sent, and commands that send nothing.
                assert_eq!(settled(Some(Some(false))), retry, "{code:?}");
                assert_eq!(settled(None), retry, "{code:?}");
            }
        }

        let dir = std::env::temp_dir().join(format!("ao-ctl-settled-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::at(&dir);
        let row = LedgerRow::new("sid", "claude", "qa", "/r", "t");
        let sent = Cell::new(None);
        let job = Job {
            store: &store,
            op: "say",
            op_id: RUN,
            kind: OpKind::Say,
            row: &row,
            rows: std::slice::from_ref(&row),
            text: "x",
            allow_resume: false,
            expect_turn: None,
            delivering: false,
            sent: &sent,
            started: Instant::now(),
        };
        let OpStart::New(claimed) = store.start_op(RUN, OpKind::Say, "fp").unwrap() else {
            panic!("it is new");
        };
        let begun = claimed.begin(Some("sid"), None).unwrap();
        let receipt = job.fail(Code::Busy, "x");
        assert_eq!(receipt.retry, Some(Retry::NewOp));
        let said = end(&job, begun, Vec::new(), receipt);
        assert_eq!(said.retry, Some(Retry::Check));
        let rows = store.ops().unwrap();
        let recorded = rows.last().unwrap().receipt.clone().unwrap();
        assert_eq!(recorded, serde_json::to_value(&said).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Everything after a stop rests on this one answer. Only a stop that
    /// worked and a session that is down count together. The rest may be let
    /// through some day, when it has been seen on real sessions, and until
    /// then a message must not go out on a guess.
    #[test]
    fn only_a_stop_that_worked_on_a_session_that_is_down_is_a_stop() {
        let session = |state: &str| {
            let row = format!(
                r#"[{{"id":"1a2b3c4d","sessionId":"s","kind":"background","state":"{state}"}}]"#
            );
            claude_cli::parse_sessions(&row).unwrap().remove(0)
        };
        let judge = |ok, after| {
            let said = "exit status: 1：not running".to_owned();
            judge_stop(&StopRun { ok, said }, after).map_err(|e| (e.code, e.error, e.untouched))
        };
        for state in ["stopped", "done"] {
            let down = session(state);
            assert_eq!(judge(true, After::Down(down.clone())), Ok(down));
        }
        for ok in [true, false] {
            for (after, code, says) in [
                (
                    After::Unmoved(session("blocked")),
                    Code::StopTimeout,
                    "仍是 blocked",
                ),
                (
                    After::Unmoved(session("working")),
                    Code::StopTimeout,
                    "仍是 working",
                ),
                (After::Running, Code::StopTimeout, "还没退出"),
                (After::Unclear("查不到".into()), Code::StopTimeout, "查不到"),
                (After::Back, Code::Raced, "又开始运行"),
            ] {
                let (got, error, untouched) = judge(ok, after).unwrap_err();
                assert_eq!((got, untouched), (code, false), "{error}");
                assert!(error.contains(says), "{error}");
                if code == Code::StopTimeout {
                    assert_eq!(error.contains("not running"), !ok, "{error}");
                }
                assert_eq!(code.retry(), Retry::Check);
            }
        }
        let (code, error, _) = judge(false, After::Down(session("stopped"))).unwrap_err();
        assert_eq!(code, Code::StopTimeout);
        assert!(error.contains("not running"), "{error}");
    }

    /// Something changes in every look there is. "None left" would be a
    /// guess then, and a redirect would go on over a command that may still
    /// be changing files. A stop is needed all the same.
    #[test]
    fn commands_that_cannot_be_listed_are_never_called_none() {
        let (mut fake, _) = cursor_run(|_| true);
        fake.unsettled = true;
        assert_eq!(below(&fake, 100), None);
        assert_eq!(fake.lists.get(), 20, "two lists in each look");
        let refused = |kind, at, shells| unlisted(kind, at, shells).map(|r| r.code);
        for shells in [Known::Yes, Known::No, Known::Unsure] {
            let live = At::Live(100);
            assert_eq!(refused(OpKind::Say, live, shells), Some(Code::Locked));
            let background = Some(Code::Background);
            assert_eq!(refused(OpKind::Redirect, live, shells), background);
            let crashed = refused(OpKind::Redirect, At::NoProcess, shells);
            assert_eq!(crashed, background.filter(|_| shells != Known::No));
            for stop in [OpKind::Stop, OpKind::Finish] {
                assert_eq!(refused(stop, live, shells), None);
                assert_eq!(refused(stop, At::NoProcess, shells), None);
            }
            // It waited for an answer until it ended. Nothing lists its
            // commands any more, and a wake does nothing to them.
            assert_eq!(refused(OpKind::Say, At::NoProcess, shells), None);
        }
    }

    /// A session starts and ends helpers all the time. One that only ended
    /// made the whole list worthless, and one reply in twenty was refused.
    /// What is still running under that number is another matter.
    #[test]
    fn a_child_that_ends_during_the_look_does_not_spoil_it() {
        let pids = |fake: &Fake| {
            let found = descendants(fake, 100)?;
            Some(found.into_iter().map(|p| p.pid).collect::<Vec<_>>())
        };
        // A zombie of the same parent, and one its parent left behind: after
        // the first list, and right before its start is read again.
        let ends: [fn(&Fake); 3] = [
            |fake| fake.end(102, 101),
            |fake| fake.end(102, 1),
            |fake| fake.now.borrow_mut().retain(|p| p.0 != 102),
        ];
        for (n, end) in ends.into_iter().enumerate() {
            let (mut fake, _) = cursor_run(|_| true);
            fake.at_list = Some((1, end));
            assert_eq!(pids(&fake), Some(vec![101]), "{n}, after the list");
            // 101 and 102 once, then 101 and 102 again.
            for read in [2, 4] {
                let (mut fake, _) = cursor_run(|_| true);
                fake.at_start = Some((read, end));
                assert_eq!(pids(&fake), Some(vec![101]), "{n}, at start {read}");
            }
        }
        let (mut fake, _) = cursor_run(|_| true);
        fake.linux = true;
        fake.at_list = Some((1, |fake| fake.end(102, 101)));
        assert_eq!(pids(&fake), Some(vec![101]), "with its start still there");
        // Not ended: somebody else has the number, or took its place exactly.
        let taken: [fn(&Fake); 2] = [
            |fake| fake.reuse(102),
            |fake| fake.now.borrow_mut()[3].3 = 999,
        ];
        for take in taken {
            let (mut fake, _) = cursor_run(|_| true);
            fake.at_start = Some((4, take));
            assert_eq!(pids(&fake), None);
        }
        // What was below one that ended is now somebody else's child.
        let (mut fake, _) = cursor_run(|_| true);
        fake.at_list = Some((1, |fake| {
            fake.end(101, 100);
            fake.now.borrow_mut()[3].1 = 1;
        }));
        assert_eq!(pids(&fake), None);
    }

    /// Between any check and its signal's turn the number can become another
    /// process's, the owner's own sessions among them. Each signal has to be
    /// decided on what is there right then.
    #[test]
    fn a_number_reused_before_a_signal_is_never_sent_one() {
        let stop = |fake: &Fake, run: &OpRun| {
            let mut under = Vec::new();
            let stopped = stop_cursor(fake, RUN, run, &mut under);
            assert_eq!(fake.hurt.get(), 0, "{:?}", fake.sent.borrow());
            stopped.map_err(|e| e.code)
        };
        let (fake, run) = cursor_run(|_| true);
        assert_eq!(stop(&fake, &run), Ok(true));
        let term = |to| (to, false);
        assert_eq!(
            *fake.sent.borrow(),
            [term(Target::Group(100)), term(Target::One(102))]
        );
        assert!(fake.exists(50));

        // At every look before the first signal, the run's number or one
        // below it goes to somebody else.
        for after in 1..=5 {
            let (mut fake, run) = cursor_run(|_| true);
            fake.at_list = Some((after, |fake| fake.reuse(100)));
            assert_eq!(stop(&fake, &run), Err(Code::Identity), "{after}");
            assert_eq!(*fake.sent.borrow(), [], "{after}");
            let (mut fake, run) = cursor_run(|_| true);
            fake.at_list = Some((after, |fake| fake.reuse(102)));
            let _ = stop(&fake, &run);
            let sent = fake.sent.borrow();
            assert!(
                !sent.iter().any(|(to, _)| *to == Target::One(102)),
                "{after}"
            );
            assert!(fake.exists(102), "{after}");
        }

        // Nothing obeys, and all of it has to be killed.
        let (fake, run) = cursor_run(|_| false);
        assert_eq!(stop(&fake, &run), Ok(true));
        let killed = |fake: &Fake| {
            let sent = fake.sent.borrow();
            let mut killed: Vec<Target> = sent.iter().filter(|s| s.1).map(|s| s.0).collect();
            killed.dedup();
            killed
        };
        assert_eq!(
            killed(&fake),
            [100, 101, 102].map(Target::One),
            "one by one, never a group"
        );
        // While it is waited for, each in turn becomes somebody else's.
        let reused: [(i32, fn(&Fake)); 3] = [
            (100, |fake| fake.reuse(100)),
            (101, |fake| fake.reuse(101)),
            (102, |fake| fake.reuse(102)),
        ];
        for (pid, reuse) in reused {
            let (mut fake, run) = cursor_run(|_| false);
            fake.at_pause = Some((50, reuse));
            let _ = stop(&fake, &run);
            let sent = killed(&fake);
            assert!(!sent.contains(&Target::One(pid)), "{pid}: {sent:?}");
            assert!(sent.len() >= 2 && fake.exists(pid), "{pid}: {sent:?}");
        }
        // Each number, reused after each list that is read on the way.
        let (fake, run) = cursor_run(|_| false);
        let _ = stop(&fake, &run);
        let looks = fake.lists.get();
        let numbers: [fn(&Fake); 3] = [
            |fake| fake.reuse(100),
            |fake| fake.reuse(101),
            |fake| fake.reuse(102),
        ];
        for reuse in numbers {
            for after in 1..=looks {
                let (mut fake, run) = cursor_run(|_| false);
                fake.at_list = Some((after, reuse));
                let _ = stop(&fake, &run);
            }
        }
    }

    /// Its children cannot be told apart, but the run itself is proven. It is
    /// stopped, and "no commands left" would be a guess: the receipt says so.
    #[test]
    fn a_run_whose_children_are_unknown_is_stopped_and_not_called_clean() {
        let (mut fake, run) = cursor_run(|_| true);
        // Reused again in every look there is.
        fake.unsettled = true;
        let mut under = Vec::new();
        let stopped = stop_cursor(&fake, RUN, &run, &mut under);
        assert_eq!(stopped.map_err(|e| e.code), Ok(false));
        assert_eq!(*fake.sent.borrow(), [(Target::Group(100), false)]);
        assert!(!fake.exists(100) && fake.exists(50) && fake.exists(102));
        assert_eq!(under, []);

        let dir = std::env::temp_dir().join(format!("ao-ctl-unknown-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = Store::at(&dir);
        let row = LedgerRow::new(RUN, "cursor", "qa", "/r", "t");
        let job = Job {
            store: &store,
            op: "stop",
            op_id: RUN,
            kind: OpKind::Stop,
            row: &row,
            rows: std::slice::from_ref(&row),
            text: "",
            allow_resume: false,
            expect_turn: None,
            delivering: false,
            sent: &Cell::new(None),
            started: Instant::now(),
        };
        let OpStart::New(claimed) = store.start_op(RUN, OpKind::Stop, "fp").unwrap() else {
            panic!("a new operation");
        };
        let note = |descendants: Option<Vec<ProcessId>>| {
            let mut begun = claimed.begin(Some(RUN), None).unwrap();
            let plan = CursorPlan {
                bin: None,
                // Over already, so nothing can be signalled.
                run: Some(OpRun {
                    pid: i32::MAX,
                    start: 1,
                    log_from: 0,
                }),
                before: Some(StopSnapshot {
                    descendants,
                    ..StopSnapshot::default()
                }),
                left: Vec::new(),
            };
            let receipt = run_cursor(&job, &[], &plan, &mut begun);
            assert!(receipt.ok, "{receipt:?}");
            receipt.final_state.unwrap().note
        };
        assert_eq!(note(None).as_deref(), Some("不能确认没有残留命令"));
        assert_eq!(note(Some(Vec::new())), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The window says a run failed or asked something, and the commands go by
    /// the same lines. A last line without a break is half of one while the
    /// process runs, and the whole of it after that.
    #[test]
    fn a_cursor_run_ends_as_its_last_whole_line_says() {
        let read = |text: &str, exited| {
            let mut end = CursorEnd::default();
            let used = end.read(text.as_bytes(), exited);
            (end.result, end.stray, used)
        };
        let ok = r#"{"type":"result","is_error":false,"result":"好"}"#;
        let said = |failed, text: &str| Some((failed, text.to_owned()));
        let lines = format!("{{\"type\":\"x\"}}\n\noops\n{ok}\n");
        for exited in [false, true] {
            let (result, stray, used) = read(&lines, exited);
            assert_eq!((result, &*stray), (said(false, "好"), "oops"));
            assert_eq!(used, lines.len());
        }
        assert_eq!(read(ok, false), (None, String::new(), 0));
        assert_eq!(read(ok, true).0, said(false, "好"));
        let cut = format!("{ok}\n{{\"type\":\"resu");
        assert_eq!(
            read(&cut, false),
            (said(false, "好"), String::new(), ok.len() + 1)
        );
        assert_eq!(read(&cut, true).1, "{\"type\":\"resu");
        for failed in [r#"{"type":"result"}"#, r#"{"type":"result","is_error":1}"#] {
            assert_eq!(read(failed, true).0, said(true, ""), "{failed}");
        }
        // The last one, and not one of a run before it.
        let two = format!("{ok}\n{}\n", ok.replace('好', "问：哪个？"));
        assert_eq!(read(&two, false).0, said(false, "问：哪个？"));
        assert_eq!(read("[1]\n\"x\"\n", false).1, "\"x\"");
    }

    /// A reused number must not keep its task from being finished for good.
    /// But only another start proves that it is reused: with none to read, it
    /// may be the run itself.
    #[test]
    fn only_a_free_or_reused_number_proves_that_a_run_is_over() {
        let (fake, run) = cursor_run(|_| true);
        assert!(!is_over(&fake, &run));
        fake.now.borrow_mut()[1].3 += 1;
        assert!(is_over(&fake, &run));
        // Nothing is sent to what has its number now.
        let stopped = stop_cursor(&fake, RUN, &run, &mut Vec::new());
        assert_eq!((stopped.is_ok(), fake.sent.borrow().len()), (true, 0));
        // There, with no start to read.
        fake.now.borrow_mut()[1].4 = ZOMBIE.to_owned();
        assert!(!is_over(&fake, &run));
        let gone = run.pid;
        fake.now.borrow_mut().retain(|p| p.0 != gone);
        assert!(is_over(&fake, &run));
    }

    /// Any one of the four not holding means it may be a stranger.
    #[test]
    fn all_four_marks_of_a_cursor_run_have_to_hold() {
        let changed = |change: fn(&mut (i32, i32, i32, u64, String))| {
            let (fake, run) = cursor_run(|_| true);
            change(&mut fake.now.borrow_mut()[1]);
            let mut under = Vec::new();
            let stopped = stop_cursor(&fake, RUN, &run, &mut under);
            let sent = fake.sent.borrow().len();
            (stopped.map_err(|e| e.code), sent)
        };
        assert_eq!(changed(|_| {}).0, Ok(true));
        // Another start: the run itself is gone.
        assert_eq!(changed(|p| p.3 += 1), (Ok(true), 0));
        let refused = (Err(Code::Identity), 0);
        assert_eq!(changed(|p| p.2 = 50), refused);
        assert_eq!(changed(|p| p.4 = p.4.replace("cursor-agent", "x")), refused);
        assert_eq!(changed(|p| p.4 = p.4.replace(RUN, "other")), refused);
        assert_eq!(
            changed(|p| p.4 = p.4.replace(RUN, &format!("{RUN}0"))),
            refused
        );
        let (fake, _) = cursor_run(|_| true);
        for pid in [1, 0, -1, -100] {
            let run = OpRun {
                pid,
                start: 10,
                log_from: 0,
            };
            assert!(cursor_identity(&fake, &run, RUN).is_err(), "{pid}");
        }

        let at = |command: &str| runs_session(command, RUN);
        for yes in [
            format!("/a/cursor-agent --print --new-session-id {RUN} [office:qa] x"),
            format!("/bin/bash /a/cursor-agent --print --resume {RUN}"),
            format!("/a/cursor-agent --use-system-ca /v/index.js --resume {RUN} -- x"),
        ] {
            assert!(at(&yes), "{yes}");
        }
        for no in [
            format!("/a/cursor-agent --resume other -- --resume {RUN}"),
            format!("/a/claude --resume {RUN}"),
            format!("vim /a/cursor-agent --resume {RUN}"),
            "/a/cursor-agent --print".to_owned(),
        ] {
            assert!(!at(&no), "{no}");
        }
    }

    /// Without the record nobody could ever stop the run, so it is not left
    /// running. It was started by then, and what it did is not known.
    #[cfg(unix)]
    #[test]
    fn a_cursor_run_that_cannot_be_recorded_is_stopped_again() {
        use std::os::unix::process::CommandExt;
        let dir = std::env::temp_dir().join(format!("ao-ctl-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::at(&dir);
        let start = |id: &str| match store.start_op(id, OpKind::Say, "fp").unwrap() {
            OpStart::New(claimed) => claimed,
            other => panic!("{other:?}"),
        };
        let run = || {
            std::process::Command::new("/bin/sleep")
                .arg("600")
                .process_group(0)
                .spawn()
                .unwrap()
        };
        let claimed = start("2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c");
        let mut begun = claimed.begin(Some("sid"), None).unwrap();
        let mut child = run();
        record_cursor(&mut child, "sid", 7, &mut begun).unwrap();
        assert!(matches!(child.try_wait(), Ok(None)));
        let recorded = session_ops(&store.ops().unwrap(), "sid").last_run.unwrap();
        assert_eq!(
            (recorded.pid, recorded.log_from),
            (i32::try_from(child.id()).unwrap(), 7)
        );
        child.kill().unwrap();
        child.wait().unwrap();

        let claimed = start("3e40b521-c145-48f3-a1fa-6ebe3a0d6d5c");
        let mut begun = claimed.begin(Some("sid"), None).unwrap();
        std::fs::remove_file(store.ops_path()).unwrap();
        std::fs::create_dir(store.ops_path()).unwrap();
        let mut child = run();
        let error = record_cursor(&mut child, "sid", 0, &mut begun).unwrap_err();
        assert!(error.contains("别重发"), "{error}");
        assert!(matches!(child.try_wait(), Ok(Some(_))), "it still runs");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The page offers "send again" on this word alone. `new_op` on something
    /// that may have arrived sends it twice; `check` on something that did
    /// not leaves its sender stuck.
    #[test]
    fn only_what_was_certainly_not_delivered_can_be_sent_again() {
        let retry = |code: &str| {
            let code: Code = serde_json::from_value(code.into()).unwrap();
            serde_json::to_value(code.retry()).unwrap()
        };
        for code in [
            "cancelled",
            "queue_full",
            "resumes_agents",
            "stale",
            "busy",
            "locked",
            "office_down",
        ] {
            assert_eq!(retry(code), "new_op", "{code}");
        }
        for code in [
            "unknown",
            "wake_failed",
            "raced",
            "leftover",
            "copy_stopped",
            "copy_running",
            "stop_timeout",
            "still_running",
        ] {
            assert_eq!(retry(code), "check", "{code}");
        }
        for code in [
            "already_sent",
            "op_conflict",
            "identity",
            "bad_request",
            "unsupported",
        ] {
            assert_eq!(retry(code), "never", "{code}");
        }
        assert_eq!(retry("op_running"), "same_op");
    }
}
