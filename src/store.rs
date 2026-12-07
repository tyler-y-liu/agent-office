//! What a dispatch leaves on disk, shared by three kinds of process: the CLI
//! (one per remote operation), the window and the bridge. The CLI appends the
//! ledger and the operation journal, the window alone writes events, and file
//! locks are the only thing they all agree on.
//!
//! Lock order: operation, then session. The ledger and journal locks are held
//! only around one write. Reads take no lock: every append is one write, every
//! rewrite is a rename, and the window reads the ledger on its render thread.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude_cli::Lineage;
use crate::control::{BlockedBy, Other, Receipt};

/// How much of a task the ledger keeps. The file is for a person reading one
/// line per dispatch; the prompt itself can be a whole brief.
const TASK_CELLS: u16 = 160;

/// `copy_of` of a copy whose source was not recorded anywhere. Not null and
/// not empty, so a reader in any language still sees a copy.
pub const UNKNOWN_SOURCE: &str = "unknown";

/// How much of a queued message a task shows.
const QUEUED_CHARS: usize = 200;

const DAY: u64 = 24 * 60 * 60;
const LEDGER_DAYS: u64 = 90;
const KEEP_DAYS: u64 = 30;

const LOCK_POLL: Duration = Duration::from_millis(10);
/// The short locks cover one write; a longer wait is a stuck process.
const SHORT_WAIT: Duration = Duration::from_secs(5);
/// A status query may hold an operation's lock, shared, for one journal read.
/// An operation waits it out instead of failing as already running.
const OP_WAIT: Duration = Duration::from_secs(1);
/// An operation stamps its lock file before it has the lock and gives up after
/// [`OP_WAIT`]. Inside this window a free lock may still be about to be taken,
/// and queries leave it alone: enough of them would keep the operation out.
const OP_SETTLE: Duration = Duration::from_secs(3);

/// One `--submit` that reached a host. Remote operations and events exist only
/// for these session ids, not for subagents they later start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerRow {
    pub session_id: String,
    pub host: String,
    pub role: String,
    pub dir: String,
    pub task: String,
    /// The number a person types (`#17`). Zero is a row written before there
    /// were numbers; only its session id names it.
    #[serde(default, rename = "ref")]
    pub task_ref: u64,
    /// Unix seconds; zero when it was dispatched before this was kept.
    #[serde(default)]
    pub at: u64,
    /// The session this one is a copy of, or [`UNKNOWN_SOURCE`].
    #[serde(default)]
    pub copy_of: Option<String>,
    /// Every ancestor, the direct source last.
    #[serde(default)]
    pub lineage: Vec<String>,
}

impl LedgerRow {
    pub fn new(session_id: &str, host: &str, role: &str, dir: &str, task: &str) -> Self {
        Self {
            session_id: session_id.to_owned(),
            host: host.to_owned(),
            role: role.to_owned(),
            dir: dir.to_owned(),
            task: task_line(task),
            task_ref: 0,
            at: 0,
            copy_of: None,
            lineage: Vec::new(),
        }
    }
}

/// `task` as one short line: newlines would still be one JSON string, but a
/// person reading the file would see a wall of escaped breaks.
pub fn task_line(task: &str) -> String {
    crate::text::truncate_cells(&crate::text::one_line(task), TASK_CELLS)
}

/// What `--task` names: a number, or a whole session id. Never an id prefix,
/// which could come to match a second session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskKey {
    Ref(u64),
    Session(String),
}

impl TaskKey {
    pub fn parse(s: &str) -> Option<Self> {
        let digits = s.strip_prefix('#').unwrap_or(s);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return digits.parse().ok().filter(|n| *n > 0).map(Self::Ref);
        }
        valid_id(s).then(|| Self::Session(s.to_owned()))
    }
}

pub fn find_task<'a>(rows: &'a [LedgerRow], key: &TaskKey) -> Option<&'a LedgerRow> {
    rows.iter().find(|r| match key {
        TaskKey::Ref(n) => r.task_ref == *n,
        TaskKey::Session(id) => r.session_id == *id,
    })
}

/// A session id safe as a file name. Not only a uuid: DSH names its own.
pub fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

// ── the operation journal ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpKind {
    Dispatch,
    Say,
    Stop,
    Redirect,
    Finish,
    Unarchive,
    Cancel,
}

impl OpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dispatch => "dispatch",
            Self::Say => "say",
            Self::Stop => "stop",
            Self::Redirect => "redirect",
            Self::Finish => "finish",
            Self::Unarchive => "unarchive",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpPhase {
    /// Accepted, with nothing sent: the one unfinished phase safe to go on
    /// from. Its receipt is the one that says `queued`.
    Queued,
    Begin,
    Spawned,
    End,
}

/// The process one operation started. `start` is `pid_start_marker(pid)`: a
/// pid alone may have become someone else's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpRun {
    pub pid: i32,
    pub start: u64,
    /// Where this run's output begins in the session's log.
    pub log_from: u64,
}

/// A session just before an operation stops it. Stopping erases most of this,
/// and it is what tells a turn that was cut off from one that was over, and a
/// command left running from somebody else's. In every field `None` is "could
/// not be told", except where it says otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopSnapshot {
    /// The CLI's own words; `None` when it gave none.
    pub status: Option<String>,
    pub state: Option<String>,
    /// `None` when it had no process, which does not make it stopped.
    pub pid: Option<i32>,
    /// `pid_start_marker(pid)`.
    pub start: Option<u64>,
    pub turn_key: Option<String>,
    /// `None` when it was asking nothing.
    pub question_key: Option<String>,
    /// The transcript's length in bytes: whatever is past it is newer.
    pub transcript_at: Option<u64>,
    /// Every descendant process. An empty list says there were none.
    pub descendants: Option<Vec<ProcessId>>,
    /// Whether it had subagents still at work, which start again when it is
    /// woken. A host whose subagents never do says `false`.
    pub unfinished_agents: Option<bool>,
    /// Set when that is `None` only because it had just begun, which a look
    /// at the whole transcript can still settle. A record without it is in
    /// doubt for reasons unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settling: Option<bool>,
}

/// One process, and not a later one that was given its pid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessId {
    pub pid: i32,
    /// `pid_start_marker(pid)`.
    pub start: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpRow {
    pub v: u32,
    pub at: u64,
    pub op_id: String,
    pub kind: OpKind,
    pub phase: OpPhase,
    pub session_id: Option<String>,
    pub fp: String,
    #[serde(default)]
    pub run: Option<OpRun>,
    /// On the `begin` of an operation that goes on to stop its session.
    #[serde(default)]
    pub before: Option<StopSnapshot>,
    #[serde(default)]
    pub copies: Vec<String>,
    /// A [`Value`], not a type: a replay returns exactly what was said.
    #[serde(default)]
    pub receipt: Option<Value>,
}

impl OpRow {
    fn succeeded(&self) -> bool {
        self.phase == OpPhase::End && self.receipt.as_ref().is_some_and(|r| r["ok"] == true)
    }

    /// Whether this row is a message reaching its session, which woke it.
    fn woke(&self) -> bool {
        self.succeeded() && matches!(self.kind, OpKind::Say | OpKind::Redirect)
    }

    /// Whether this row settles if its session is archived.
    fn sets_archived(&self) -> bool {
        self.succeeded()
            && matches!(
                self.kind,
                OpKind::Finish | OpKind::Say | OpKind::Redirect | OpKind::Unarchive
            )
    }
}

/// Tells a reused operation id from a retry. Not a security check.
pub fn fingerprint(
    kind: OpKind,
    host: &str,
    role: &str,
    dir: &str,
    session_id: &str,
    text: &str,
) -> String {
    crate::tasks::memo::key(&[kind.as_str(), host, role, dir, session_id, text])
}

/// One operation's rows, read together. A row only ever moves it forward:
/// queued, begun, ended.
struct Progress<'a> {
    queued: Option<&'a OpRow>,
    begun: bool,
    end: Option<&'a OpRow>,
}

impl<'a> Progress<'a> {
    fn of(rows: &'a [OpRow], op_id: &str) -> Self {
        let mut out = Self {
            queued: None,
            begun: false,
            end: None,
        };
        for row in rows.iter().filter(|r| r.op_id == op_id) {
            match row.phase {
                OpPhase::Queued => out.queued = Some(row),
                OpPhase::Begin | OpPhase::Spawned => out.begun = true,
                OpPhase::End => out.end = Some(row),
            }
        }
        out
    }

    /// Its queued row, if it is still waiting to be sent.
    fn waiting(&self) -> Option<&'a OpRow> {
        self.queued.filter(|_| !self.begun && self.end.is_none())
    }
}

/// `queue/<op_id>.json`: a message waiting to be sent, with what its sender
/// was looking at. Written before the journal's `queued` and removed after its
/// `end`, so whatever the journal calls queued still has its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub v: u32,
    pub op_id: String,
    pub session_id: String,
    pub text: String,
    /// The turn then. Another one by delivery is a newer human message.
    pub turn_key: Option<String>,
    /// The question then; `None` when there was none.
    pub question_key: Option<String>,
}

/// What the journal alone says about one session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionOps {
    /// When it was archived, if its last such operation was a `finish`. A
    /// human message after this moment also takes it out of the archive, and
    /// only its transcript knows about that one.
    pub archived_at: Option<u64>,
    pub last_run: Option<OpRun>,
    /// Operations begun with no `end`. Ask [`Store::op_status`] before calling
    /// one running: a crashed operation stays here for good. A queued message
    /// is not one of them, it has done nothing yet.
    pub unfinished: Vec<String>,
    /// The operation id of the message waiting to be sent.
    pub queued: Option<String>,
    /// How it was before the last stop, until a message wakes it again. A
    /// failed or interrupted operation counts: it may have stopped it. Someone
    /// waking it on the Mac does not show here.
    pub before_stop: Option<StopSnapshot>,
}

impl SessionOps {
    /// Whether waking it may start old subagents again. Not being able to tell
    /// is a yes: they would repeat their commands.
    pub fn resumes_agents(&self) -> bool {
        self.before_stop
            .as_ref()
            .is_some_and(|s| s.unfinished_agents != Some(false))
    }
}

pub fn session_ops(rows: &[OpRow], session_id: &str) -> SessionOps {
    let mut out = SessionOps::default();
    for row in rows
        .iter()
        .filter(|r| r.session_id.as_deref() == Some(session_id))
    {
        if row.phase == OpPhase::Queued {
            out.queued = Some(row.op_id.clone());
        } else {
            out.queued.take_if(|id| *id == row.op_id);
            out.unfinished.retain(|id| *id != row.op_id);
            if row.phase != OpPhase::End {
                out.unfinished.push(row.op_id.clone());
            }
        }
        if row.run.is_some() {
            out.last_run.clone_from(&row.run);
        }
        if row.before.is_some() {
            out.before_stop.clone_from(&row.before);
        } else if row.woke() {
            out.before_stop = None;
        }
        if row.sets_archived() {
            out.archived_at = (row.kind == OpKind::Finish).then_some(row.at);
        }
    }
    out
}

// ── tasks, as the snapshot and `tasks --json` say them ───────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskGroup {
    Waiting,
    Stuck,
    Done,
    Working,
    Idle,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Running,
    Idle,
    Waiting,
    Stopped,
    Exited,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Done,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoppedBy {
    Remote,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitKind {
    Prompt,
    Reply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub id: String,
    pub questions: Vec<AskQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub header: String,
    pub question: String,
    pub multi: bool,
    pub options: Vec<AskOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    pub description: String,
}

/// What the page may offer. `queue` is a `say` that may wait its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Say,
    Queue,
    Stop,
    Redirect,
    Finish,
    Unarchive,
    Cancel,
}

/// A message waiting to be sent, as a task shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    pub op_id: String,
    /// At most [`QUEUED_CHARS`] characters of it.
    pub text: String,
    pub at: u64,
    pub blocked_by: BlockedBy,
    /// The session that is busy instead, with `sibling_busy`.
    pub other: Option<Other>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub task: u64,
    pub session_id: String,
    pub host: String,
    pub role: String,
    pub dir: String,
    pub title: String,
    pub at: u64,
    pub turn: u64,
    pub group: TaskGroup,
    pub run: RunState,
    pub outcome: Option<Outcome>,
    /// Who stopped it; only with the `stopped` outcome.
    pub by: Option<StoppedBy>,
    pub since: u64,
    pub text: String,
    pub wait: Option<WaitKind>,
    pub ask: Option<Ask>,
    pub background: bool,
    /// [`SessionOps::resumes_agents`]: ask before sending it anything.
    pub resumes_agents: bool,
    pub archived: bool,
    /// The source's task number. Zero is a copy whose source has none, so a
    /// reader tests for null and not for truth.
    pub copy_of: Option<u64>,
    pub lineage: Vec<String>,
    pub queued: Option<Queued>,
    pub can: Vec<Action>,
}

impl Task {
    /// `row` as the files alone tell it. Nothing here knows whether the
    /// session is alive, so it claims no run state and offers no operation.
    pub fn from_files(store: &Store, row: &LedgerRow, rows: &[LedgerRow], ops: &[OpRow]) -> Self {
        let seen = session_ops(ops, &row.session_id);
        let archived_at = seen.archived_at;
        Self {
            task: row.task_ref,
            session_id: row.session_id.clone(),
            host: row.host.clone(),
            role: row.role.clone(),
            dir: row.dir.clone(),
            title: row.task.clone(),
            at: row.at,
            turn: 0,
            group: TaskGroup::Ended,
            run: RunState::Unknown,
            outcome: None,
            by: None,
            since: archived_at.unwrap_or(row.at),
            text: String::new(),
            wait: None,
            ask: None,
            background: false,
            resumes_agents: seen.resumes_agents(),
            archived: archived_at.is_some(),
            copy_of: row.copy_of.as_deref().map(|source| {
                rows.iter()
                    .find(|r| r.session_id == source)
                    .map_or(0, |r| r.task_ref)
            }),
            lineage: row.lineage.clone(),
            queued: seen.queued.and_then(|id| store.queued_view(ops, &id)),
            can: Vec::new(),
        }
    }
}

// ── where it all is ──────────────────────────────────────────────────────

/// Beside the socket when `AGENT_OFFICE_SOCKET` moves it, so one variable
/// isolates a whole office. Otherwise under the home directory: macOS clears
/// `/tmp`, and a lost ledger is a task nobody can reach again.
pub(crate) fn state_dir() -> PathBuf {
    state_dir_from(
        std::env::var_os("AGENT_OFFICE_SOCKET"),
        std::env::home_dir().map(PathBuf::into_os_string),
    )
}

fn state_dir_from(socket: Option<OsString>, home: Option<OsString>) -> PathBuf {
    if let Some(socket) = socket.filter(|s| !s.is_empty()) {
        return match Path::new(&socket).parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
            _ => PathBuf::from("."),
        };
    }
    match home.filter(|h| !h.is_empty()) {
        Some(home) => PathBuf::from(home).join(".config/agent-office/state"),
        // No home at all: where the files were before they moved there.
        None => socket_dir(),
    }
}

fn socket_dir() -> PathBuf {
    crate::hook::socket_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn cursor_log_path(session_id: &str) -> PathBuf {
    state_dir().join(format!("cursor-{session_id}.log"))
}

pub fn now() -> u64 {
    unix(SystemTime::now())
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

// ── files of one JSON object per line ────────────────────────────────────

/// Append `rows` in one write, to a file only its owner can read. A last line
/// cut short by a crash is closed first, so it spoils only itself. Callers
/// with several writers hold that file's lock.
pub fn append_jsonl<T: Serialize>(path: &Path, rows: &[T], sync: bool) -> io::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `mode` applies only when the file is created.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let mut buf = Vec::new();
    if file.seek(SeekFrom::End(0))? > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            buf.push(b'\n');
        }
    }
    for row in rows {
        serde_json::to_writer(&mut buf, row).map_err(io::Error::other)?;
        buf.push(b'\n');
    }
    file.write_all(&buf)?;
    if sync { file.sync_all() } else { Ok(()) }
}

/// The rows in `path`; a missing file has none. A line that cannot be read is
/// reported and skipped so it does not hide the rows around it. Split as
/// bytes: a torn line may end inside a character, and reading the file as one
/// string would lose all of it.
pub fn read_jsonl<T: DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    Ok(parse_lines(path, &read_or_empty(path)?))
}

fn parse_lines<T: DeserializeOwned>(path: &Path, bytes: &[u8]) -> Vec<T> {
    let mut rows = Vec::new();
    for (i, line) in bytes.split(|b| *b == b'\n').enumerate() {
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice(line) {
            Ok(row) => rows.push(row),
            Err(e) => eprintln!(
                "agent-office: {} 第 {} 行读不了：{e}",
                path.display(),
                i + 1
            ),
        }
    }
    rows
}

fn read_or_empty(path: &Path) -> io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    }
}

/// Rewrite `path` without the rows `keep` refuses. A line that cannot be read
/// stays: compaction saves space, it is not where data gets lost.
fn retain_lines<T: DeserializeOwned>(path: &Path, keep: impl Fn(&T) -> bool) -> io::Result<()> {
    let bytes = read_or_empty(path)?;
    let mut kept = Vec::with_capacity(bytes.len());
    let mut dropped = false;
    for line in bytes.split(|b| *b == b'\n') {
        if line.trim_ascii().is_empty() {
            continue;
        }
        if serde_json::from_slice(line).is_ok_and(|row| !keep(&row)) {
            dropped = true;
            continue;
        }
        kept.extend_from_slice(line);
        kept.push(b'\n');
    }
    if !dropped {
        return Ok(());
    }
    crate::atomic::write_private(path, &path.with_extension("jsonl.tmp"), &kept)
}

// ── locks ────────────────────────────────────────────────────────────────

/// An exclusive file lock, freed on drop and by the system if this process
/// dies. Rust opens files close-on-exec, so a child never inherits it.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

fn open_lock(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)
}

/// Whether `path` still names `file`. A lock on a file cleaned up since it was
/// opened excludes nobody.
fn still_at(file: &File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ours = file.metadata()?;
        match std::fs::metadata(path) {
            Ok(m) => Ok(m.dev() == ours.dev() && m.ino() == ours.ino()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        Ok(true)
    }
}

/// Whether an operation may be on its way to this lock. A time ahead of the
/// clock counts: that is not proof of an old one.
fn just_stamped(file: &File) -> io::Result<bool> {
    let stamped = file.metadata()?.modified()?;
    Ok(stamped.elapsed().map_or(true, |age| age < OP_SETTLE))
}

/// `None` when someone else still holds it after `wait`. `stamp` marks the
/// attempt on the file before the lock is had; see [`OP_SETTLE`].
fn acquire(path: &Path, wait: Duration, stamp: bool) -> io::Result<Option<Lock>> {
    let start = Instant::now();
    'open: loop {
        let file = open_lock(path)?;
        if stamp {
            file.set_modified(SystemTime::now())?;
        }
        loop {
            match file.try_lock() {
                Ok(()) if still_at(&file, path)? => return Ok(Some(Lock { _file: file })),
                Ok(()) => continue 'open,
                Err(TryLockError::WouldBlock) if start.elapsed() >= wait => return Ok(None),
                Err(TryLockError::WouldBlock) => std::thread::sleep(LOCK_POLL),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

// ── the store ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Migration {
    v: u32,
    /// How much of the old ledger has been imported, always whole lines.
    ledger_bytes: u64,
    /// What happened before this moment was the old office's to report.
    cutover_at: u64,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    /// Where an office before this one kept its files; `None` when the socket
    /// was moved, which must not pull in the real office's tasks.
    legacy: Option<PathBuf>,
}

/// What an operation id turned out to be.
#[derive(Debug)]
pub enum OpStart<'a> {
    /// Never begun. Check whatever may refuse it, then [`Operation::begin`].
    New(Operation<'a>),
    /// It already ended: its own receipt, with `replayed` set.
    Replayed(Value),
    /// The id was used for something else (`op_conflict`).
    Conflict,
    /// Another process is on it (`op_running`).
    Running,
    /// It is waiting to be sent: its queued receipt, with `replayed` set.
    Queued(Value),
    /// Its process died on the way (`unknown`). It must never be run again.
    Interrupted,
}

/// A queued message claimed to be sent. Until [`Delivery::begin`] it is still
/// waiting, and dropping this leaves it so.
#[derive(Debug)]
pub struct Delivery<'a> {
    pub op: Operation<'a>,
    pub message: QueuedMessage,
}

#[derive(Debug)]
pub enum DeliverStart<'a> {
    Ready(Delivery<'a>),
    /// Another process is on it.
    Running,
    /// Not waiting: it was sent, cancelled, or never queued.
    NotQueued,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancelled {
    Yes,
    /// It was begun first (`already_sent`).
    AlreadySent,
    /// It was never this session's message, or ended unsent.
    NotQueued,
}

/// A held operation lock. Everything the operation does borrows from it, so
/// neither its session lock nor its journal entries can outlive it.
#[derive(Debug)]
pub struct Operation<'a> {
    store: &'a Store,
    _lock: Lock,
    op_id: String,
    kind: OpKind,
    fp: String,
}

/// A held session lock, only to be had through an [`Operation`]: that is what
/// keeps the lock order.
#[derive(Debug)]
pub struct SessionLock<'op> {
    _lock: Lock,
    _op: std::marker::PhantomData<&'op ()>,
}

/// An operation whose `begin` is on disk: the only one allowed side effects.
#[derive(Debug)]
pub struct Begun<'op> {
    op: &'op Operation<'op>,
    session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpState {
    None,
    Queued,
    Running,
    Done,
    Unknown,
}

impl Store {
    /// The office's files as they are: nothing is created or imported, which
    /// is what a query needs.
    pub fn from_env() -> Self {
        let dir = state_dir();
        let moved = std::env::var_os("AGENT_OFFICE_SOCKET").is_some_and(|s| !s.is_empty());
        let legacy = (!moved).then(socket_dir).filter(|old| *old != dir);
        Self { dir, legacy }
    }

    /// Ready to write: dispatches an older CLI has recorded since are in, and
    /// the ledger can be locked and read. Call it before the first side
    /// effect: past that, a ledger that cannot be written is a running agent
    /// nobody can find.
    pub fn open() -> io::Result<Self> {
        let store = Self::from_env();
        store.prepare()?;
        store.migrate()?;
        store.append_rows(Vec::new())?;
        Ok(store)
    }

    /// A store of a test's own, with nothing to import.
    #[cfg(test)]
    pub fn at(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            legacy: None,
        }
    }

    pub fn ledger_path(&self) -> PathBuf {
        self.dir.join("dispatched.jsonl")
    }

    pub fn ops_path(&self) -> PathBuf {
        self.dir.join("ops.jsonl")
    }

    pub fn snapshot_path(&self) -> PathBuf {
        self.dir.join("remote-state.json")
    }

    fn prepare(&self) -> io::Result<()> {
        // A directory named by `AGENT_OFFICE_SOCKET` is the user's, whatever
        // its mode: it may be shared with things that are not ours.
        if std::env::var_os("AGENT_OFFICE_SOCKET").is_some_and(|s| !s.is_empty()) {
            return std::fs::create_dir_all(&self.dir);
        }
        private_dir(&self.dir)
    }

    fn lock_path(&self, name: &str) -> PathBuf {
        self.dir.join("locks").join(format!("{name}.lock"))
    }

    fn short_lock(&self, name: &str) -> io::Result<Lock> {
        acquire(&self.lock_path(name), SHORT_WAIT, false)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{name} 锁一直被占用，没有写入"),
            )
        })
    }

    /// The whole ledger, in dispatch order. An unreadable file is an error and
    /// not an empty ledger: numbers would start over at 1.
    pub fn ledger(&self) -> io::Result<Vec<LedgerRow>> {
        read_jsonl(&self.ledger_path())
    }

    pub fn ops(&self) -> io::Result<Vec<OpRow>> {
        read_jsonl(&self.ops_path())
    }

    /// Put one dispatch on the ledger and return it with its number. A session
    /// already there keeps its row: two numbers for one session would be two
    /// tasks.
    pub fn append_ledger(&self, mut row: LedgerRow) -> io::Result<LedgerRow> {
        if row.at == 0 {
            row.at = now();
        }
        let session_id = row.session_id.clone();
        self.append_rows(vec![row])?
            .into_iter()
            .find(|r| r.session_id == session_id)
            .ok_or_else(|| io::Error::other("台账里找不到刚写入的任务"))
    }

    /// Add the rows whose sessions are new, numbered after the highest number
    /// ever given. Returns the whole ledger.
    fn append_rows(&self, rows: Vec<LedgerRow>) -> io::Result<Vec<LedgerRow>> {
        let _lock = self.short_lock("ledger")?;
        let mut all = self.ledger()?;
        let had = all.len();
        let mut known: HashSet<String> = all.iter().map(|r| r.session_id.clone()).collect();
        let mut last = all.iter().map(|r| r.task_ref).max().unwrap_or(0);
        for mut row in rows {
            if known.insert(row.session_id.clone()) {
                last += 1;
                row.task_ref = last;
                all.push(row);
            }
        }
        append_jsonl(&self.ledger_path(), &all[had..], true)?;
        Ok(all)
    }

    fn append_op(&self, row: &OpRow) -> io::Result<()> {
        self.append_op_if(row, |_| true).map(|_| ())
    }

    /// Append `row` if `may` still agrees, with the journal as it is under its
    /// lock. Sending and cancelling are both such a step: whichever row lands
    /// first decides, and neither needs a lock the other holds.
    fn append_op_if(&self, row: &OpRow, may: impl FnOnce(&[OpRow]) -> bool) -> io::Result<bool> {
        let _lock = self.short_lock("journal")?;
        if !may(&self.ops()?) {
            return Ok(false);
        }
        append_jsonl(&self.ops_path(), std::slice::from_ref(row), true)?;
        if row.phase == OpPhase::End {
            // The outcome is on disk whatever happens here, so failing would
            // misreport it; the window clears what is left.
            match std::fs::remove_file(self.body_path(&row.op_id)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    eprintln!("agent-office: 删除已处理的排队正文失败：{e}");
                }
                _ => {}
            }
        }
        Ok(true)
    }

    fn body_path(&self, op_id: &str) -> PathBuf {
        self.dir.join("queue").join(format!("{op_id}.json"))
    }

    /// On disk before it returns, its name included: only then may the journal
    /// say it is queued.
    fn write_body(&self, message: &QueuedMessage) -> io::Result<()> {
        let path = self.body_path(&message.op_id);
        let dir = self.dir.join("queue");
        private_dir(&dir)?;
        let body = serde_json::to_vec(message).map_err(io::Error::other)?;
        crate::atomic::write_private(&path, &path.with_extension("json.tmp"), &body)?;
        #[cfg(unix)]
        File::open(&dir)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn read_body(&self, row: &OpRow) -> io::Result<QueuedMessage> {
        let path = self.body_path(&row.op_id);
        let message: QueuedMessage = serde_json::from_slice(&std::fs::read(&path)?)?;
        if message.op_id != row.op_id || Some(&message.session_id) != row.session_id.as_ref() {
            return Err(invalid("排队正文和操作日志对不上", &row.op_id));
        }
        Ok(message)
    }

    /// `op_id`'s waiting message, as its task shows it. One whose text cannot
    /// be read is still shown: it has to stay cancellable.
    fn queued_view(&self, ops: &[OpRow], op_id: &str) -> Option<Queued> {
        let row = Progress::of(ops, op_id).waiting()?;
        let text = match self.read_body(row) {
            Ok(message) => message.text.chars().take(QUEUED_CHARS).collect(),
            Err(e) => {
                // Sent since `ops` was read, unless the journal says otherwise.
                let now = self.ops().ok()?;
                Progress::of(&now, op_id).waiting()?;
                eprintln!("agent-office: 排队消息 {op_id} 的正文读不了：{e}");
                String::new()
            }
        };
        let receipt = row.receipt.clone().unwrap_or_default();
        Some(Queued {
            op_id: row.op_id.clone(),
            text,
            at: row.at,
            // Written from the same type, so always one of them.
            blocked_by: serde_json::from_value(receipt["blocked_by"].clone())
                .unwrap_or(BlockedBy::Locked),
            other: serde_json::from_value(receipt["other"].clone()).unwrap_or_default(),
        })
    }

    /// Claim the queued message `op_id` to send it. An error, such as a text
    /// that cannot be read, leaves it queued.
    pub fn start_delivery(&self, op_id: &str) -> io::Result<DeliverStart<'_>> {
        let op_id = &op_id.to_ascii_lowercase();
        let path = self.op_lock_path(op_id)?;
        let Some(lock) = acquire(&path, OP_WAIT, true)? else {
            return Ok(DeliverStart::Running);
        };
        let rows = self.ops()?;
        let Some(row) = Progress::of(&rows, op_id).waiting() else {
            return Ok(DeliverStart::NotQueued);
        };
        Ok(DeliverStart::Ready(Delivery {
            message: self.read_body(row)?,
            op: Operation {
                store: self,
                _lock: lock,
                op_id: op_id.clone(),
                kind: row.kind,
                fp: row.fp.clone(),
            },
        }))
    }

    /// Cancel `row`'s queued message `op_id`, which ends as
    /// [`Receipt::cancelled`]. It takes only the journal lock, so a stop may
    /// call it while it holds the session: a delivery may be holding the
    /// operation and waiting for that same session.
    pub fn cancel_queued(&self, row: &LedgerRow, op_id: &str) -> io::Result<Cancelled> {
        let receipt = Receipt::cancelled(&op_id.to_ascii_lowercase(), row);
        self.end_queued(&row.session_id, op_id, &receipt)
    }

    fn end_queued(
        &self,
        session_id: &str,
        op_id: &str,
        receipt: &Receipt,
    ) -> io::Result<Cancelled> {
        let op_id = &op_id.to_ascii_lowercase();
        let rows = self.ops()?;
        let mine = |r: &&OpRow| r.session_id.as_deref() == Some(session_id);
        let Some(row) = Progress::of(&rows, op_id).queued.filter(mine) else {
            return Ok(Cancelled::NotQueued);
        };
        let mut end = row.clone();
        (end.at, end.phase) = (now(), OpPhase::End);
        end.receipt = Some(serde_json::to_value(receipt).map_err(io::Error::other)?);
        let mut sent = false;
        let ended = self.append_op_if(&end, |rows| {
            let seen = Progress::of(rows, op_id);
            sent = seen.begun;
            seen.waiting().is_some()
        })?;
        Ok(match (ended, sent) {
            (true, _) => Cancelled::Yes,
            (false, true) => Cancelled::AlreadySent,
            (false, false) => Cancelled::NotQueued,
        })
    }

    /// Claim `op_id`, a uuid, and learn whether it may run. The lock
    /// comes before the journal is read: the other way round, two retries
    /// could both find it unused.
    pub fn start_op(&self, op_id: &str, kind: OpKind, fp: &str) -> io::Result<OpStart<'_>> {
        let op_id = &op_id.to_ascii_lowercase();
        let path = self.op_lock_path(op_id)?;
        let Some(lock) = acquire(&path, OP_WAIT, true)? else {
            return Ok(OpStart::Running);
        };
        let rows = self.ops()?;
        let seen = Progress::of(&rows, op_id);
        // Both of these answer with what was said, so they must be about the
        // same request. An `end` without a receipt answers nothing.
        let answered = seen.end.or(seen.waiting());
        if let Some(row) = answered {
            if row.fp != fp {
                return Ok(OpStart::Conflict);
            }
            return Ok(match row.receipt.clone() {
                Some(mut receipt) if receipt.is_object() => {
                    receipt["replayed"] = true.into();
                    if row.phase == OpPhase::End {
                        OpStart::Replayed(receipt)
                    } else {
                        OpStart::Queued(receipt)
                    }
                }
                _ => OpStart::Interrupted,
            });
        }
        if seen.begun {
            return Ok(OpStart::Interrupted);
        }
        Ok(OpStart::New(Operation {
            store: self,
            _lock: lock,
            op_id: op_id.to_owned(),
            kind,
            fp: fp.to_owned(),
        }))
    }

    /// What became of `op_id`, and its receipt if it ended. Read-only: it
    /// writes nothing and creates no lock file.
    ///
    /// The journal is read under a shared lock, so no process is part-way
    /// through the operation meanwhile. Whatever cannot be told apart from an
    /// operation just starting is `Running`, which includes one that died
    /// within [`OP_SETTLE`] of its start; `None` invites a resend.
    pub fn op_status(&self, op_id: &str) -> io::Result<(OpState, Option<Value>)> {
        let op_id = &op_id.to_ascii_lowercase();
        let path = self.op_lock_path(op_id)?;
        for _ in 0..3 {
            let lock = match File::open(&path) {
                Ok(file) => Some(file),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            let mut running = false;
            if let Some(file) = &lock {
                running = just_stamped(file)?;
                if !running {
                    match file.try_lock_shared() {
                        Ok(()) if !still_at(file, &path)? => continue,
                        Ok(()) => {}
                        Err(TryLockError::WouldBlock) => running = true,
                        Err(TryLockError::Error(e)) => return Err(e),
                    }
                }
            }
            let rows = self.ops()?;
            let seen = Progress::of(&rows, op_id);
            if let Some(end) = seen.end {
                return Ok(match end.receipt.clone() {
                    Some(receipt) => (OpState::Done, Some(receipt)),
                    None => (OpState::Unknown, None),
                });
            }
            // Also while a delivery is checking whether it may begin: nothing
            // has been sent, and it can still be cancelled.
            if let Some(row) = seen.waiting() {
                return Ok((OpState::Queued, row.receipt.clone()));
            }
            if running {
                return Ok((OpState::Running, None));
            }
            let Some(file) = lock else {
                // It appeared during the read: that operation is starting.
                if path.try_exists()? {
                    continue;
                }
                let state = if seen.begun {
                    OpState::Unknown
                } else {
                    OpState::None
                };
                return Ok((state, None));
            };
            if seen.begun {
                return Ok((OpState::Unknown, None));
            }
            // Again: an operation may have come to wait for this very query.
            let state = if just_stamped(&file)? {
                OpState::Running
            } else {
                OpState::None
            };
            return Ok((state, None));
        }
        Ok((OpState::Running, None))
    }

    fn op_lock_path(&self, op_id: &str) -> io::Result<PathBuf> {
        if !is_uuid(op_id) {
            return Err(invalid("操作 id 不是 UUID", op_id));
        }
        Ok(self.lock_path(&format!("op-{op_id}")))
    }

    fn lock_session(&self, session_id: &str, wait: Duration) -> io::Result<Option<Lock>> {
        if !valid_id(session_id) {
            return Err(invalid("会话 id 不对", session_id));
        }
        acquire(
            &self.lock_path(&format!("session-{session_id}")),
            wait,
            false,
        )
    }

    /// When this office took over from one that kept its files by the socket;
    /// `None` if it never had to.
    pub fn cutover_at(&self) -> io::Result<Option<u64>> {
        Ok(self.migration()?.map(|m| m.cutover_at))
    }

    fn migration(&self) -> io::Result<Option<Migration>> {
        let path = self.dir.join("migration.json");
        let bytes = read_or_empty(&path)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        // Importing again from the start is safe, rows go by session id.
        Ok(serde_json::from_slice(&bytes)
            .inspect_err(|e| {
                eprintln!("agent-office: {} 读不了，重新导入：{e}", path.display());
            })
            .ok())
    }

    /// Import what an older office left, and whatever an older CLI still
    /// running has added since.
    pub fn migrate(&self) -> io::Result<()> {
        let until = Instant::now() + Duration::from_secs(10);
        self.migrate_with(|sid| crate::claude_cli::lineage(sid, until))
    }

    fn migrate_with(&self, lineage: impl Fn(&str) -> Lineage) -> io::Result<()> {
        let Some(legacy) = &self.legacy else {
            return Ok(());
        };
        let _lock = self.short_lock("migrate")?;
        let done = self.migration()?;
        let old_ledger = legacy.join("dispatched.jsonl");
        let bytes = if owned_dir(legacy)? {
            read_or_empty(&old_ledger)?
        } else {
            Vec::new()
        };
        // A ledger that no longer reaches a line break at the mark is another
        // file: `/tmp` was cleared, and an older CLI started over.
        let from = done
            .as_ref()
            .and_then(|m| usize::try_from(m.ledger_bytes).ok())
            .filter(|n| *n == 0 || bytes.get(n - 1) == Some(&b'\n'))
            .unwrap_or(0);
        let end = bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1)
            .max(from);
        let mut rows: Vec<LedgerRow> = parse_lines(&old_ledger, &bytes[from..end]);
        // The last line may lack only its break, which an older CLI wrote
        // apart. Take it, but leave the mark before it until it is whole.
        rows.extend(serde_json::from_slice::<LedgerRow>(&bytes[end..]).ok());
        for row in &mut rows {
            if row.host == "claude" && row.copy_of.is_none() {
                let mut found = lineage(&row.session_id);
                // Whatever was read: its own copy is hidden for good.
                found.ids.retain(|id| *id != row.session_id);
                found.source.take_if(|id| *id == row.session_id);
                // Only a reply that started a copy was recorded with no role.
                // Any other is known to be a dispatch, unless a record says
                // otherwise, even if not every record could be read.
                let copy = row.role.is_empty() || !found.ids.is_empty();
                row.copy_of = found
                    .source
                    .or_else(|| copy.then(|| UNKNOWN_SOURCE.to_owned()));
                row.lineage = found.ids;
            }
            if row.at == 0 && done.is_some() {
                row.at = now();
            }
        }
        // The mark moves last: stopping anywhere before it repeats the same
        // rows, and neither a log already here nor a known session is taken twice.
        for row in rows.iter().filter(|r| r.host == "cursor") {
            self.import_cursor_log(legacy, &row.session_id)?;
        }
        if !rows.is_empty() {
            self.append_rows(rows)?;
        }
        let cutover_at = match &done {
            Some(m) => m.cutover_at,
            None => std::fs::metadata(legacy.join("remote-state.json"))
                .and_then(|m| m.modified())
                .map_or_else(|_| now(), unix),
        };
        let mark = Migration {
            v: 1,
            ledger_bytes: u64::try_from(end).unwrap_or(u64::MAX),
            cutover_at,
        };
        if done.as_ref() == Some(&mark) {
            return Ok(());
        }
        let path = self.dir.join("migration.json");
        let body = serde_json::to_vec(&mark).map_err(io::Error::other)?;
        crate::atomic::write_private(&path, &path.with_extension("json.tmp"), &body)
    }

    fn import_cursor_log(&self, legacy: &Path, session_id: &str) -> io::Result<()> {
        if !valid_id(session_id) {
            return Ok(());
        }
        let name = format!("cursor-{session_id}.log");
        let to = self.dir.join(&name);
        if to.try_exists()? {
            return Ok(());
        }
        let from = legacy.join(&name);
        // The same file under both names, so a run that is still writing the
        // old one is followed to its end. Copied only across filesystems.
        match std::fs::hard_link(&from, &to) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists
                ) =>
            {
                return Ok(());
            }
            Err(_) => {}
        }
        let bytes = std::fs::read(&from)?;
        // Linked into place, not renamed: a run that has just made this log
        // is already writing to it.
        let (whole, tmp) = (to.with_extension("import"), to.with_extension("import.tmp"));
        crate::atomic::write_private(&whole, &tmp, &bytes)?;
        let linked = match std::fs::hard_link(&whole, &to) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        };
        let _ = std::fs::remove_file(&whole);
        linked
    }

    /// Drop what is past keeping. Only the window calls it, before it listens:
    /// new remote operations need its socket, so none can start meanwhile.
    fn compact(&self, now: u64) -> io::Result<()> {
        self.compact_with(now, last_written)
    }

    fn compact_with(
        &self,
        now: u64,
        last_written: impl Fn(&LedgerRow) -> io::Result<Option<SystemTime>>,
    ) -> io::Result<()> {
        self.remove_old_bodies()?;
        self.remove_old_op_locks()?;
        let before = |days: u64| now.saturating_sub(days * DAY);

        // One begun before this window may still be finishing, and could bring
        // its session back. Hold the archived sessions, then look again.
        let ledger = self.ledger()?;
        let archived = |ops: &[OpRow]| -> HashMap<String, u64> {
            ledger
                .iter()
                .filter_map(|r| {
                    let seen = session_ops(ops, &r.session_id);
                    // Something is still to happen to it, or may have.
                    let settled = seen.queued.is_none() && seen.unfinished.is_empty();
                    Some((r.session_id.clone(), seen.archived_at.filter(|_| settled)?))
                })
                .filter(|(_, at)| *at < before(KEEP_DAYS))
                .collect()
        };
        let mut held = HashMap::new();
        for id in archived(&self.ops()?).into_keys().filter(|id| valid_id(id)) {
            if let Some(lock) = self.lock_session(&id, Duration::ZERO)? {
                held.insert(id, lock);
            }
        }
        let mut expired = archived(&self.ops()?);
        expired.retain(|id, _| held.contains_key(id));

        for row in ledger.iter().filter(|r| r.host == "cursor") {
            if expired.contains_key(&row.session_id) {
                let log = self.dir.join(format!("cursor-{}.log", row.session_id));
                match std::fs::remove_file(log) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
        // Someone who wrote to it on the Mac has brought it back, and only its
        // transcript shows that. Where that cannot be told, it stays.
        expired.retain(|_, at| *at < before(LEDGER_DAYS));
        for row in &ledger {
            let Some(at) = expired.get(&row.session_id) else {
                continue;
            };
            let gone = match last_written(row) {
                Ok(written) => written.is_none_or(|t| unix(t) <= *at),
                Err(e) => {
                    eprintln!(
                        "agent-office: 查不到 {} 的对话记录，保留它：{e}",
                        row.session_id
                    );
                    false
                }
            };
            if !gone {
                expired.remove(&row.session_id);
            }
        }
        if !expired.is_empty() {
            let _lock = self.short_lock("ledger")?;
            let last = self.ledger()?.iter().map(|r| r.task_ref).max();
            retain_lines::<LedgerRow>(&self.ledger_path(), |r| {
                !expired.contains_key(&r.session_id) || Some(r.task_ref) == last
            })?;
        }
        self.compact_ops(before(KEEP_DAYS))?;
        self.compact_events(before(KEEP_DAYS))
    }

    fn compact_ops(&self, before: u64) -> io::Result<()> {
        let _lock = self.short_lock("journal")?;
        let ops = self.ops()?;
        let ended: HashSet<&str> = ops
            .iter()
            .filter(|r| r.phase == OpPhase::End)
            .map(|r| r.op_id.as_str())
            .collect();
        // Kept whole, all rows of an operation or none: one that lost only its
        // `end` would read as interrupted.
        let mut keep: HashSet<String> = HashSet::new();
        let mut last: HashMap<(Option<&str>, &str), &str> = HashMap::new();
        for row in &ops {
            let session = row.session_id.as_deref();
            if row.at >= before || !ended.contains(row.op_id.as_str()) {
                keep.insert(row.op_id.clone());
            }
            if row.sets_archived() {
                last.insert((session, "archived"), &row.op_id);
            }
            if row.run.is_some() {
                last.insert((session, "run"), &row.op_id);
            }
            // The wake as well as the stop: an unfinished stop is never
            // dropped, and alone it would warn again about agents long gone.
            if row.before.is_some() {
                last.insert((session, "stop"), &row.op_id);
            }
            if row.woke() {
                last.insert((session, "wake"), &row.op_id);
            }
        }
        keep.extend(last.into_values().map(str::to_owned));
        retain_lines::<OpRow>(&self.ops_path(), |r| keep.contains(&r.op_id))
    }

    fn compact_events(&self, before: u64) -> io::Result<()> {
        let path = self.dir.join("events.jsonl");
        let seq = |v: &Value| v["seq"].as_u64();
        // The newest stays however old: the next `seq` counts up from it.
        let last = read_jsonl::<Value>(&path)?.iter().filter_map(seq).max();
        retain_lines::<Value>(&path, |v| {
            v["at"].as_u64().is_none_or(|at| at >= before) || seq(v) == last
        })
    }

    /// Remove the texts of messages that ended, and of ones never confirmed as
    /// queued once nobody can be about to queue them. Anything else may be all
    /// there is of a message somebody was told will be sent.
    fn remove_old_bodies(&self) -> io::Result<()> {
        let entries = match std::fs::read_dir(self.dir.join("queue")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let path = entry?.path();
            let stem = path.file_stem().and_then(|s| s.to_str());
            // A `.json.tmp` is a write that never finished; the next replaces it.
            let Some(op_id) = stem.filter(|id| is_uuid(id)) else {
                continue;
            };
            let ended = Progress::of(&self.ops()?, op_id).end.is_some();
            let old = path
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age.as_secs() > DAY);
            if !ended && !old {
                continue;
            }
            let lock = acquire(&self.op_lock_path(op_id)?, Duration::ZERO, false)?;
            if lock.is_none() {
                continue;
            }
            // Any mention at all, also in a line that cannot be read.
            let journal = read_or_empty(&self.ops_path())?;
            if ended || !String::from_utf8_lossy(&journal).contains(op_id) {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// A lock file is removed only while held, and [`acquire`] looks again
    /// after it locks: that is what makes removing one safe.
    fn remove_old_op_locks(&self) -> io::Result<()> {
        let entries = match std::fs::read_dir(self.dir.join("locks")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let old = entry
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age.as_secs() > DAY);
            if !old || !entry.file_name().to_string_lossy().starts_with("op-") {
                continue;
            }
            if let Some(_lock) = acquire(&entry.path(), Duration::ZERO, false)? {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

impl Operation<'_> {
    /// `None` when another operation still holds the session after `wait`
    /// (`locked`).
    pub fn lock_session(
        &self,
        session_id: &str,
        wait: Duration,
    ) -> io::Result<Option<SessionLock<'_>>> {
        Ok(self
            .store
            .lock_session(session_id, wait)?
            .map(|lock| SessionLock {
                _lock: lock,
                _op: std::marker::PhantomData,
            }))
    }

    /// Record that side effects may start. If this fails, there must be none.
    /// `before` goes in the same row, so no stop can happen without it. Pass
    /// it only when a stop will follow: on a session already stopped it would
    /// replace what was true before the real one.
    pub fn begin(
        &self,
        session_id: Option<&str>,
        before: Option<StopSnapshot>,
    ) -> io::Result<Begun<'_>> {
        let begun = Begun {
            op: self,
            session_id: session_id.map(str::to_owned),
        };
        let mut row = begun.row(OpPhase::Begin);
        row.before = before;
        self.store.append_op(&row)?;
        Ok(begun)
    }

    /// Keep a message to send later, instead of [`begin`](Self::begin).
    /// `receipt` is [`Receipt::queued`]. `false` when the session already has one
    /// waiting (`queue_full`): nothing was kept. After an error it may or may
    /// not be queued, so answer `unknown`.
    ///
    /// The journal lock makes it one per session, not the session lock: a
    /// message is queued exactly when that one cannot be had.
    pub fn queue(
        &self,
        session_id: &str,
        text: &str,
        turn_key: Option<String>,
        question_key: Option<String>,
        receipt: &Receipt,
    ) -> io::Result<bool> {
        let message = QueuedMessage {
            v: 1,
            op_id: self.op_id.clone(),
            session_id: session_id.to_owned(),
            text: text.to_owned(),
            turn_key,
            question_key,
        };
        let mut row = self.row(OpPhase::Queued, Some(session_id.to_owned()));
        row.receipt = Some(serde_json::to_value(receipt).map_err(io::Error::other)?);
        self.store.write_body(&message)?;
        let queued = self
            .store
            .append_op_if(&row, |rows| session_ops(rows, session_id).queued.is_none())?;
        if !queued {
            // Ours alone, never confirmed, and its operation lock is held.
            std::fs::remove_file(self.store.body_path(&self.op_id))?;
        }
        Ok(queued)
    }

    fn row(&self, phase: OpPhase, session_id: Option<String>) -> OpRow {
        OpRow {
            v: 1,
            at: now(),
            op_id: self.op_id.clone(),
            kind: self.kind,
            phase,
            session_id,
            fp: self.fp.clone(),
            run: None,
            before: None,
            copies: Vec::new(),
            receipt: None,
        }
    }
}

impl Delivery<'_> {
    /// Record that it is being sent, with the session lock held and every
    /// check passed. `before` is as for [`Operation::begin`]. `None` when it
    /// was cancelled first: stop and send nothing.
    pub fn begin(&self, before: Option<StopSnapshot>) -> io::Result<Option<Begun<'_>>> {
        let begun = Begun {
            op: &self.op,
            session_id: Some(self.message.session_id.clone()),
        };
        let still = |rows: &[OpRow]| Progress::of(rows, &self.op.op_id).waiting().is_some();
        let mut row = begun.row(OpPhase::Begin);
        row.before = before;
        let began = self.op.store.append_op_if(&row, still)?;
        Ok(began.then_some(begun))
    }

    /// End it unsent, as `stale`. `false` when it was cancelled first.
    pub fn end_unsent(self, receipt: &Receipt) -> io::Result<bool> {
        let session_id = &self.message.session_id;
        let ended = self
            .op
            .store
            .end_queued(session_id, &self.op.op_id, receipt)?;
        Ok(ended == Cancelled::Yes)
    }
}

impl Begun<'_> {
    /// Record the process just started, before waiting on it. `session_id` is
    /// the new session's when a dispatch did not know it at `begin`.
    pub fn spawned(&mut self, session_id: &str, run: OpRun) -> io::Result<()> {
        self.session_id = Some(session_id.to_owned());
        let mut row = self.row(OpPhase::Spawned);
        row.run = Some(run);
        self.op.store.append_op(&row)
    }

    /// Record the outcome, good or bad; a retry is answered with `receipt`.
    /// Hold the session lock until this returns. If it fails, what a retry
    /// hears is `unknown`, so say that now too.
    pub fn end(
        self,
        session_id: Option<&str>,
        copies: Vec<String>,
        receipt: &impl Serialize,
    ) -> io::Result<()> {
        let mut row = self.row(OpPhase::End);
        if let Some(id) = session_id {
            row.session_id = Some(id.to_owned());
        }
        row.copies = copies;
        row.receipt = Some(serde_json::to_value(receipt).map_err(io::Error::other)?);
        self.op.store.append_op(&row)
    }

    fn row(&self, phase: OpPhase) -> OpRow {
        self.op.row(phase, self.session_id.clone())
    }
}

/// The window's housekeeping: import, compact, and import once more for a CLI
/// older than this build that was still dispatching when it started. A failure
/// is reported and the window opens anyway.
pub fn start_window() {
    let store = match Store::open() {
        Ok(store) => store,
        Err(e) => {
            eprintln!("agent-office: 准备状态目录失败：{e}");
            Store::from_env()
        }
    };
    if let Err(e) = store.compact(now()) {
        eprintln!("agent-office: 清理过期记录失败：{e}");
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(60));
        if let Err(e) = store.migrate() {
            eprintln!("agent-office: 补导旧台账失败：{e}");
        }
    });
}

/// When `row`'s conversation was last written to, whoever wrote. `None` is a
/// conversation that is gone, and so cannot have been taken up again.
fn last_written(row: &LedgerRow) -> io::Result<Option<SystemTime>> {
    let log_in = |dir: Option<PathBuf>| Some(crate::tasks::task_log(&dir?, &row.session_id));
    let log = match row.host.as_str() {
        "claude" => {
            // Unreadable projects must not look like a deleted transcript.
            let projects = crate::tasks::projects_root().ok_or(io::ErrorKind::NotFound)?;
            std::fs::read_dir(projects)?;
            crate::claude_cli::find_transcript(&row.session_id)?
        }
        "cursor" => log_in(crate::cursor::transcripts_dir()),
        "dsh" => log_in(crate::dsh::transcripts_dir()),
        host => return Err(invalid("不认识的宿主", host)),
    };
    let Some(log) = log else {
        return Ok(None);
    };
    match std::fs::metadata(log) {
        Ok(meta) => meta.modified().map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn invalid(why: &str, what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{why}：{what}"))
}

fn private_dir(dir: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `mode` applies only when the directory is created.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Whether the old directory is there. It sits in a shared `/tmp` and its
/// ledger decides which sessions can be controlled remotely, so one that
/// someone else could have filled is refused.
fn owned_dir(dir: &Path) -> io::Result<bool> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if !meta.is_dir()
            || meta.uid() != rustix::process::getuid().as_raw()
            || meta.permissions().mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} 不是只属于你的目录，没有导入里面的旧台账", dir.display()),
            ));
        }
    }
    Ok(meta.is_dir())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::control::{Code, Final, VerifiedBy};

    const OP: &str = "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c";

    fn scratch(name: &str) -> PathBuf {
        crate::atomic::tests::scratch(&format!("store-{name}"))
    }

    fn row(sid: &str) -> LedgerRow {
        LedgerRow::new(sid, "claude", "backend", "/abs", "写接口")
    }

    /// Filed as its own copy, a task is hidden under itself for good: nothing
    /// looks at this again once it is moved.
    #[test]
    fn a_migrated_task_is_never_filed_as_its_own_copy() {
        let root = scratch("own-copy");
        let store = upgrading(&root);
        let ledger = root.join("old/dispatched.jsonl");
        for (sid, role) in [
            ("role", "qa"),
            ("none", ""),
            ("role-more", "qa"),
            ("none-more", ""),
        ] {
            append(&ledger, &old_line(sid, "claude", role));
        }
        store
            .migrate_with(|sid| {
                // As if what reads them had let it through.
                let mut ids = vec![sid.to_owned()];
                if sid.ends_with("more") {
                    ids.insert(0, "source".to_owned());
                }
                Lineage {
                    source: ids.last().cloned(),
                    ids,
                    sure: true,
                }
            })
            .unwrap();
        let rows = store.ledger().unwrap();
        let filed: Vec<_> = rows
            .iter()
            .map(|r| (r.copy_of.as_deref(), r.lineage.len()))
            .collect();
        assert_eq!(
            filed,
            [
                (None, 0),
                (Some(UNKNOWN_SOURCE), 0),
                (Some(UNKNOWN_SOURCE), 1),
                (Some(UNKNOWN_SOURCE), 1),
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Two conversations under one id are not a deleted one. Taken for that,
    /// a task somebody works in again is dropped, and the phone never finds
    /// it. Run apart: where the transcripts are is the whole process's.
    #[test]
    fn a_task_whose_transcript_is_in_doubt_is_kept() {
        if let Some(dir) = apart() {
            let store = Store::at(&dir);
            store.compact(now() + 400 * DAY).unwrap();
            let left = numbered(&store);
            assert_eq!(left, pairs(&[("doubt", 1), ("last", 4)]));
            return;
        }
        let dir = scratch("doubt");
        let store = Store::at(&dir);
        for sid in ["doubt", "closing", "gone", "last"] {
            store.append_ledger(row(sid)).unwrap();
            let end = op_row(sid, sid, OpKind::Finish, OpPhase::End, now());
            append_jsonl(&store.ops_path(), &[end], false).unwrap();
        }
        let claude = dir.join("claude");
        let talk = "{\"type\":\"user\"}\n";
        for (project, sid, text) in [
            ("a", "doubt", talk),
            ("b", "doubt", talk),
            ("a", "closing", "{\"type\":\"cost-state\"}\n"),
        ] {
            let project = claude.join("projects").join(project);
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join(format!("{sid}.jsonl")), text).unwrap();
        }
        run_apart("a_task_whose_transcript_is_in_doubt_is_kept", &dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    const APART: &str = "AO_STORE_TEST_APART";

    /// The folder of a test that runs apart, in the process that does.
    fn apart() -> Option<PathBuf> {
        let dir = PathBuf::from(std::env::var_os(APART)?);
        // Nothing here may be anybody's real one.
        let projects = crate::tasks::projects_root().unwrap();
        for place in [projects, Store::from_env().dir, state_dir()] {
            assert!(place.starts_with(&dir), "{}", place.display());
        }
        assert!(Store::from_env().legacy.is_none());
        Some(dir)
    }

    /// Run `test` again in a process whose every path is in `dir`.
    fn run_apart(test: &str, dir: &Path) {
        let out = crate::atomic::tests::output(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("store::tests::{test}")])
                .env_clear()
                .env(APART, dir)
                .env("HOME", dir.join("home"))
                .env("TMPDIR", dir)
                .env("AGENT_OFFICE_SOCKET", dir.join("office/s.sock"))
                .env("CLAUDE_CONFIG_DIR", dir.join("claude")),
        );
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
    }

    /// Each of these was dispatched, and its file names who did that. Filed
    /// as a copy of that session, a task is hidden from the list for good.
    /// Run apart: it goes by real files, as the first start after an update.
    #[test]
    fn a_task_launched_by_a_session_is_not_moved_as_its_copy() {
        if let Some(dir) = apart() {
            let store = upgrading(&dir);
            store.migrate().unwrap();
            let rows = store.ledger().unwrap();
            let filed: Vec<_> = rows
                .iter()
                .map(|r| (&*r.session_id, r.copy_of.as_deref(), r.lineage.join(" ")))
                .collect();
            let want = |sid, copy_of, from: &str| (sid, copy_of, from.to_owned());
            assert_eq!(
                filed,
                [
                    want("launched", None, ""),
                    want("forked", Some("source"), "root source"),
                    want("mixed", Some("source"), "source"),
                    want("reply", Some("source"), "source"),
                    want("no-role", Some(UNKNOWN_SOURCE), ""),
                    want("new-word", None, ""),
                ]
            );
            return;
        }
        let root = scratch("launched");
        let store = upgrading(&root);
        let project = root.join("claude/projects/p");
        std::fs::create_dir_all(&project).unwrap();
        let (launch, fork) = (("launch", "parent"), ("fork", "source"));
        let tasks: [(&str, &str, &[(&str, &str)]); 6] = [
            ("launched", "qa", &[launch]),
            ("forked", "qa", &[("fork", "root"), fork]),
            ("mixed", "qa", &[launch, fork, launch]),
            ("reply", "", &[fork]),
            ("no-role", "", &[launch]),
            ("new-word", "qa", &[("branch", "source")]),
        ];
        for (sid, role, from) in tasks {
            let ledger = store.legacy.as_ref().unwrap().join("dispatched.jsonl");
            append(&ledger, &old_line(sid, "claude", role));
            let from: Vec<_> = from
                .iter()
                .map(
                    |(via, id)| serde_json::json!({"type":"claude_code_session","id":id,"via":via}),
                )
                .collect();
            let record = serde_json::json!({"type":"derived-from","v":1,"sessionId":sid,
                "sessions":from});
            let file = project.join(format!("{sid}.jsonl"));
            append(&file, &format!("{record}\n{{\"type\":\"user\"}}\n"));
        }
        run_apart(
            "a_task_launched_by_a_session_is_not_moved_as_its_copy",
            &root,
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// One line as the released CLI writes it: five fields, no number.
    fn old_line(sid: &str, host: &str, role: &str) -> String {
        format!(
            r#"{{"session_id":"{sid}","host":"{host}","role":"{role}","dir":"/abs","task":"写接口"}}"#
        ) + "\n"
    }

    /// A store with an older office's private directory beside it.
    fn upgrading(root: &Path) -> Store {
        let (dir, old) = (root.join("state"), root.join("old"));
        private_dir(&dir).unwrap();
        private_dir(&old).unwrap();
        Store {
            dir,
            legacy: Some(old),
        }
    }

    fn append(path: &Path, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    fn numbered(store: &Store) -> Vec<(String, u64)> {
        let rows = store.ledger().unwrap();
        rows.into_iter()
            .map(|r| (r.session_id, r.task_ref))
            .collect()
    }

    fn pairs(want: &[(&str, u64)]) -> Vec<(String, u64)> {
        want.iter().map(|(s, n)| ((*s).to_owned(), *n)).collect()
    }

    /// As if the last attempt on `path` was long ago.
    fn age(path: &Path, secs: u64) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    fn new_op<'a>(store: &'a Store, id: &str, kind: OpKind) -> Operation<'a> {
        match store.start_op(id, kind, "fp").unwrap() {
            OpStart::New(op) => op,
            other => panic!("{id} is not new: {other:?}"),
        }
    }

    /// Dispatch and the office are different processes. This file is the only
    /// thing that joins them: a dropped field, or a task that breaks the line,
    /// would start work the office never reports.
    #[test]
    fn the_ledger_is_one_json_object_per_dispatch_and_reads_back() {
        let dir = scratch("ledger");
        let store = Store::at(&dir);
        assert!(
            store.ledger().unwrap().is_empty(),
            "no ledger yet is no sessions, not an error"
        );
        let row = LedgerRow::new("sid-1", "claude", "backend", "/abs", "第一行\n第二行");
        assert_eq!(row.task, "第一行 第二行");
        let long = task_line(&"a".repeat(500));
        assert!(long.ends_with('…') && crate::text::cells(&long) <= TASK_CELLS);
        let written = store.append_ledger(row).unwrap();
        store
            .append_ledger(LedgerRow::new("sid-2", "dsh", "qa", "/abs", "跑测试"))
            .unwrap();
        let text = std::fs::read_to_string(store.ledger_path()).unwrap();
        assert_eq!(text.lines().count(), 2, "one dispatch, one line");
        let wire: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(wire["ref"], 1, "the bridge and the page read `ref`: {wire}");
        assert!(wire["at"].as_u64().unwrap() > 0);
        assert_eq!(
            (&wire["copy_of"], &wire["lineage"]),
            (&Value::Null, &serde_json::json!([]))
        );
        let got = store.ledger().unwrap();
        assert_eq!(got[0], written);
        assert_eq!(got[0].host, "claude");
        assert_eq!(got[0].role, "backend");
        assert_eq!(got[0].dir, "/abs");
        assert_eq!(got[0].task, "第一行 第二行");
        assert_eq!(got[1].session_id, "sid-2");
        assert_eq!(crate::atomic::tests::mode(&store.ledger_path()), 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An upgrade with the socket moved keeps its five-field rows in place. A
    /// reader that wanted the new fields would lose every task in them.
    #[test]
    fn old_and_new_ledger_rows_are_both_read_and_found() {
        let dir = scratch("old-rows");
        let store = Store::at(&dir);
        append(&store.ledger_path(), &old_line("old", "cursor", "qa"));
        store.append_ledger(row("new")).unwrap();
        assert_eq!(numbered(&store), pairs(&[("old", 0), ("new", 1)]));

        let rows = store.ledger().unwrap();
        let find = |s: &str| {
            let key = TaskKey::parse(s)?;
            Some(find_task(&rows, &key)?.session_id.as_str())
        };
        assert_eq!(find("1"), Some("new"));
        assert_eq!(find("#1"), Some("new"));
        assert_eq!(find("old"), Some("old"));
        // A prefix may match a second session tomorrow, and 0 is every row
        // without a number: either would operate on the wrong one.
        for wrong in [
            "ne",
            "0",
            "#0",
            "+1",
            "-1",
            "#",
            "",
            "../new",
            "99999999999999999999",
        ] {
            assert_eq!(find(wrong), None, "{wrong:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `#17` is what a person answers with. Two tasks under one number, or two
    /// rows glued into one line, sends a stop or a message to the wrong one.
    #[test]
    fn concurrent_appends_never_share_a_number_or_a_line() {
        let dir = scratch("concurrent");
        std::thread::scope(|s| {
            for t in 0..8 {
                // Its own store and its own open files, as another process has.
                let store = Store::at(&dir);
                s.spawn(move || {
                    for i in 0..10 {
                        store.append_ledger(row(&format!("sid-{t}-{i}"))).unwrap();
                    }
                });
            }
        });
        let store = Store::at(&dir);
        let text = std::fs::read_to_string(store.ledger_path()).unwrap();
        assert_eq!(text.lines().count(), 80);
        let refs: Vec<u64> = numbered(&store).into_iter().map(|(_, n)| n).collect();
        assert_eq!(refs, (1..=80).collect::<Vec<_>>());
        // Recording a session again must not give it a second number.
        assert_eq!(store.append_ledger(row("sid-0-0")).unwrap().task_ref, {
            let rows = store.ledger().unwrap();
            rows.iter()
                .find(|r| r.session_id == "sid-0-0")
                .unwrap()
                .task_ref
        });
        assert_eq!(store.ledger().unwrap().len(), 80);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Starting over from an unreadable ledger would give out numbers that
    /// already name other tasks.
    #[test]
    fn an_unreadable_ledger_refuses_to_number_anything() {
        let dir = scratch("unreadable");
        let store = Store::at(&dir);
        std::fs::create_dir(store.ledger_path()).unwrap();
        assert!(store.ledger().is_err());
        assert!(store.append_ledger(row("sid")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The update can be killed anywhere. A task lost here cannot be reached
    /// remotely again, and one taken twice has two numbers.
    #[test]
    fn a_migration_interrupted_anywhere_neither_loses_nor_repeats_a_task() {
        let root = scratch("interrupted");
        let store = upgrading(&root);
        let old = root.join("old");
        let ledger = old.join("dispatched.jsonl");
        for (sid, host) in [("a", "claude"), ("b", "cursor"), ("c", "dsh")] {
            append(&ledger, &old_line(sid, host, "qa"));
        }
        append(&old.join("cursor-b.log"), "old run\n");
        append(&old.join("remote-state.json"), "{}");
        age(&old.join("remote-state.json"), 500);
        let cutover = now() - 500;
        let run = || store.migrate_with(|_| Lineage::default()).unwrap();
        let want = pairs(&[("a", 1), ("b", 2), ("c", 3)]);
        let mark = store.dir.join("migration.json");
        let log = store.dir.join("cursor-b.log");

        // Killed after the log was copied.
        append(&log, "old run\n");
        run();
        assert_eq!(numbered(&store), want);
        assert!(store.cutover_at().unwrap().unwrap().abs_diff(cutover) <= 5);

        // Killed after the rows were written, before the mark. The new CLI
        // has continued that log meanwhile.
        append(&log, "new run\n");
        std::fs::remove_file(&mark).unwrap();
        run();
        assert_eq!(numbered(&store), want);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "old run\nnew run\n");

        // Killed half-way through writing the rows.
        let text = std::fs::read(store.ledger_path()).unwrap();
        std::fs::write(store.ledger_path(), &text[..text.len() / 2]).unwrap();
        std::fs::remove_file(&mark).unwrap();
        run();
        let mut again = numbered(&store);
        again.sort();
        assert_eq!(again, want);

        // And running it with nothing left to do changes nothing.
        let before = std::fs::read(store.ledger_path()).unwrap();
        let marked = std::fs::read(&mark).unwrap();
        run();
        assert_eq!(std::fs::read(store.ledger_path()).unwrap(), before);
        assert_eq!(std::fs::read(&mark).unwrap(), marked);
        // Copied, not moved: rolling back needs the old files.
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 3);
        assert!(old.join("cursor-b.log").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A dispatch begun before the update ends after it, in the old ledger.
    #[test]
    fn a_dispatch_an_old_cli_records_after_the_migration_is_picked_up_once() {
        let root = scratch("late");
        let store = upgrading(&root);
        let ledger = root.join("old/dispatched.jsonl");
        append(&ledger, &old_line("first", "claude", "qa"));
        let run = || store.migrate_with(|_| Lineage::default()).unwrap();
        run();
        let cutover = store.cutover_at().unwrap();
        store.append_ledger(row("new-cli")).unwrap();

        // It writes the line and its break apart; stopped in either place, the
        // row is taken once and nothing after it is skipped.
        let late = old_line("late", "cursor", "qa");
        let (head, tail) = late.split_at(20);
        append(&root.join("old/cursor-late.log"), "late run\n");
        append(&ledger, head);
        run();
        assert_eq!(numbered(&store), pairs(&[("first", 1), ("new-cli", 2)]));
        append(&ledger, tail.trim_end());
        run();
        run();
        // Its turn is still running, and its answer goes to the old name.
        append(&root.join("old/cursor-late.log"), "answer\n");
        append(&ledger, "\n");
        append(&ledger, &old_line("later", "dsh", "qa"));
        run();
        run();
        let want = pairs(&[("first", 1), ("new-cli", 2), ("late", 3), ("later", 4)]);
        assert_eq!(numbered(&store), want);
        let copied = std::fs::read_to_string(store.dir.join("cursor-late.log"));
        assert_eq!(copied.unwrap(), "late run\nanswer\n");
        assert_eq!(
            store.cutover_at().unwrap(),
            cutover,
            "the cutover never moves"
        );
        let rows = store.ledger().unwrap();
        assert_eq!(rows[0].at, 0, "when an old row was dispatched is not known");
        assert!(rows[2].at > 0);

        // The system cleared /tmp, and an old CLI started the file over.
        std::fs::remove_file(&ledger).unwrap();
        run();
        append(
            &ledger,
            &old_line("restarted", "claude", "a-longer-role-than-before"),
        );
        run();
        assert_eq!(numbered(&store)[4], ("restarted".to_owned(), 5));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A copy filed under the wrong task, or a real task filed as a copy,
    /// hides the conversation somebody is looking for.
    #[test]
    fn migrated_copies_name_their_source_and_never_a_guessed_one() {
        let root = scratch("copies");
        let store = upgrading(&root);
        let ledger = root.join("old/dispatched.jsonl");
        append(&ledger, &old_line("source", "claude", "pm"));
        append(&ledger, &old_line("copy", "claude", ""));
        append(&ledger, &old_line("lost", "claude", ""));
        append(&ledger, &old_line("orphan", "claude", ""));
        append(&ledger, &old_line("other", "cursor", ""));
        append(&ledger, &old_line("unsure", "claude", "qa"));
        append(&ledger, &old_line("unread", "claude", ""));
        append(&ledger, &old_line("dispatched", "claude", "qa"));
        let from = |ids: &[&str], sure: bool| Lineage {
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            source: ids.last().filter(|_| sure).map(|id| (*id).to_owned()),
            sure,
        };
        store
            .migrate_with(|sid| match sid {
                "copy" => from(&["root", "source"], true),
                "orphan" => from(&["not-dispatched"], true),
                // It may have more, so which one it came from is not known.
                "unsure" => from(&["root", "source"], false),
                "unread" | "dispatched" => from(&[], false),
                _ => from(&[], true),
            })
            .unwrap();
        let rows = store.ledger().unwrap();
        let sources: Vec<_> = rows.iter().map(|r| r.copy_of.as_deref()).collect();
        assert_eq!(
            sources,
            [
                None,
                Some("source"),
                Some(UNKNOWN_SOURCE),
                Some("not-dispatched"),
                None,
                Some(UNKNOWN_SOURCE),
                Some(UNKNOWN_SOURCE),
                // Its role says so, whatever could not be read.
                None,
            ]
        );
        assert_eq!(rows[1].lineage, ["root", "source"]);
        assert_eq!(rows[5].lineage, ["root", "source"]);
        let shown: Vec<_> = rows
            .iter()
            .map(|r| Task::from_files(&store, r, &rows, &[]).copy_of)
            .collect();
        assert_eq!(
            shown,
            [
                None,
                Some(1),
                Some(0),
                Some(0),
                None,
                Some(0),
                Some(0),
                None
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A plain session is recorded as `plain`, never with no role: an empty
    /// role is how a copy is told, and a copy drops off the page's lists.
    /// Both a row written now and one imported keep it, as `plain`.
    #[test]
    fn a_plain_row_is_its_own_task_and_never_a_copy() {
        let root = scratch("plain");
        let store = upgrading(&root);
        append(
            &root.join("old/dispatched.jsonl"),
            &old_line("imported", "claude", "plain"),
        );
        store
            .migrate_with(|_| Lineage {
                ids: Vec::new(),
                source: None,
                sure: true,
            })
            .unwrap();
        let fresh = LedgerRow::new("fresh", "claude", crate::roles::PLAIN, "/abs", "只回复 ok");
        store.append_ledger(fresh).unwrap();
        let rows = store.ledger().unwrap();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.copy_of, None, "{}", row.session_id);
            let task = Task::from_files(&store, row, &rows, &[]);
            assert_eq!((task.role.as_str(), task.copy_of), ("plain", None));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The ledger is what a remote page may control. One another user left in
    /// the shared `/tmp` would let them add to it.
    #[test]
    fn an_old_directory_others_can_write_is_not_imported() {
        let root = scratch("shared");
        let store = upgrading(&root);
        let old = root.join("old");
        append(
            &old.join("dispatched.jsonl"),
            &old_line("planted", "claude", "pm"),
        );
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = store.migrate_with(|_| Lineage::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(store.ledger().unwrap().is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Tests and second offices isolate themselves with this one variable. One
    /// file kept elsewhere would put their tasks in the real ledger.
    #[test]
    fn a_moved_socket_takes_every_file_with_it() {
        let dir = |socket: Option<&str>, home: Option<&str>| {
            state_dir_from(socket.map(Into::into), home.map(Into::into))
        };
        assert_eq!(
            dir(Some("/x/office.sock"), Some("/home/me")),
            Path::new("/x")
        );
        assert_eq!(dir(Some("office.sock"), Some("/home/me")), Path::new("."));
        for unset in [None, Some("")] {
            assert_eq!(
                dir(unset, Some("/home/me")),
                Path::new("/home/me/.config/agent-office/state")
            );
        }
    }

    /// Nobody knows how far the dead process got. Running it again could
    /// start a second agent on the same task, or send a message twice.
    #[test]
    fn an_interrupted_operation_is_unknown_and_never_runs_again() {
        let dir = scratch("op-interrupted");
        let store = Store::at(&dir);

        // Refused by its checks before `begin`: nothing happened, so the same
        // id may be used once the cause is fixed.
        drop(new_op(&store, OP, OpKind::Dispatch));
        assert!(!store.ops_path().exists());

        let op = new_op(&store, OP, OpKind::Dispatch);
        op.begin(None, None).unwrap();
        drop(op);
        for _ in 0..2 {
            let again = store.start_op(OP, OpKind::Dispatch, "fp").unwrap();
            assert!(matches!(again, OpStart::Interrupted), "{again:?}");
        }
        // The same id in capitals is the same operation.
        let upper = OP.to_uppercase();
        let again = store.start_op(&upper, OpKind::Dispatch, "fp").unwrap();
        assert!(matches!(again, OpStart::Interrupted), "{again:?}");

        let spawned = OP.replace('2', "3");
        let op = new_op(&store, &spawned, OpKind::Dispatch);
        let mut begun = op.begin(None, None).unwrap();
        let run = OpRun {
            pid: 7,
            start: 8,
            log_from: 9,
        };
        begun.spawned("sid", run.clone()).unwrap();
        drop(op);
        let again = store.start_op(&spawned, OpKind::Dispatch, "fp").unwrap();
        assert!(matches!(again, OpStart::Interrupted), "{again:?}");
        let seen = session_ops(&store.ops().unwrap(), "sid");
        assert_eq!(seen.last_run, Some(run));
        assert_eq!(seen.unfinished, [spawned]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A lost answer is asked for again under the same id. It must get what
    /// the first run did, and an id reused for other work must not.
    #[test]
    fn a_finished_operation_answers_with_its_receipt_and_a_reused_id_is_refused() {
        let dir = scratch("op-replay");
        let store = Store::at(&dir);
        let op = new_op(&store, OP, OpKind::Say);
        let retry = Store::at(&dir);
        let busy = retry.start_op(OP, OpKind::Say, "fp").unwrap();
        assert!(matches!(busy, OpStart::Running), "{busy:?}");

        let receipt = serde_json::json!({"ok": false, "code": "busy", "replayed": false});
        let begun = op.begin(Some("sid"), None).unwrap();
        begun.end(None, vec!["copy".into()], &receipt).unwrap();
        drop(op);
        match store.start_op(OP, OpKind::Say, "fp").unwrap() {
            OpStart::Replayed(got) => {
                assert_eq!(got["replayed"], true);
                assert_eq!(
                    (&got["ok"], &got["code"]),
                    (&receipt["ok"], &receipt["code"])
                );
            }
            other => panic!("{other:?}"),
        }
        let other = store.start_op(OP, OpKind::Say, "another").unwrap();
        assert!(matches!(other, OpStart::Conflict), "{other:?}");

        let wire: Vec<Value> = read_jsonl(&store.ops_path()).unwrap();
        assert_eq!(wire.len(), 2, "answering again wrote to the journal");
        assert_eq!(
            (&wire[0]["phase"], &wire[1]["phase"]),
            (&"begin".into(), &"end".into())
        );
        assert_eq!(
            (&wire[1]["kind"], &wire[1]["copies"][0]),
            (&"say".into(), &"copy".into())
        );
        assert_eq!(wire[1]["session_id"], "sid");
        assert_ne!(
            fingerprint(OpKind::Say, "claude", "pm", "/a", "sid", "x"),
            fingerprint(OpKind::Say, "claude", "pm", "/a", "sid", "y"),
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two operations on one session would stop and wake it under each other.
    #[test]
    fn one_session_takes_one_operation_at_a_time() {
        let dir = scratch("session-lock");
        let store = Store::at(&dir);
        let other = OP.replace('2', "3");
        let (a, b) = (
            new_op(&store, OP, OpKind::Say),
            new_op(&store, &other, OpKind::Stop),
        );
        let wait = Duration::from_millis(30);
        let held = a.lock_session("sid", wait).unwrap();
        assert!(held.is_some());
        assert!(b.lock_session("sid", wait).unwrap().is_none());
        assert!(b.lock_session("sid-2", wait).unwrap().is_some());
        assert!(
            b.lock_session("../sid", wait).is_err(),
            "an id is a file name"
        );
        drop(held);
        assert!(b.lock_session("sid", wait).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A Cursor turn runs for minutes after its CLI has gone. If it inherited
    /// the lock, the session could not be stopped until the turn was over.
    #[test]
    fn a_started_child_does_not_keep_the_lock() {
        let dir = scratch("inherit");
        let path = dir.join("locks/session-sid.lock");
        let lock = acquire(&path, Duration::ZERO, false).unwrap().unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        drop(lock);
        let again = acquire(&path, Duration::ZERO, false).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(again.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A crash mid-write must cost that one row. Cut inside a character, it
    /// would otherwise make the whole file unreadable as text.
    #[test]
    fn a_torn_last_line_does_not_spoil_the_rows_after_it() {
        let dir = scratch("torn");
        let store = Store::at(&dir);
        store.append_ledger(row("before")).unwrap();
        let mut torn = old_line("torn", "claude", "qa").into_bytes();
        let cut = torn.iter().rposition(|b| *b >= 0x80).unwrap();
        torn.truncate(cut);
        assert!(std::str::from_utf8(&torn).is_err());
        let mut file = File::options()
            .append(true)
            .open(store.ledger_path())
            .unwrap();
        file.write_all(&torn).unwrap();
        assert_eq!(numbered(&store), pairs(&[("before", 1)]));
        store.append_ledger(row("after")).unwrap();
        assert_eq!(numbered(&store), pairs(&[("before", 1), ("after", 2)]));

        std::fs::write(store.ops_path(), &torn).unwrap();
        let op = new_op(&store, OP, OpKind::Stop);
        op.begin(Some("sid"), None).unwrap();
        assert_eq!(store.ops().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `none` invites a resend, so it has to be true, and asking must not
    /// leave anything behind that a later request could trip over.
    #[test]
    fn asking_about_an_operation_that_never_arrived_leaves_no_trace() {
        let dir = scratch("status-none");
        let store = Store::at(&dir.join("state"));
        assert_eq!(store.op_status(OP).unwrap(), (OpState::None, None));
        assert!(!dir.join("state").exists(), "a query created files");
        assert!(store.op_status("../x").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// While its process lives, an operation may still act: `unknown` would
    /// have somebody clean up after it, and `none` would run it twice.
    #[test]
    fn a_held_operation_is_running_at_every_step() {
        let dir = scratch("status-running");
        let store = Store::at(&dir);
        let op = new_op(&store, OP, OpKind::Say);
        // However long ago it took the lock.
        age(&store.op_lock_path(OP).unwrap(), 600);
        assert_eq!(store.op_status(OP).unwrap(), (OpState::Running, None));
        assert!(!store.ops_path().exists(), "a query wrote to the journal");
        op.begin(Some("sid"), None).unwrap();
        let begun = std::fs::read(store.ops_path()).unwrap();
        assert_eq!(store.op_status(OP).unwrap(), (OpState::Running, None));
        assert_eq!(std::fs::read(store.ops_path()).unwrap(), begun);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Its process died after it was allowed to act, and only a person can
    /// tell how far it got. Still so once its lock file is cleaned up.
    #[test]
    fn an_operation_with_only_a_begin_is_unknown() {
        let dir = scratch("status-unknown");
        let store = Store::at(&dir);
        let op = new_op(&store, OP, OpKind::Say);
        op.begin(Some("sid"), None).unwrap();
        drop(op);
        age(&store.op_lock_path(OP).unwrap(), OP_SETTLE.as_secs() + 1);
        assert_eq!(store.op_status(OP).unwrap(), (OpState::Unknown, None));
        std::fs::remove_file(store.op_lock_path(OP).unwrap()).unwrap();
        assert_eq!(store.op_status(OP).unwrap(), (OpState::Unknown, None));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The page shows this receipt as what happened, so it is the first one,
    /// unmarked: asking is not a replay.
    #[test]
    fn a_finished_operation_is_done_with_its_own_receipt() {
        let dir = scratch("status-done");
        let store = Store::at(&dir);
        let receipt = serde_json::json!({"ok": true, "replayed": false, "task": 17});
        let op = new_op(&store, OP, OpKind::Say);
        let begun = op.begin(Some("sid"), None).unwrap();
        begun.end(None, vec![], &receipt).unwrap();
        // Its process has the lock a moment longer; the outcome is settled.
        assert_eq!(
            store.op_status(OP).unwrap(),
            (OpState::Done, Some(receipt.clone()))
        );
        drop(op);
        let asked = store.op_status(&OP.to_uppercase()).unwrap();
        assert_eq!(asked, (OpState::Done, Some(receipt)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The page asks while the request may still be on its way. Told `none`
    /// for one that has started, it offers to send it again; and the question
    /// itself must never be why the operation is turned away.
    #[test]
    fn asking_during_an_operation_neither_denies_nor_disturbs_it() {
        let dir = scratch("status-race");
        let store = Store::at(&dir);
        for round in 0..20 {
            let id = format!("{OP:.24}{round:012}");
            let (held, over) = (AtomicBool::new(false), AtomicBool::new(false));
            std::thread::scope(|s| {
                for _ in 0..3 {
                    s.spawn(|| {
                        let store = Store::at(&dir);
                        let mut started = false;
                        while !over.load(Ordering::SeqCst) {
                            started |= held.load(Ordering::SeqCst);
                            let (state, _) = store.op_status(&id).unwrap();
                            assert!(!started || state != OpState::None, "{id} was denied");
                            assert_ne!(state, OpState::Unknown, "{id} is alive");
                            started |= state != OpState::None;
                        }
                    });
                }
                // Set however this ends, or a failure would hang the scope.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let op = new_op(&store, &id, OpKind::Say);
                    held.store(true, Ordering::SeqCst);
                    let begun = op.begin(Some("sid"), None).unwrap();
                    let receipt = serde_json::json!({"ok": true});
                    begun.end(None, vec![], &receipt).unwrap();
                }));
                over.store(true, Ordering::SeqCst);
                ran.unwrap();
            });
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The narrow case: an operation is waiting for a query's own lock, with
    /// nothing in the journal yet. A second query has to see it coming, and
    /// the operation has to go through once the first is done.
    #[test]
    fn an_operation_waiting_on_a_query_is_running_and_then_goes_ahead() {
        let dir = scratch("status-wait");
        let store = Store::at(&dir);
        drop(new_op(&store, OP, OpKind::Say));
        let path = store.op_lock_path(OP).unwrap();
        let was = OP_SETTLE.as_secs() + 60;
        age(&path, was);
        assert_eq!(
            store.op_status(OP).unwrap(),
            (OpState::None, None),
            "an attempt refused before it began, long ago"
        );

        let query = File::open(&path).unwrap();
        query.try_lock_shared().unwrap();
        std::thread::scope(|s| {
            let waiting = s.spawn(|| drop(new_op(&store, OP, OpKind::Say)));
            let stamped = || {
                path.metadata()
                    .unwrap()
                    .modified()
                    .unwrap()
                    .elapsed()
                    .unwrap()
            };
            let start = Instant::now();
            while stamped().as_secs() >= was && start.elapsed() < OP_WAIT {
                std::thread::sleep(Duration::from_millis(1));
            }
            let seen = Store::at(&dir).op_status(OP);
            query.unlock().unwrap();
            waiting.join().unwrap();
            assert_eq!(seen.unwrap(), (OpState::Running, None));
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn op_row(id: &str, sid: &str, kind: OpKind, phase: OpPhase, at: u64) -> OpRow {
        OpRow {
            v: 1,
            at,
            op_id: id.into(),
            kind,
            phase,
            session_id: Some(sid.into()),
            fp: "fp".into(),
            run: None,
            before: None,
            copies: vec![],
            receipt: (phase == OpPhase::End).then(|| serde_json::json!({"ok": true})),
        }
    }

    /// An archived task is out of the list. Only an operation that worked may
    /// change that: a failed `finish` would hide one that is still running.
    #[test]
    fn only_a_successful_operation_changes_what_is_archived() {
        use OpKind::{Finish, Redirect, Say, Stop, Unarchive};
        let end = |kind, at, ok: bool| {
            let mut row = op_row("x", "sid", kind, OpPhase::End, at);
            row.receipt = Some(serde_json::json!({ "ok": ok }));
            row
        };
        let archived = |rows: &[OpRow]| session_ops(rows, "sid").archived_at;
        assert_eq!(archived(&[end(Finish, 1, false)]), None);
        assert_eq!(archived(&[end(Finish, 1, true)]), Some(1));
        assert_eq!(
            archived(&[end(Finish, 1, true), end(Stop, 2, true)]),
            Some(1)
        );
        assert_eq!(
            session_ops(&[end(Finish, 1, true)], "other").archived_at,
            None
        );
        for back in [Say, Redirect, Unarchive] {
            let rows = |ok| [end(Finish, 1, true), end(back, 2, ok)];
            assert_eq!(archived(&rows(true)), None, "{back:?}");
            assert_eq!(archived(&rows(false)), Some(1), "{back:?} failed");
        }
    }

    /// Compaction is the only thing that deletes records. A number used again
    /// names the wrong task, an operation that lost its `end` reads as
    /// interrupted, and a forgotten `finish` brings a task back.
    #[test]
    fn compaction_keeps_every_record_something_still_depends_on() {
        use OpKind::{Finish, Say};
        use OpPhase::{Begin, End, Spawned};
        let dir = scratch("compact");
        let store = Store::at(&dir);
        let now = 1_800_000_000;
        let ago = |days: u64| now - days * DAY;
        let mut cursor = row("gone");
        cursor.host = "cursor".into();
        store.append_ledger(cursor).unwrap();
        for sid in ["open", "recent", "resumed", "unsure", "last"] {
            store.append_ledger(row(sid)).unwrap();
        }
        let written = |row: &LedgerRow| match row.session_id.as_str() {
            "resumed" => Ok(Some(UNIX_EPOCH + Duration::from_secs(ago(5)))),
            "unsure" => Err(io::ErrorKind::PermissionDenied.into()),
            _ => Ok(Some(UNIX_EPOCH + Duration::from_secs(ago(101)))),
        };
        append(&store.dir.join("cursor-gone.log"), "x");
        append(&store.ledger_path(), "{torn\n");
        let mut spawned = op_row("run", "open", Say, Spawned, ago(60));
        spawned.run = Some(OpRun {
            pid: 1,
            start: 2,
            log_from: 3,
        });
        let ops = [
            op_row("old", "open", Say, Begin, ago(70)),
            op_row("old", "open", Say, End, ago(70)),
            op_row("run", "open", Say, Begin, ago(60)),
            spawned,
            op_row("run", "open", Say, End, ago(60)),
            op_row("back", "open", Say, Begin, ago(50)),
            op_row("back", "open", Say, End, ago(50)),
            op_row("cut", "open", Say, Begin, ago(50)),
            op_row("gone", "gone", Finish, End, ago(100)),
            op_row("recent", "recent", Finish, End, ago(80)),
            op_row("resumed", "resumed", Finish, End, ago(100)),
            op_row("unsure", "unsure", Finish, End, ago(100)),
            op_row("last", "last", Finish, End, ago(100)),
        ];
        append_jsonl(&store.ops_path(), &ops, false).unwrap();
        let events = dir.join("events.jsonl");
        let event = |seq: u64, at: u64| serde_json::json!({"seq": seq, "at": at});
        append_jsonl(&events, &[event(1, ago(50)), event(2, ago(40))], false).unwrap();

        // A finishing operation may be about to bring its session back.
        let op = new_op(&store, OP, Say);
        let held = op.lock_session("gone", Duration::ZERO).unwrap();
        store.compact_with(now, written).unwrap();
        assert_eq!(store.ledger().unwrap().len(), 6);
        assert!(store.dir.join("cursor-gone.log").exists());
        drop(held);
        drop(op);

        store.compact_with(now, written).unwrap();
        assert_eq!(
            numbered(&store),
            pairs(&[
                ("open", 2),
                ("recent", 3),
                ("resumed", 4),
                ("unsure", 5),
                ("last", 6),
            ])
        );
        assert!(!store.dir.join("cursor-gone.log").exists());
        let text = std::fs::read_to_string(store.ledger_path()).unwrap();
        assert!(
            text.contains("{torn"),
            "compaction lost what it could not read"
        );
        assert_eq!(store.append_ledger(row("next")).unwrap().task_ref, 7);
        let kept = store.ops().unwrap();
        let mut ids: Vec<&str> = kept.iter().map(|r| r.op_id.as_str()).collect();
        ids.dedup();
        assert_eq!(
            ids,
            [
                "run", "back", "cut", "gone", "recent", "resumed", "unsure", "last"
            ]
        );
        assert_eq!(kept.iter().filter(|r| r.op_id == "run").count(), 3);
        assert_eq!(session_ops(&kept, "open").unfinished, ["cut"]);
        let left: Vec<Value> = read_jsonl(&events).unwrap();
        assert_eq!(left, [event(2, ago(40))], "the next seq counts up from it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Removing a lock file somebody holds, or has opened and is about to
    /// lock, would let a second process run the same operation.
    #[test]
    fn cleaning_up_lock_files_never_lets_two_processes_hold_one() {
        let dir = scratch("clean-locks");
        let store = Store::at(&dir);
        let op = new_op(&store, OP, OpKind::Say);
        let path = store.op_lock_path(OP).unwrap();
        let session = store.lock_path("session-sid");
        drop(store.lock_session("sid", Duration::ZERO).unwrap());
        age(&path, 2 * DAY);
        age(&session, 2 * DAY);
        store.remove_old_op_locks().unwrap();
        assert!(path.exists(), "a held lock file was removed");
        drop(op);

        let opened = open_lock(&path).unwrap();
        store.remove_old_op_locks().unwrap();
        assert!(!path.exists());
        assert!(session.exists(), "session locks are never removed");
        opened.try_lock().unwrap();
        assert!(!still_at(&opened, &path).unwrap());
        let held = new_op(&store, OP, OpKind::Say);
        assert!(!still_at(&opened, &path).unwrap());
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The receipt of a message waiting on a sibling, and what it looks like
    /// to everyone who reads it.
    fn queued_receipt(id: &str, sid: &str) -> Receipt {
        let other = Other {
            task: Some(3),
            session_id: "sibling".into(),
            title: "改页面".into(),
        };
        let idle = Final {
            run: RunState::Idle,
            archived: false,
            pid: None,
            cli_state: None,
            verified_by: VerifiedBy::ClaudeAgents,
            checked_at: 5,
            leftover: vec![],
            note: None,
        };
        Receipt::queued(id, &row(sid), BlockedBy::SiblingBusy, Some(other), idle)
    }

    fn queue(store: &Store, id: &str, sid: &str, text: &str) -> bool {
        let question = Some("q".to_owned());
        let receipt = queued_receipt(id, sid);
        new_op(store, id, OpKind::Say)
            .queue(sid, text, Some("t1".into()), question, &receipt)
            .unwrap()
    }

    fn delivery<'a>(store: &'a Store, id: &str) -> Delivery<'a> {
        match store.start_delivery(id).unwrap() {
            DeliverStart::Ready(delivery) => delivery,
            other => panic!("{id} cannot be sent: {other:?}"),
        }
    }

    /// "Queued" is a promise that the message will be sent, once. At each
    /// place a crash can fall, the next process has to keep it, or say it does
    /// not know. Each step leaves the files as a crash right after it would.
    #[test]
    fn a_crash_at_any_step_of_a_queued_message_neither_loses_nor_resends_it() {
        let dir = scratch("queue-crash");
        let store = Store::at(&dir);
        let status = || {
            let lock = store.op_lock_path(OP).unwrap();
            age(&lock, OP_SETTLE.as_secs() + 1);
            store.op_status(OP).unwrap()
        };

        // After the text: nobody was told it is queued, so a retry starts over.
        let op = new_op(&store, OP, OpKind::Say);
        let message = QueuedMessage {
            v: 1,
            op_id: OP.into(),
            session_id: "sid".into(),
            text: "第一次".into(),
            turn_key: None,
            question_key: None,
        };
        store.write_body(&message).unwrap();
        drop(op);
        assert_eq!(status(), (OpState::None, None));
        let none = store.start_delivery(OP).unwrap();
        assert!(matches!(none, DeliverStart::NotQueued), "{none:?}");

        // After `queued`: the same text waits for any later process, and a
        // retry of the request is answered, not run.
        assert!(queue(&store, OP, "sid", "再跑一次"));
        let wire = serde_json::to_value(queued_receipt(OP, "sid")).unwrap();
        assert_eq!((&wire["ok"], &wire["queued"]), (&true.into(), &true.into()));
        assert_eq!((&wire["op"], &wire["op_id"]), (&"say".into(), &OP.into()));
        assert_eq!(wire["blocked_by"], "sibling_busy");
        assert_eq!(
            wire["other"],
            serde_json::json!({"task": 3, "session_id": "sibling", "title": "改页面"})
        );
        let alone = Receipt {
            other: Some(None),
            ..queued_receipt(OP, "sid")
        };
        let alone = serde_json::to_value(alone).unwrap();
        assert_eq!(alone.get("other"), Some(&Value::Null), "null, not missing");
        assert_eq!(status(), (OpState::Queued, Some(wire)));
        match store.start_op(OP, OpKind::Say, "fp").unwrap() {
            OpStart::Queued(receipt) => {
                assert_eq!(
                    (&receipt["queued"], &receipt["replayed"]),
                    (&true.into(), &true.into())
                );
            }
            other => panic!("{other:?}"),
        }
        let other = store.start_op(OP, OpKind::Say, "another").unwrap();
        assert!(matches!(other, OpStart::Conflict), "{other:?}");
        // A delivery that could not go ahead, or died checking, changes nothing.
        drop(delivery(&store, OP));
        let found = delivery(&Store::at(&dir), OP).message;
        assert_eq!(found.text, "再跑一次");
        assert_eq!(found.turn_key.as_deref(), Some("t1"));
        assert_eq!(found.question_key.as_deref(), Some("q"));
        let body = store.body_path(OP);
        assert_eq!(crate::atomic::tests::mode(&body), 0o600);
        assert_eq!(crate::atomic::tests::mode(body.parent().unwrap()), 0o700);

        // After `begin`: it may have been sent. Never again, on any path.
        let sending = delivery(&store, OP);
        assert!(sending.begin(None).unwrap().is_some());
        assert_eq!(store.op_status(OP).unwrap(), (OpState::Running, None));
        drop(sending);
        assert_eq!(status(), (OpState::Unknown, None));
        let again = store.start_op(OP, OpKind::Say, "fp").unwrap();
        assert!(matches!(again, OpStart::Interrupted), "{again:?}");
        let again = store.start_delivery(OP).unwrap();
        assert!(matches!(again, DeliverStart::NotQueued), "{again:?}");
        assert!(
            body.exists(),
            "its text goes only once the outcome is known"
        );
        let seen = session_ops(&store.ops().unwrap(), "sid");
        assert_eq!((seen.queued, seen.unfinished), (None, vec![OP.to_owned()]));

        // After `end`, before its text is removed: the outcome stands, and the
        // text goes the next time the window starts.
        let done = OP.replace('2', "3");
        assert!(queue(&store, &done, "sid", "第二条"));
        let text = std::fs::read(store.body_path(&done)).unwrap();
        let sending = delivery(&store, &done);
        let receipt = serde_json::json!({"ok": true, "op": "say"});
        let begun = sending.begin(None).unwrap().unwrap();
        begun.end(None, vec![], &receipt).unwrap();
        drop(sending);
        assert!(!store.body_path(&done).exists());
        std::fs::write(store.body_path(&done), text).unwrap();
        assert_eq!(
            store.op_status(&done).unwrap(),
            (OpState::Done, Some(receipt))
        );
        let again = store.start_delivery(&done).unwrap();
        assert!(matches!(again, DeliverStart::NotQueued), "{again:?}");
        store.compact_with(now(), |_| Ok(None)).unwrap();
        assert!(!store.body_path(&done).exists());
        assert!(body.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A message can wait for weeks behind a long task. Housekeeping that took
    /// its row, its text or its session would break the promise silently.
    #[test]
    fn housekeeping_never_takes_a_message_still_waiting() {
        let dir = scratch("queue-compact");
        let store = Store::at(&dir);
        store.append_ledger(row("sid")).unwrap();
        store.append_ledger(row("newer")).unwrap();
        let finish = op_row("f", "sid", OpKind::Finish, OpPhase::End, 1);
        store.append_op(&finish).unwrap();
        assert!(queue(&store, OP, "sid", "再跑一次"));
        // Written by a crash before `queued`, and by one whose row was torn.
        let (orphan, torn) = (OP.replace('2', "3"), OP.replace('2', "4"));
        for id in [&orphan, &torn] {
            std::fs::copy(store.body_path(OP), store.body_path(id)).unwrap();
        }
        append(&store.ops_path(), &format!("{{\"op_id\":\"{torn}\",\"pha"));
        let bodies = || [OP, &orphan, &torn].map(|id| store.body_path(id).exists());

        store.compact_with(now(), |_| Ok(None)).unwrap();
        assert_eq!(bodies(), [true; 3], "that one may be about to be queued");
        for id in [OP, &orphan, &torn] {
            age(&store.body_path(id), 400 * DAY);
        }
        age(&store.op_lock_path(OP).unwrap(), 400 * DAY);
        store.compact_with(now() + 400 * DAY, |_| Ok(None)).unwrap();

        assert_eq!(bodies(), [true, false, true]);
        assert_eq!(numbered(&store), pairs(&[("sid", 1), ("newer", 2)]));
        assert_eq!(store.op_status(OP).unwrap().0, OpState::Queued);
        assert_eq!(delivery(&store, OP).message.text, "再跑一次");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A second message would be sent on top of the answer to the first, which
    /// its writer never saw. And two requests can arrive at once.
    #[test]
    fn a_session_keeps_one_waiting_message() {
        let dir = scratch("queue-full");
        let kept: Vec<String> = std::thread::scope(|s| {
            let tries: Vec<_> = (0..6)
                .map(|n| {
                    let (store, id) = (Store::at(&dir), format!("{OP:.24}{n:012}"));
                    s.spawn(move || queue(&store, &id, "sid", &id).then_some(id))
                })
                .collect();
            tries
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect()
        });
        let store = Store::at(&dir);
        assert_eq!(kept.len(), 1, "{kept:?}");
        let bodies = std::fs::read_dir(dir.join("queue")).unwrap().count();
        assert_eq!(bodies, 1, "a refused message left its text behind");
        assert_eq!(store.op_status(&kept[0]).unwrap().0, OpState::Queued);
        assert!(queue(&store, OP, "another", "各排各的"));

        // Its session can have another once this one is out of the way.
        let stale = Receipt::failure("say", Some(&kept[0]), Some(&row("sid")), Code::Stale, "x");
        assert!(delivery(&store, &kept[0]).end_unsent(&stale).unwrap());
        let (state, receipt) = store.op_status(&kept[0]).unwrap();
        let receipt = receipt.unwrap();
        assert_eq!((state, &receipt["code"]), (OpState::Done, &"stale".into()));
        assert_eq!(receipt["retry"], "new_op");
        assert!(!store.body_path(&kept[0]).exists());
        assert!(queue(&store, &OP.replace('2', "3"), "sid", "下一条"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// "Cancelled" and then delivered starts an agent somebody just stopped. A
    /// stop holds the session while it cancels, and a delivery holds its
    /// operation while it waits for the session: neither may block the other.
    #[test]
    fn cancelling_and_sending_have_exactly_one_winner() {
        let dir = scratch("queue-race");
        let store = Store::at(&dir);
        for n in 0..20 {
            let (id, sid) = (format!("{OP:.24}{n:012}"), format!("sid-{n}"));
            assert!(queue(&store, &id, &sid, "x"));
            assert_eq!(
                store.cancel_queued(&row("another"), &id).unwrap(),
                Cancelled::NotQueued,
                "a session can only cancel its own"
            );
            let sending = delivery(&store, &id);
            let (cancelled, sent) = std::thread::scope(|s| {
                let cancel = s.spawn(|| store.cancel_queued(&row(&sid), &id).unwrap());
                let sent = sending.begin(None).unwrap().is_some();
                (cancel.join().unwrap(), sent)
            });
            let want = if sent {
                Cancelled::AlreadySent
            } else {
                Cancelled::Yes
            };
            assert_eq!(cancelled, want);
            // What is on disk agrees with what both were told.
            let seen = session_ops(&store.ops().unwrap(), &sid);
            assert_eq!(
                (seen.queued, seen.unfinished.len()),
                (None, usize::from(sent))
            );
        }

        // The lock order that would deadlock if cancelling took the operation.
        assert!(queue(&store, OP, "sid", "x"));
        let stop = OP.replace('2', "3");
        let stop = new_op(&store, &stop, OpKind::Stop);
        let _session = stop.lock_session("sid", Duration::ZERO).unwrap().unwrap();
        let sending = delivery(&store, OP);
        let blocked = sending.op.lock_session("sid", Duration::ZERO).unwrap();
        assert!(blocked.is_none());
        let cancelled = store.cancel_queued(&row("sid"), OP).unwrap();
        assert_eq!(cancelled, Cancelled::Yes);
        assert!(sending.begin(None).unwrap().is_none());
        let stale = Receipt::failure("say", Some(OP), Some(&row("sid")), Code::Stale, "x");
        assert!(!sending.end_unsent(&stale).unwrap());
        assert_eq!(
            store.cancel_queued(&row("sid"), OP).unwrap(),
            Cancelled::NotQueued
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The page shows this after a reload, with its cancel button, so a text
    /// that cannot be read must not hide the message. It must not send one
    /// either: what would be sent is unknown.
    #[test]
    fn a_waiting_message_is_shown_on_its_task_even_if_its_text_is_lost() {
        let dir = scratch("queue-view");
        let store = Store::at(&dir);
        store.append_ledger(row("sid")).unwrap();
        assert!(queue(&store, OP, "sid", &"好".repeat(300)));
        let shown = || {
            let (rows, ops) = (store.ledger().unwrap(), store.ops().unwrap());
            Task::from_files(&store, &rows[0], &rows, &ops).queued
        };
        let queued = shown().unwrap();
        assert_eq!(
            (queued.op_id.as_str(), queued.text.chars().count()),
            (OP, QUEUED_CHARS)
        );
        assert_eq!(queued.blocked_by, BlockedBy::SiblingBusy);
        assert_eq!(queued.other.unwrap().session_id, "sibling");

        std::fs::write(store.body_path(OP), "{").unwrap();
        assert_eq!(shown().unwrap().text, "");
        assert!(store.start_delivery(OP).is_err());
        assert_eq!(store.op_status(OP).unwrap().0, OpState::Queued);
        let cancelled = store.cancel_queued(&row("sid"), OP).unwrap();
        assert_eq!(cancelled, Cancelled::Yes);
        assert_eq!(shown(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Asked about later, a cancelled message ends like any finished one. Read
    /// as delivered, its sender would wait for an answer that never comes; and
    /// a late retry under its id must not send it either.
    #[test]
    fn a_cancelled_message_is_done_and_never_reads_as_delivered() {
        let dir = scratch("queue-cancelled");
        let store = Store::at(&dir);
        let task = store.append_ledger(row("sid")).unwrap();
        let finish = op_row("f", "sid", OpKind::Finish, OpPhase::End, 1);
        store.append_op(&finish).unwrap();
        assert!(queue(&store, OP, "sid", "再跑一次"));
        let cancelled = store.cancel_queued(&task, &OP.to_uppercase()).unwrap();
        assert_eq!(cancelled, Cancelled::Yes);

        let want = serde_json::json!({
            "ok": false, "op": "say", "op_id": OP, "task": 1, "session_id": "sid",
            "queued": false, "code": "cancelled", "error": "排队的消息已取消，没有送达",
            "retry": "new_op", "sent": false, "final": null,
        });
        assert_eq!(
            store.op_status(OP).unwrap(),
            (OpState::Done, Some(want.clone()))
        );
        match store.start_op(OP, OpKind::Say, "fp").unwrap() {
            OpStart::Replayed(got) => {
                assert_eq!((&got["ok"], &got["code"]), (&want["ok"], &want["code"]));
            }
            other => panic!("{other:?}"),
        }
        let again = store.start_delivery(OP).unwrap();
        assert!(matches!(again, DeliverStart::NotQueued), "{again:?}");
        assert!(!store.body_path(OP).exists());
        let seen = session_ops(&store.ops().unwrap(), "sid");
        assert_eq!(seen.queued, None);
        assert_eq!(seen.archived_at, Some(1), "nothing was said to the session");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Once it has stopped, nothing else can say which commands were its own
    /// or whether its subagents had finished. A crash right after the stop has
    /// to leave it all, and a field that could not be read must stay unknown.
    #[test]
    fn what_a_session_was_before_a_stop_survives_the_process_that_stopped_it() {
        let dir = scratch("before-stop");
        let store = Store::at(&dir);
        let before = StopSnapshot {
            status: Some("idle".into()),
            state: Some("blocked".into()),
            pid: Some(7),
            start: Some(8),
            turn_key: Some("t1".into()),
            question_key: Some("q".into()),
            transcript_at: Some(4096),
            descendants: Some(vec![ProcessId { pid: 9, start: 10 }]),
            unfinished_agents: Some(true),
            settling: Some(true),
        };
        let op = new_op(&store, OP, OpKind::Stop);
        op.begin(Some("sid"), Some(before.clone())).unwrap();
        drop(op);
        let wire: Vec<Value> = read_jsonl(&store.ops_path()).unwrap();
        assert_eq!(
            wire.len(),
            1,
            "there is no moment with one and not the other"
        );
        let seen = session_ops(&Store::at(&dir).ops().unwrap(), "sid");
        assert_eq!(seen.before_stop, Some(before));
        assert_eq!(seen.unfinished, [OP]);

        // A delivery stops the session before it wakes it, too.
        assert!(queue(&store, &OP.replace('2', "3"), "other", "x"));
        let unread = StopSnapshot::default();
        let sending = delivery(&store, &OP.replace('2', "3"));
        assert!(sending.begin(Some(unread.clone())).unwrap().is_some());
        let seen = session_ops(&store.ops().unwrap(), "other");
        assert_eq!(seen.before_stop, Some(unread));
        let none: StopSnapshot = serde_json::from_str(r#"{"descendants":[]}"#).unwrap();
        assert_eq!(none.descendants, Some(vec![]), "none is not unknown");
        assert_eq!(none.unfinished_agents, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Waking such a session runs its old subagents' commands a second time.
    /// The warning has to last until a message got through, through failures
    /// and compaction, and must not come back afterwards.
    #[test]
    fn a_stop_warns_about_resuming_agents_until_a_message_gets_through() {
        use OpKind::{Finish, Redirect, Say, Stop, Unarchive};
        use OpPhase::{Begin, End};
        let begin = |id: &str, kind, agents| {
            let mut row = op_row(id, "sid", kind, Begin, 1);
            row.before = Some(StopSnapshot {
                unfinished_agents: agents,
                ..StopSnapshot::default()
            });
            row
        };
        let end = |id: &str, kind, ok: bool| {
            let mut row = op_row(id, "sid", kind, End, 1);
            row.receipt = Some(serde_json::json!({ "ok": ok }));
            row
        };
        let warns = |rows: &[OpRow]| session_ops(rows, "sid").resumes_agents();
        assert!(!warns(&[]));
        assert!(!warns(&[begin("a", Stop, Some(false))]));
        assert!(warns(&[begin("a", Stop, None)]), "unknown is not none");

        let mut rows = vec![begin("a", Stop, Some(true))];
        assert!(warns(&rows), "it died after the stop");
        rows.push(end("a", Stop, true));
        // Neither of these stopped it, so neither has anything to add.
        rows.extend([end("b", Finish, true), end("c", Unarchive, true)]);
        rows.push(end("d", Say, false));
        assert!(warns(&rows));
        rows.push(end("e", Say, true));
        assert!(!warns(&rows));
        rows.extend([begin("f", Redirect, Some(true)), end("f", Redirect, false)]);
        assert!(warns(&rows), "stopped, and the message did not get through");
        rows.push(end("g", Redirect, true));
        assert!(!warns(&rows));

        let dir = scratch("resumes");
        let store = Store::at(&dir);
        let task = store.append_ledger(row("sid")).unwrap();
        let shown = || {
            let ops = store.ops().unwrap();
            Task::from_files(&store, &task, &[], &ops).resumes_agents
        };
        let later = 400 * DAY;
        let stopped = [begin("a", Stop, Some(true)), end("a", Stop, true)];
        append_jsonl(&store.ops_path(), &stopped, false).unwrap();
        store.compact_with(later, |_| Ok(None)).unwrap();
        assert!(shown(), "compaction lost the warning");
        // Never finished, so never dropped; woken after it, then unarchived.
        let woken = [
            begin("cut", Redirect, Some(true)),
            end("e", Say, true),
            end("c", Unarchive, true),
        ];
        append_jsonl(&store.ops_path(), &woken, false).unwrap();
        store.compact_with(later, |_| Ok(None)).unwrap();
        assert!(!shown(), "compaction brought the warning back");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
