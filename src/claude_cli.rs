//! What the `claude` command and its transcripts say about background
//! sessions. Every command here has a deadline: a hung one would hold the
//! operation's locks, or leave the window without its answer.

use std::collections::HashMap;
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

/// `claude --bg` prints `backgrounded · <short id> · <name>`.
pub(crate) fn bg_short_id(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|l| {
        let id = l
            .trim()
            .strip_prefix("backgrounded · ")?
            .split(' ')
            .next()?;
        (!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit())).then(|| id.to_owned())
    })
}

/// The full session id of the background session `short` names, from
/// `claude agents --json --all`: hooks and transcripts use the full one.
pub(crate) fn bg_session_id(agents_json: &str, short: &str) -> Option<String> {
    let list: Vec<serde_json::Value> = serde_json::from_str(agents_json).ok()?;
    list.iter()
        .find(|a| a["id"].as_str() == Some(short))
        .and_then(|a| a["sessionId"].as_str())
        .map(str::to_owned)
}

/// One row of `claude agents --json --all`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    /// The short id `claude stop` takes; an interactive session has none.
    pub id: Option<String>,
    pub session_id: String,
    /// `background` or `interactive`. Anything but `background` is not ours
    /// to stop.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub status: Field<String>,
    #[serde(default)]
    pub waiting_for: Field<String>,
    #[serde(default)]
    pub state: Field<String>,
    #[serde(default, deserialize_with = "positive")]
    pub pid: Field<i32>,
}

/// A value the CLI may leave out. One it gave in a form this build cannot read
/// is kept apart: read as left out, a running session would have no process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Field<T> {
    /// Left out, or null.
    #[default]
    Missing,
    Is(T),
    /// Not known. Whatever depends on it is refused.
    Unreadable,
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        Ok(if value.is_null() {
            Self::Missing
        } else {
            serde_json::from_value(value).map_or(Self::Unreadable, Self::Is)
        })
    }
}

/// Zero and below name process groups, not a process.
fn positive<'de, D: Deserializer<'de>>(d: D) -> Result<Field<i32>, D::Error> {
    Ok(match Field::deserialize(d)? {
        Field::Is(pid) if pid <= 0 => Field::Unreadable,
        pid => pid,
    })
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug)]
pub enum RunError {
    /// It never started.
    Spawn(std::io::Error),
    /// It did start, so its effect is unknown.
    Wait(std::io::Error),
    /// Killed at the deadline, so its effect is unknown; what it had said.
    TimedOut { stdout: String, stderr: String },
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "启动 claude 失败：{e}"),
            Self::Wait(e) => write!(f, "等待 claude 失败：{e}"),
            Self::TimedOut { .. } => write!(f, "claude 超时没有返回"),
        }
    }
}

/// Run `bin args…` for at most `timeout`, then kill it. A daemon it leaves
/// behind may keep the pipes open, so their end is not waited for either.
pub fn run(
    bin: &Path,
    args: &[&str],
    dir: Option<&Path>,
    timeout: Duration,
) -> Result<Output, RunError> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env_remove(crate::control::TOLD)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().map_err(RunError::Spawn)?;
    let stdout = Pipe::drain(child.stdout.take());
    let stderr = Pipe::drain(child.stderr.take());
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) if start.elapsed() >= timeout => break Ok(None),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => break Err(e),
        }
    };
    if !matches!(status, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    let (stdout, stderr) = (stdout.text(), stderr.text());
    match status {
        Ok(Some(status)) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        Ok(None) => Err(RunError::TimedOut { stdout, stderr }),
        Err(e) => Err(RunError::Wait(e)),
    }
}

/// A child's output, read on a thread so a full pipe never stops the child.
struct Pipe {
    read: Arc<Mutex<Vec<u8>>>,
    closed: mpsc::Receiver<()>,
}

impl Pipe {
    fn drain(from: Option<impl Read + Send + 'static>) -> Self {
        let read = Arc::new(Mutex::new(Vec::new()));
        let (done, closed) = mpsc::channel();
        if let Some(mut from) = from {
            let read = read.clone();
            std::thread::spawn(move || {
                let mut buf = [0; 8192];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    read.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buf[..n]);
                }
                let _ = done.send(());
            });
        }
        Self { read, closed }
    }

    fn text(&self) -> String {
        let _ = self.closed.recv_timeout(Duration::from_millis(500));
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&read).into_owned()
    }
}

/// Part of what `claude stop` says when it cannot reach the daemon. The daemon
/// exits with the last session, and `claude stop` does not start it.
pub const NO_DAEMON: &str = "background service may be restarting";

/// Whether a daemon that starts now has no session to bring back. It goes by
/// this file alone, not by what `claude agents` lists, and leaves it empty
/// when it exits by itself. After a crash of its own, or of the machine, it
/// does not. What cannot be read is not empty.
pub fn nothing_to_bring_back() -> bool {
    let roster = || {
        let path = crate::tasks::claude_dir()?.join("daemon/roster.json");
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).ok()?).ok()
    };
    roster().is_some_and(|r| r["workers"].as_object().is_some_and(|w| w.is_empty()))
}

/// Start the daemon with the arguments `claude` itself uses when it needs one.
/// Started so, it leaves one that already runs alone, and exits once it is not
/// used.
pub fn start_daemon(bin: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    let mut cmd = Command::new(bin);
    // It may serve other sessions later. They must not get the identity and
    // the credentials of a session that this was run from, and the directory
    // it was run in may be gone by then.
    if std::env::var_os("CLAUDECODE").is_some() {
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            let session = key.starts_with("CLAUDE") || key.starts_with("ANTHROPIC_");
            if session && key != "CLAUDE_CONFIG_DIR" {
                cmd.env_remove(&name);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| Path::new(h).is_dir()) {
        cmd.current_dir(home);
    }
    let mut child = cmd
        .args(["daemon", "run", "--origin", "transient"])
        .env_remove(crate::control::TOLD)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // It outlives this command, and a signal to this one is not for it.
        .process_group(0)
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// How typing into a running session went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typed {
    /// `landed` saw it in the conversation.
    Landed,
    /// Typed, but `landed` never said so: it may or may not have gone in.
    Unconfirmed,
    /// Nothing was typed.
    NotSent(String),
    /// Nothing was typed: `still` said it had moved on.
    Moved(&'static str),
}

const ATTACH_READY: Duration = Duration::from_secs(10);
/// Output this long quiet: the attached screen is drawn and takes keys.
const ATTACH_QUIET: Duration = Duration::from_millis(800);
/// A spinner never goes quiet; this long after the first drawing will do.
const ATTACH_DRAWN: Duration = Duration::from_secs(3);
const ATTACH_LANDS: Duration = Duration::from_secs(20);

/// The words as they are pasted. A control character would be a key, and
/// `ESC[201~` would end the paste early. A leading `!` would switch the prompt
/// to running it as a shell command; a space ahead of it does not.
pub(crate) fn pasted(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if text.starts_with('!') {
        format!(" {text}")
    } else {
        text
    }
}

/// The last line of what a terminal showed, without its escape sequences.
fn shown(raw: &[u8]) -> String {
    let raw = String::from_utf8_lossy(raw);
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' if chars.peek() == Some(&'[') => {
                chars.next();
                // Up to and with the final byte of a CSI sequence.
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            '\x1b' => {
                chars.next();
            }
            '\r' => out.push('\n'),
            c if c.is_control() && c != '\n' => {}
            c => out.push(c),
        }
    }
    crate::roles::last_line(&out)
}

/// Type `text` into the running background session `short` the way a person
/// at `claude attach` would, and leave it running. Stopping and resuming it
/// instead would kill the commands it left running, a dev server say, so a
/// reply to such a session could otherwise never be sent.
/// `still` is asked right before the keys go in, `landed` with the words as
/// they were pasted.
pub fn type_into(
    bin: &Path,
    short: &str,
    text: &str,
    still: impl Fn() -> Result<(), &'static str>,
    landed: impl Fn(&str) -> bool,
) -> Typed {
    use rustix::fs::{Mode, OFlags};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use std::os::unix::process::CommandExt as _;

    let opened = (|| -> io::Result<_> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let name = ptsname(&master, Vec::new())?;
        // Without NOCTTY it would become this process's terminal.
        let flags = OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC;
        let slave = rustix::fs::open(name.as_c_str(), flags, Mode::empty())?;
        let size = rustix::termios::Winsize {
            ws_row: 50,
            ws_col: 200,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&master, size)?;
        Ok((std::fs::File::from(master), std::fs::File::from(slave)))
    })();
    let (master, slave) = match opened {
        Ok(pair) => pair,
        Err(e) => return Typed::NotSent(format!("开不了终端：{e}")),
    };
    let mut cmd = Command::new(bin);
    cmd.args(["attach", short])
        .env_remove(crate::control::TOLD)
        .env("TERM", "xterm-256color");
    let stdio = || slave.try_clone().map(Stdio::from);
    match (stdio(), stdio(), stdio()) {
        (Ok(i), Ok(o), Ok(e)) => {
            cmd.stdin(i).stdout(o).stderr(e);
        }
        _ => return Typed::NotSent("开不了终端".to_owned()),
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Typed::NotSent(format!("claude attach 启动失败：{e}")),
    };
    drop(slave);
    // Drained all along: a full terminal would stop it drawing, and reading.
    // What it showed last, when it last showed anything, and when first.
    let seen = Arc::new(Mutex::new((Vec::<u8>::new(), Instant::now(), None)));
    {
        let seen = seen.clone();
        let mut from = match master.try_clone() {
            Ok(from) => from,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Typed::NotSent(format!("开不了终端：{e}"));
            }
        };
        std::thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
                let drop = seen.0.len().saturating_sub(4096);
                seen.0.drain(..drop);
                seen.0.extend_from_slice(&buf[..n]);
                seen.1 = Instant::now();
                seen.2.get_or_insert_with(Instant::now);
            }
        });
    }
    let end = |mut child: std::process::Child| {
        if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    let start = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            let said = shown(&seen.0);
            return Typed::NotSent(format!("claude attach 退出了（{status}）：{said}"));
        }
        let ready = {
            let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.2.is_some_and(|first: Instant| {
                seen.1.elapsed() >= ATTACH_QUIET || first.elapsed() >= ATTACH_DRAWN
            })
        };
        if ready {
            break;
        }
        if start.elapsed() >= ATTACH_READY {
            end(child);
            return Typed::NotSent("claude attach 没有准备好".to_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Err(why) = still() {
        end(child);
        return Typed::Moved(why);
    }
    // Pasted, so that a line break is part of the message and does not send
    // it early.
    let mut to = &master;
    let text = pasted(text);
    let keys = format!("\x1b[200~{text}\x1b[201~");
    if let Err(e) = io::Write::write_all(&mut to, keys.as_bytes()) {
        end(child);
        return Typed::NotSent(format!("写不进 claude attach：{e}"));
    }
    std::thread::sleep(Duration::from_millis(300));
    // Left in the box, it was not sent.
    if let Err(e) = io::Write::write_all(&mut to, b"\r") {
        end(child);
        return Typed::NotSent(format!("写不进 claude attach：{e}"));
    }
    let start = Instant::now();
    let mut typed = Typed::Unconfirmed;
    while start.elapsed() < ATTACH_LANDS {
        if landed(&text) {
            typed = Typed::Landed;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    end(child);
    typed
}

/// Every session `claude` knows. A failed or unreadable answer is an error,
/// never an empty list: that would say a running session is gone.
pub fn list(bin: &Path, timeout: Duration) -> Result<Vec<Session>, String> {
    let out = run(bin, &["agents", "--json", "--all"], None, timeout).map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = crate::roles::last_line(&out.stderr);
        return Err(format!("claude agents 失败（{}）：{err}", out.status));
    }
    parse_sessions(&out.stdout)
}

pub fn parse_sessions(json: &str) -> Result<Vec<Session>, String> {
    serde_json::from_str(json).map_err(|e| format!("claude agents 的结果读不了：{e}"))
}

/// Where a session came from, as all the files named after it say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lineage {
    /// Every session any record names. One found is certain even if `!sure`.
    pub ids: Vec<String>,
    /// The direct source: only when nothing was missed and every record
    /// agrees. A session's history can grow, so two need not.
    pub source: Option<String>,
    /// Whether no record can have been missed. Only with this do no `ids`
    /// mean that it is nobody's copy.
    pub sure: bool,
}

/// What every such record has in it, as it is written.
const MARK: &[u8] = b"derived-from";
/// The bytes before the place reading stopped, to notice a rewritten file.
const GUARD: usize = 64;
/// How long a line that is just being written may take to be whole.
const HALF_WAIT: Duration = Duration::from_secs(1);

/// Read in full, as a record can come megabytes into a file, after the
/// conversation, or in one that has none. Past `until`, what is left unread
/// may have one. Only for who is about to act: files can be hundreds of
/// megabytes.
pub fn lineage(session_id: &str, until: Instant) -> Lineage {
    crate::tasks::projects_root().map_or_else(Lineage::default, |projects| {
        lineage_in(&projects, session_id, until)
    })
}

fn lineage_in(projects: &Path, session_id: &str, until: Instant) -> Lineage {
    if !crate::store::valid_id(session_id) {
        return Lineage::default();
    }
    let name = format!("{session_id}.jsonl");
    let read = || -> io::Result<(Vec<Vec<String>>, bool)> {
        let (mut records, mut sure) = (Vec::new(), true);
        for path in files_named(projects, &name)? {
            match Sources::of(&path, session_id, until) {
                Ok((found, all)) => {
                    records.extend(found);
                    sure &= all;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(e),
                // The others can still show a relative.
                Err(_) => sure = false,
            }
        }
        Ok((records, sure))
    };
    // One that was listed can be gone again: look once more.
    let read = read().or_else(|e| match e.kind() {
        io::ErrorKind::NotFound => read(),
        _ => Err(e),
    });
    let Ok((mut records, sure)) = read else {
        return Lineage::default();
    };
    // Many records name the session they are in, which is no source of it.
    for ids in &mut records {
        ids.retain(|id| id != session_id);
    }
    records.retain(|ids| !ids.is_empty());
    let source = records
        .first()
        .filter(|first| sure && records.iter().all(|r| r == *first))
        .and_then(|first| first.last().cloned());
    let mut ids: Vec<String> = Vec::new();
    for id in records.into_iter().flatten() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Lineage { ids, source, sure }
}

/// One file's records so far. A file is only added to, so the next look goes
/// on from there.
#[derive(Debug, Default, Clone)]
struct Sources {
    file: (u64, u64),
    size: u64,
    modified: Option<SystemTime>,
    /// The end of the last whole line.
    at: u64,
    guard: Vec<u8>,
    records: Vec<Vec<String>>,
    /// Some whole line may have been one, and could not be read.
    missed: bool,
}

static SOURCES: Mutex<Option<HashMap<PathBuf, Sources>>> = Mutex::new(None);

/// What a line says of where a session came from.
enum Said {
    Nothing,
    From(Vec<String>),
    Unclear,
}

fn said(line: &[u8], session_id: &str) -> Said {
    #[derive(Deserialize)]
    struct Record {
        #[serde(default)]
        r#type: serde_json::Value,
        #[serde(default, rename = "sessionId")]
        session_id: serde_json::Value,
        #[serde(default)]
        sessions: serde_json::Value,
    }
    let Ok(record) = serde_json::from_slice::<Record>(line) else {
        return Said::Unclear;
    };
    // Conversations can mention it, and a copy's copy can carry the record
    // its source had.
    if record.r#type != "derived-from"
        || (record.session_id.is_string() && record.session_id != session_id)
    {
        return Said::Nothing;
    }
    let all = record.sessions.as_array().filter(|all| !all.is_empty());
    let Some(all) = all.filter(|_| record.session_id.is_string()) else {
        return Said::Unclear;
    };
    let mut ids = Vec::new();
    for s in all {
        match (s["id"].as_str(), s["via"].as_str()) {
            (Some(id), Some("fork")) => ids.push(id.to_owned()),
            // Who started it, or what it was itself before: no copy's source.
            (Some(_), Some("launch" | "clear" | "compact" | "resume")) => {}
            _ => return Said::Unclear,
        }
    }
    match ids.is_empty() {
        true => Said::Nothing,
        false => Said::From(ids),
    }
}

/// Whether the start of a line can be a record's: they all begin with their
/// type, so another type there rules it out.
fn may_become_one(half: &[u8]) -> bool {
    let record = br#"{"type":"derived-from""#;
    let typed = br#"{"type":""#;
    let another =
        half.starts_with(typed) && !record.starts_with(&half[..half.len().min(record.len())]);
    !another
}

fn has_mark(bytes: &[u8]) -> bool {
    bytes.windows(MARK.len()).any(|w| w == MARK)
}

impl Sources {
    /// The records in `path`, and whether those are all.
    fn of(path: &Path, session_id: &str, until: Instant) -> io::Result<(Vec<Vec<String>>, bool)> {
        let lock = || SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = lock().get_or_insert_default().remove(path);
        let mut seen = kept.unwrap_or_default();
        let half_until = until.min(Instant::now() + HALF_WAIT);
        let all = loop {
            match seen.read_on(path, session_id, until)? {
                Got::All => break true,
                Got::HalfLine if Instant::now() < half_until => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Got::HalfLine | Got::OutOfTime => break false,
            }
        };
        let found = (seen.records.clone(), all && !seen.missed);
        lock()
            .get_or_insert_default()
            .insert(path.to_path_buf(), seen);
        Ok(found)
    }

    fn still_fits(&self, file: &mut std::fs::File, meta: &std::fs::Metadata) -> io::Result<bool> {
        let rewritten = meta.len() == self.size && meta.modified().ok() != self.modified;
        if crate::claude_state::file_id(meta) != self.file || meta.len() < self.size || rewritten {
            return Ok(false);
        }
        let mut guard = vec![0; self.guard.len()];
        file.seek(SeekFrom::Start(self.at - guard.len() as u64))?;
        file.read_exact(&mut guard)?;
        Ok(guard == self.guard)
    }

    fn read_on(&mut self, path: &Path, session_id: &str, until: Instant) -> io::Result<Got> {
        let mut file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        if !self.still_fits(&mut file, &meta)? {
            *self = Self::default();
        }
        self.file = crate::claude_state::file_id(&meta);
        (self.size, self.modified) = (meta.len(), meta.modified().ok());
        if self.at == self.size {
            return Ok(Got::All);
        }
        file.seek(SeekFrom::Start(self.at))?;
        let mut file = io::BufReader::with_capacity(1 << 20, file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let (mut length, mut marked, mut long) = (0, false, false);
            // A long line is looked through in parts that overlap.
            while line.last() != Some(&b'\n') {
                if Instant::now() >= until {
                    return Ok(Got::OutOfTime);
                }
                if line.len() as u64 >= LONGEST {
                    long = true;
                    line.drain(..line.len() - GUARD);
                }
                let room = LONGEST - line.len() as u64;
                let read = file.by_ref().take(room).read_until(b'\n', &mut line)?;
                if read == 0 {
                    break;
                }
                length += read as u64;
                marked |= has_mark(&line);
            }
            if length == 0 {
                return Ok(Got::All);
            }
            if line.last() != Some(&b'\n') {
                let whole = !long && serde_json::from_slice::<serde::de::IgnoredAny>(&line).is_ok();
                let none = match (marked, long) {
                    (true, true) => false,
                    (true, false) => matches!(said(&line, session_id), Said::Nothing),
                    // Cut where it may still come: nothing rules it out.
                    (false, _) => whole || (!long && !may_become_one(&line)),
                };
                return Ok(if none { Got::All } else { Got::HalfLine });
            }
            if marked {
                match said(&line, session_id) {
                    _ if long => self.missed = true,
                    Said::From(ids) => self.records.push(ids),
                    Said::Unclear => self.missed = true,
                    Said::Nothing => {}
                }
            }
            self.at += length;
            self.guard
                .extend_from_slice(&line[line.len().saturating_sub(GUARD)..]);
            self.guard.drain(..self.guard.len().saturating_sub(GUARD));
        }
    }
}

enum Got {
    /// All there is, but for a last line that cannot be a record.
    All,
    /// All but a last line that may become one.
    HalfLine,
    OutOfTime,
}

/// Claude Code's transcript of `session_id`, whichever project it is under,
/// for whoever need not tell "there is none" from "cannot be told".
pub fn transcript(session_id: &str) -> Option<PathBuf> {
    find_transcript(session_id).ok().flatten()
}

/// The same. `None` is a session with no conversation on disk, and an error
/// is one whose conversation cannot be told: never take that for none.
pub fn find_transcript(session_id: &str) -> io::Result<Option<PathBuf>> {
    let projects = crate::tasks::projects_root()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "找不到 Claude 的目录"))?;
    find_transcript_in(&projects, session_id)
}

fn find_transcript_in(projects: &Path, session_id: &str) -> io::Result<Option<PathBuf>> {
    if !crate::store::valid_id(session_id) {
        return Ok(None);
    }
    let name = format!("{session_id}.jsonl");
    // One that was listed can be gone again: look once more.
    match look_for(projects, &name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => look_for(projects, &name),
        found => found,
    }
}

fn look_for(projects: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    pick_transcript(&files_named(projects, name)?)
}

fn files_named(projects: &Path, name: &str) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for project in std::fs::read_dir(projects)? {
        let path = project?.path().join(name);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => found.push(path),
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => return Err(e),
        }
    }
    // Listed in any order, they would be told apart differently each time.
    found.sort();
    Ok(found)
}

/// Every session's files, listed once for a round that asks about many: a
/// look for each would go through all the projects every time. Hold it for
/// that one round. A later file is seen by the next.
pub struct Transcripts(Result<HashMap<String, Vec<PathBuf>>, String>);

impl Transcripts {
    pub fn list() -> Self {
        let projects = crate::tasks::projects_root();
        Self(
            projects
                .ok_or_else(|| "找不到 Claude 的目录".to_owned())
                .and_then(|projects| Self::list_in(&projects).map_err(|e| e.to_string())),
        )
    }

    fn list_in(projects: &Path) -> io::Result<HashMap<String, Vec<PathBuf>>> {
        let mut all: HashMap<_, Vec<_>> = HashMap::new();
        for project in std::fs::read_dir(projects)? {
            let files = match std::fs::read_dir(project?.path()) {
                Ok(files) => files,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            for file in files {
                let file = file?;
                let name = file.file_name();
                let id = name.to_str().and_then(|name| name.strip_suffix(".jsonl"));
                if let Some(id) = id
                    && !file.file_type()?.is_dir()
                {
                    all.entry(id.to_owned()).or_default().push(file.path());
                }
            }
        }
        Ok(all)
    }

    /// What [`find_transcript`] answers, from this list.
    pub fn find(&self, session_id: &str) -> io::Result<Option<PathBuf>> {
        let all = self.0.as_ref().map_err(|e| io::Error::other(e.clone()))?;
        let Some(files) = all.get(session_id) else {
            return Ok(None);
        };
        match pick_transcript(files) {
            // One of them is gone since.
            Err(e) if e.kind() == io::ErrorKind::NotFound => find_transcript(session_id),
            found => found,
        }
    }
}

/// Which of the files named after one session is its transcript. Moving
/// between worktrees can leave one with only closing records, and neither size
/// nor age says which of two conversations is the one. `None` and an error
/// mean what they do for [`find_transcript`].
pub(crate) fn pick_transcript(candidates: &[PathBuf]) -> io::Result<Option<PathBuf>> {
    let mut talks = Vec::new();
    for path in candidates {
        match known_conversation(path)? {
            Some(false) => {}
            Some(true) => talks.push(path),
            // With no other to mistake it for, its reader allows for the gap.
            None if candidates.len() == 1 => talks.push(path),
            None => {
                let error = format!("看不出 {} 里有没有对话", path.display());
                return Err(io::Error::other(error));
            }
        }
    }
    match talks[..] {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        [one, ..] => {
            let error = format!("{} 等 {} 份都有对话", one.display(), talks.len());
            Err(io::Error::other(error))
        }
    }
}

/// What a file was when it was read, and whether it has a conversation.
type Seen = ((u64, u64), u64, SystemTime, Option<bool>);

static CONVERSATIONS: Mutex<Option<HashMap<PathBuf, Seen>>> = Mutex::new(None);

/// [`has_conversation`], read again only once the file has changed.
fn known_conversation(path: &Path) -> io::Result<Option<bool>> {
    let meta = std::fs::metadata(path)?;
    let (id, size, at) = (
        crate::claude_state::file_id(&meta),
        meta.len(),
        meta.modified()?,
    );
    let cache = || CONVERSATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((was, before, then, known)) = cache().get_or_insert_default().get(path)
        && (*was, *before, *then) == (id, size, at)
    {
        return Ok(*known);
    }
    let known = has_conversation(path)?;
    let mut cache = cache();
    let cache = cache.get_or_insert_default();
    if cache.len() >= CACHED {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (id, size, at, known));
    Ok(known)
}

/// Files kept in memory. Past it the cache starts over.
const CACHED: usize = 4096;

/// Longer, and a line is not read to tell. The bridge has the same limit.
const LONGEST: u64 = 16 << 20;

/// Whether anybody speaks in it, read only as far as it takes. `None` when a
/// line before that cannot be read.
fn has_conversation(path: &Path) -> io::Result<Option<bool>> {
    #[derive(Deserialize)]
    struct Kind {
        r#type: String,
    }
    let mut file = io::BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = file
            .by_ref()
            .take(LONGEST + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(Some(false));
        }
        if read as u64 > LONGEST {
            return Ok(None);
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<Kind>(&line) {
            Ok(kind) if kind.r#type == "user" || kind.r#type == "assistant" => {
                return Ok(Some(true));
            }
            Ok(_) => {}
            Err(_) => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply is typed at a live prompt. Whatever in it would act there, a
    /// key or the shell escape, must reach the session as words instead.
    #[test]
    fn a_pasted_reply_carries_no_keys_and_runs_nothing() {
        assert_eq!(pasted("!rm -rf x"), " !rm -rf x", "the prompt's shell escape");
        assert_eq!(pasted("看看 !这个"), "看看 !这个");
        assert_eq!(pasted("a\x1b[201~b\x03c"), "a[201~bc", "ends the paste, interrupts");
        assert_eq!(pasted("一\r\n二\r三\n\t四"), "一\n二\n三\n\t四");
        assert_eq!(
            shown(b"\x1b[2K\x1b[1G\x1b[38;2;1;2;3mno such session\x1b[39m\r\n"),
            "no such session"
        );
    }

    /// The id `--bg` prints is the short one; the office, the ledger and
    /// `--resume` all key on the full session id behind it.
    #[test]
    fn a_background_session_is_known_by_its_full_id() {
        let out = "backgrounded · b2b6ec5c · probe\n  claude agents             list sessions\n";
        assert_eq!(bg_short_id(out).as_deref(), Some("b2b6ec5c"));
        assert_eq!(bg_short_id("warning: something\n"), None);
        let list = r#"[{"id":"2e40b521","sessionId":"2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c"},
            {"sessionId":"38450236-502d-4e8b-a68b-3c2074706bf5","kind":"interactive"},
            {"id":"b2b6ec5c","sessionId":"b2b6ec5c-f6ed-4c5b-8990-2a214bd2d90f"}]"#;
        assert_eq!(
            bg_session_id(list, "b2b6ec5c").as_deref(),
            Some("b2b6ec5c-f6ed-4c5b-8990-2a214bd2d90f")
        );
        assert_eq!(bg_session_id(list, "ffffffff"), None);
        assert_eq!(bg_session_id("not json", "b2b6ec5c"), None);
    }

    /// An answer that cannot be read is not "no such session": taken that way,
    /// a reply would start a copy beside a session that is still running.
    #[test]
    fn an_unreadable_session_list_is_an_error_not_an_empty_one() {
        let got = parse_sessions(
            r#"[{"id":"2e40b521","sessionId":"2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c",
                 "kind":"background","status":"waiting","waitingFor":"dialog open",
                 "state":"blocked","pid":42,"new":{}},
                {"sessionId":"38450236-502d-4e8b-a68b-3c2074706bf5","kind":"interactive","pid":null}]"#,
        )
        .unwrap();
        assert_eq!(got[0].waiting_for, Field::Is("dialog open".into()));
        assert_eq!(
            (&got[0].pid, &got[1].pid),
            (&Field::Is(42), &Field::Missing)
        );
        assert_eq!(
            (got[1].id.as_deref(), got[1].kind.as_str()),
            (None, "interactive")
        );
        for bad in ["", "not json", "{}", r#"[{"id":"2e40b521"}]"#] {
            assert!(parse_sessions(bad).is_err(), "{bad:?} read as a list");
        }
    }

    /// Without a pid a session may be safe to wake. One whose pid or state
    /// only changed form is still running, and must not look the same. Nor may
    /// it hide every other session in the list.
    #[test]
    fn a_field_left_out_is_not_the_same_as_one_that_cannot_be_read() {
        let one = |fields: &str| {
            let json = format!(r#"[{{"sessionId":"a"{fields}}},{{"sessionId":"b","pid":5}}]"#);
            let mut list = parse_sessions(&json).unwrap();
            assert_eq!(list[1].pid, Field::Is(5));
            list.remove(0)
        };
        for fields in ["", r#","status":null,"state":null,"pid":null"#] {
            let got = one(fields);
            assert_eq!((got.status, got.state), (Field::Missing, Field::Missing));
            assert_eq!(got.pid, Field::Missing, "{fields}");
        }
        let got = one(r#","status":1,"state":{"is":"done"},"pid":"42""#);
        assert_eq!(
            (got.status, got.state),
            (Field::Unreadable, Field::Unreadable)
        );
        assert_eq!(got.pid, Field::Unreadable);
        for pid in ["0", "-1", "4294967296", "1.5"] {
            assert_eq!(
                one(&format!(r#","pid":{pid}"#)).pid,
                Field::Unreadable,
                "{pid}"
            );
        }
    }

    /// Files for `copy` in a folder of its own, and what they say together.
    struct Copied(PathBuf);

    impl Copied {
        fn new(name: &str) -> Self {
            let id = std::process::id();
            let root = std::env::temp_dir().join(format!("ao-cli-from-{name}-{id}"));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn file(&self, project: &str) -> PathBuf {
            std::fs::create_dir_all(self.0.join(project)).unwrap();
            self.0.join(project).join("copy.jsonl")
        }

        fn write(&self, project: &str, text: impl AsRef<[u8]>) {
            std::fs::write(self.file(project), text).unwrap();
        }

        fn add(&self, project: &str, text: impl AsRef<[u8]>) {
            let mut options = std::fs::File::options();
            let mut file = options.append(true).open(self.file(project)).unwrap();
            io::Write::write_all(&mut file, text.as_ref()).unwrap();
        }

        fn lineage(&self) -> Lineage {
            lineage_in(&self.0, "copy", Instant::now() + Duration::from_secs(20))
        }

        /// Its ancestors, its direct source, and whether that is all.
        fn says(&self) -> (String, Option<String>, bool) {
            let got = self.lineage();
            (got.ids.join(" "), got.source, got.sure)
        }
    }

    impl Drop for Copied {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn came_from(sid: &str, ids: &[&str]) -> String {
        let ids: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"type":"x","id":id,"via":"fork"}))
            .collect();
        let ids = serde_json::Value::from(ids);
        format!(r#"{{"type":"derived-from","v":1,"sessionId":"{sid}","sessions":{ids}}}"#) + "\n"
    }

    const TALK: &str = "{\"type\":\"user\"}\n";

    fn said(ids: &str, source: Option<&str>, sure: bool) -> (String, Option<String>, bool) {
        (ids.to_owned(), source.map(str::to_owned), sure)
    }

    /// The wrong ancestor files a copy under somebody else's task, a missed
    /// one lets two sessions change the same files, and one that only may
    /// have been missed must not pass for none.
    #[test]
    fn every_record_counts_and_only_a_full_look_proves_there_is_none() {
        let long = format!(
            "{{\"type\":\"user\",\"text\":\"{}\"}}\n",
            "x".repeat(3 << 20)
        );
        let mention = r#"{"type":"user","text":"a derived-from record"}"#.to_owned() + "\n";
        let ours = came_from("copy", &["root", "source"]);
        let another = came_from("source", &["wrong"]);
        let got = |files: &[&str]| {
            let copy = Copied::new("records");
            for (n, text) in files.iter().enumerate() {
                copy.write(&format!("p{n}"), text);
            }
            copy.says()
        };
        let found = said("root source", Some("source"), true);
        let none = said("", None, true);
        assert_eq!(got(&[]), none, "new, and nobody's copy");
        for text in ["", TALK, &mention, &another, &long] {
            assert_eq!(got(&[text]), none, "{:.60}", text);
        }
        for before in ["", TALK, "not json\n", &mention, &another, &long] {
            assert_eq!(got(&[&format!("{before}{ours}")]), found, "{before:.60}");
            assert_eq!(got(&[&format!("{before}{ours}{TALK}")]), found);
            // In a file with a conversation, or in one without.
            assert_eq!(got(&[before, &ours]), found);
        }
        // They need not agree, and then no direct source is certain.
        let grown = format!("{}{ours}", came_from("copy", &["root"]));
        assert_eq!(got(&[&grown]), said("root source", None, true));
        let other = came_from("copy", &["else"]);
        assert_eq!(got(&[&ours, &other]), said("root source else", None, true));
        assert_eq!(got(&[&ours, &ours]), found);

        // Broken, a line is in doubt only if it may have been one.
        for harmless in ["not json\n", "{\"type\":\"deri\n", "\n", "[]\n"] {
            assert_eq!(got(&[harmless]), none, "{harmless:?}");
        }
        for broken in [
            "{\"type\":\"derived-from\",\"sessio\n",
            "{\"type\":\"user\",\"text\":\"derived-from\n",
            "{\"type\":\"derived-from\",\"sessions\":[{\"id\":\"x\",\"via\":\"fork\"}]}\n",
            "{\"type\":\"derived-from\",\"sessionId\":\"copy\"}\n",
            "{\"type\":\"derived-from\",\"sessionId\":\"copy\",\"sessions\":[]}\n",
            "{\"type\":\"derived-from\",\"sessionId\":\"copy\",\"sessions\":[{\"id\":1,\"via\":\"fork\"}]}\n",
            "{\"type\":\"derived-from\",\"sessionId\":\"copy\",\"sessions\":[{\"id\":1,\"via\":\"launch\"}]}\n",
        ] {
            assert_eq!(got(&[broken]), said("", None, false), "{broken:?}");
            // What was found is certain, but there may be more.
            let both = format!("{broken}{ours}");
            assert_eq!(got(&[&both]), said("root source", None, false));
            assert_eq!(got(&[broken, &ours]), said("root source", None, false));
        }
        let bad = lineage_in(Path::new("/"), "../copy", Instant::now());
        assert!(!bad.sure);
    }

    /// A session also records who launched it, and what it was before a
    /// `/clear`, a compaction or a resume. Taken for copies, all that one
    /// session dispatched could be answered only while it and every other of
    /// them was idle. A word not known here may be another kind of copy.
    #[test]
    fn only_a_fork_makes_a_session_a_copy() {
        let got = |records: &[&[(&str, &str)]]| {
            let copy = Copied::new("via");
            let record = |entries: &&[(&str, &str)]| {
                // As JSON, so that a word can be missing or no word at all.
                let entries: Vec<_> = entries
                    .iter()
                    .map(|(via, id)| match *via {
                        "" => format!(r#"{{"type":"claude_code_session","id":"{id}"}}"#),
                        via => format!(
                            r#"{{"type":"claude_code_session","id":"{id}","via":{via},"started":"x"}}"#
                        ),
                    })
                    .collect();
                format!(
                    "{{\"type\":\"derived-from\",\"v\":1,\"sessionId\":\"copy\",\"sessions\":[{}]}}\n",
                    entries.join(",")
                )
            };
            let text: String = records.iter().map(record).collect();
            copy.write("p", TALK.to_owned() + &text);
            copy.says()
        };
        let fork = r#""fork""#;
        let none = said("", None, true);
        let found = said("source", Some("source"), true);
        for other in [r#""launch""#, r#""clear""#, r#""compact""#, r#""resume""#] {
            assert_eq!(got(&[&[(other, "x")]]), none, "{other}");
            assert_eq!(got(&[&[(other, "copy")]]), none, "{other}");
            // The way real ones are mixed, and in records of their own.
            let mixed = [(other, "x"), (fork, "source"), (other, "x")];
            assert_eq!(got(&[&mixed]), found, "{other}");
            assert_eq!(got(&[&[(other, "x")], &[(fork, "source")]]), found);
            let grown = [(fork, "source"), (other, "copy")];
            assert_eq!(got(&[&[(fork, "source")], &grown]), found, "{other}");
        }
        // The nearest one is last, as each source's own record confirms.
        let chain = [(fork, "root"), (fork, "source")];
        assert_eq!(got(&[&chain]), said("root source", Some("source"), true));

        for unknown in ["", "null", "7", r#""""#, r#""Fork""#, r#""branch""#, "{}"] {
            let doubt = (unknown, "x");
            assert_eq!(got(&[&[doubt]]), said("", None, false), "{unknown:?}");
            assert_eq!(got(&[&[doubt, (fork, "source")]]).1, None, "{unknown:?}");
            assert!(!got(&[&[(fork, "source"), doubt]]).2, "{unknown:?}");
            assert!(!got(&[&[(r#""launch""#, "x"), doubt]]).2, "{unknown:?}");
            // What another record proves is certain all the same.
            let both = got(&[&[doubt], &[(fork, "source")]]);
            assert_eq!(both, said("source", None, false), "{unknown:?}");
        }
    }

    /// A record can name the session it is in. Taken for its source, that
    /// files a task as its own copy, which hides it from the list, and it
    /// covers up the real source of a copy.
    #[test]
    fn a_session_is_never_its_own_source() {
        let got = |records: &[&[&str]]| {
            let copy = Copied::new("own");
            let text: String = records.iter().map(|ids| came_from("copy", ids)).collect();
            copy.write("p", text);
            copy.says()
        };
        let none = said("", None, true);
        let found = said("source", Some("source"), true);
        assert_eq!(got(&[&["copy"]]), none);
        assert_eq!(got(&[&["copy"], &["copy", "copy"]]), none);
        assert_eq!(got(&[&["source", "copy"]]), found);
        assert_eq!(got(&[&["copy", "source"]]), found);
        let both = said("root source", Some("source"), true);
        assert_eq!(got(&[&["root", "source", "copy"]]), both);
        // Naming only itself, a record says nothing that another denies.
        for records in [[&["copy"][..], &["source"]], [&["source"], &["copy"]]] {
            assert_eq!(got(&records), found, "{records:?}");
        }
        assert_eq!(
            got(&[&["source"], &["other", "copy"]]),
            said("source other", None, true)
        );
        // With none to begin with it is still no record anyone can read.
        assert_eq!(got(&[&[]]), said("", None, false));
        assert_eq!(got(&[&[], &["copy"]]), said("", None, false));
    }

    /// Too long to take in, a line can still be looked through for the words
    /// every record has, also where two parts meet.
    #[test]
    fn a_line_past_the_limit_is_in_doubt_only_with_the_mark() {
        let limit = usize::try_from(LONGEST).unwrap();
        let around = |mark: &str, at: usize| {
            let mut line = vec![b'x'; limit + 1000];
            line[at..at + mark.len()].copy_from_slice(mark.as_bytes());
            line.push(b'\n');
            line.extend(came_from("copy", &["source"]).into_bytes());
            let copy = Copied::new("long");
            copy.write("p", line);
            copy.says()
        };
        assert_eq!(around("", 0), said("source", Some("source"), true));
        for at in [0, limit - 6, limit + 900] {
            assert_eq!(
                around("derived-from", at),
                said("source", None, false),
                "{at}"
            );
        }
    }

    /// A session at work is written to all the time. Half a line is waited
    /// for, and only one that may still become a record is in doubt.
    #[test]
    fn half_a_line_is_in_doubt_only_if_it_may_become_a_record() {
        let copy = Copied::new("half");
        let half = |text: &str| {
            copy.write("p", format!("{TALK}{text}"));
            copy.says()
        };
        let ours = came_from("copy", &["source"]);
        for doubt in [
            "{",
            "{\"ty",
            "{\"type\":\"derived-fr",
            "{\"parentUuid\":\"x\",\"ty",
            "{\"type\":\"user\",\"text\":\"derived-from",
            ours.trim_end(),
        ] {
            let start = Instant::now();
            assert_eq!(half(doubt), said("", None, false), "{doubt:?}");
            let took = start.elapsed();
            assert!(took >= HALF_WAIT && took < HALF_WAIT * 3, "{took:?}");
        }
        for harmless in [
            "{\"type\":\"user\",\"te",
            "{\"type\":\"dx",
            "{\"uuid\":\"x\"}",
        ] {
            let start = Instant::now();
            assert_eq!(half(harmless), said("", None, true), "{harmless:?}");
            assert!(start.elapsed() < HALF_WAIT, "there is nothing to wait for");
        }
        // It is whole a moment later.
        let (head, rest) = ours.split_at(30);
        copy.write("p", format!("{TALK}{head}"));
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                copy.add("p", rest);
            });
            assert_eq!(copy.says(), said("source", Some("source"), true));
        });
    }

    /// The largest real one is this big. A first look has to leave a stop the
    /// time it needs, and the looks right before the wake come seconds later.
    /// Run in release builds; the times are in what it prints.
    #[test]
    fn a_huge_file_is_read_in_a_fraction_of_the_budget() {
        let copy = Copied::new("huge");
        let line = format!(
            "{{\"type\":\"user\",\"text\":\"{}\"}}\n",
            "x-d".repeat(20_000)
        );
        let mut out = io::BufWriter::new(std::fs::File::create(copy.file("p")).unwrap());
        for _ in 0..250_000_000 / line.len() {
            io::Write::write_all(&mut out, line.as_bytes()).unwrap();
        }
        drop(out);
        copy.add("p", came_from("copy", &["one"]));
        let size = std::fs::metadata(copy.file("p")).unwrap().len();
        let timed = || {
            let start = Instant::now();
            assert_eq!(copy.says(), said("one", Some("one"), true));
            start.elapsed()
        };
        let (first, again) = (timed(), timed());
        copy.add("p", &line);
        let added = timed();
        println!("{size} bytes: first {first:?}, unchanged {again:?}, added to {added:?}");
        if cfg!(not(debug_assertions)) {
            // Half of the 45 seconds one operation has.
            assert!(first < Duration::from_millis(22_500), "{first:?}");
        }
        assert!(
            again * 10 < first && added * 10 < first,
            "{again:?} {added:?}"
        );
    }

    /// The next look goes on from the last one. What is added must not be
    /// missed, nor may a file that was changed be taken for the one read.
    #[test]
    fn a_later_look_sees_what_was_added_and_what_was_replaced() {
        let copy = Copied::new("later");
        let none = said("", None, true);
        let (first, second) = (came_from("copy", &["one"]), came_from("copy", &["two"]));
        copy.write("p", TALK.repeat(50));
        assert_eq!(copy.says(), none);
        copy.add("p", &first);
        assert_eq!(copy.says(), said("one", Some("one"), true));
        copy.add("p", TALK);
        assert_eq!(
            copy.says(),
            said("one", Some("one"), true),
            "once, not twice"
        );
        copy.write("q", &second);
        assert_eq!(copy.says(), said("one two", None, true), "another file");
        std::fs::remove_file(copy.file("q")).unwrap();
        assert_eq!(copy.says(), said("one", Some("one"), true));

        // Rewritten in place: longer, as long as it was, and shorter.
        let long = format!("{}{second}{}", TALK.repeat(60), "{}\n".repeat(40));
        copy.write("p", &long);
        assert_eq!(copy.says(), said("two", Some("two"), true));
        copy.write("p", long.replace("two", "six"));
        assert_eq!(copy.says(), said("six", Some("six"), true));
        copy.write("p", TALK);
        assert_eq!(copy.says(), none);
        // Put in its place, with the same end.
        let other = copy.0.join("other");
        std::fs::write(&other, format!("{first}{TALK}")).unwrap();
        std::fs::rename(other, copy.file("p")).unwrap();
        assert_eq!(copy.says(), said("one", Some("one"), true));

        // Longer, and the same around where reading stopped: only which file
        // it is tells that its start is another.
        let replace = |id: &str, more: usize| {
            let other = copy.0.join("other");
            let text = format!("{}{}", came_from("copy", &[id]), TALK.repeat(60 + more));
            std::fs::write(&other, text).unwrap();
            std::fs::rename(other, copy.file("p")).unwrap();
            copy.says()
        };
        assert_eq!(replace("two", 0), said("two", Some("two"), true));
        assert_eq!(replace("six", 1), said("six", Some("six"), true));

        // Cut off by the time, it is in doubt and goes on from there.
        copy.write("p", format!("{}{second}", TALK.repeat(10)));
        let late = lineage_in(&copy.0, "copy", Instant::now());
        assert_eq!((late.ids.len(), late.source, late.sure), (0, None, false));
        assert_eq!(copy.says(), said("two", Some("two"), true));
        // A folder that cannot be read may have one, and so may a file.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        copy.write("q", TALK);
        mode(&copy.file("q"), 0o000);
        assert_eq!(
            copy.says(),
            said("two", None, false),
            "the other still counts"
        );
        mode(&copy.0.join("q"), 0o000);
        assert!(!copy.says().2);
        mode(&copy.0.join("q"), 0o700);
    }

    /// Read in place of the conversation, a file of closing records says that
    /// nothing was ever started. But a lone file cannot be the wrong one, and
    /// refusing it for one bad line would stop a session that works.
    #[test]
    fn only_a_choice_between_files_is_ever_in_doubt() {
        let root = std::env::temp_dir().join(format!("ao-cli-two-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let find = |files: &[&[u8]]| {
            let projects = root.join("projects");
            for (n, text) in files.iter().enumerate() {
                let dir = projects.join(format!("p{n}"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("sid.jsonl"), text).unwrap();
            }
            std::fs::create_dir_all(projects.join("other")).unwrap();
            std::fs::write(projects.join("a file"), "").unwrap();
            let got = find_transcript_in(&projects, "sid");
            std::fs::remove_dir_all(&projects).unwrap();
            let project = |p: PathBuf| p.parent().unwrap().file_name().unwrap().to_owned();
            got.map(|p| p.map(|p| project(p).into_string().unwrap()))
                .map_err(|e| e.to_string())
        };
        let end = b"{\"type\":\"last-prompt\"}\n\n{\"type\":\"cost-state\"}\n";
        let talk = b"\n{\"type\":\"mode\"}\n{\"type\":\"user\"}\nnot json\n";
        let reply = b"{\"type\":\"assistant\"}";
        let mut long = vec![b' '; 16 << 20];
        long.extend(b"\n");
        let fits = [&long[1..], talk].concat();
        let long = [&long[..], talk].concat();
        assert_eq!(find(&[]), Ok(None));
        assert_eq!(find(&[end]), Ok(None));
        assert_eq!(find(&[b""]), Ok(None));
        assert_eq!(find(&[end, b"", end]), Ok(None));
        for text in [&talk[..], reply, &fits] {
            assert_eq!(find(&[text]), Ok(Some("p0".into())));
            assert_eq!(find(&[end, text, b""]), Ok(Some("p1".into())));
            assert!(find(&[text, end, text]).is_err(), "two conversations");
        }
        let bad: [&[u8]; 4] = [
            &long,
            b"{\"type\":\"mode\"}\nnot json\n{\"type\":\"user\"}\n",
            b"{\"type\":\"mode\"}\n{\"type\":\"us",
            b"{\"type\":1}\n",
        ];
        for text in bad {
            let shown = String::from_utf8_lossy(&text[text.len().saturating_sub(40)..]);
            assert_eq!(find(&[text]), Ok(Some("p0".into())), "alone: {shown}");
            assert!(find(&[text, end]).is_err(), "beside a stub: {shown}");
            assert!(find(&[talk, text]).is_err(), "beside a talk: {shown}");
        }
        // A folder that cannot be read may have held one.
        assert!(find_transcript_in(&root.join("gone"), "sid").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = root.join("locked/p");
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("sid.jsonl");
            std::fs::write(&file, talk).unwrap();
            let mode = |path: &Path, mode| {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            mode(&file, 0o000);
            assert!(find_transcript_in(&root.join("locked"), "sid").is_err());
            mode(&file, 0o600);
            mode(&dir, 0o000);
            assert!(find_transcript_in(&root.join("locked"), "sid").is_err());
            mode(&dir, 0o700);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The window asks about every task each round. Looked for one by one, or
    /// read again, hundreds of them keep the disk busy all day. But a second
    /// conversation must show in the very next round. The second round below
    /// can read no file and list no folder.
    #[cfg(unix)]
    #[test]
    fn a_round_over_many_sessions_lists_once_and_reads_only_what_changed() {
        use crate::claude_state::inspect_in;
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ao-cli-many-{}", std::process::id()));
        let project = |n: usize| root.join(format!("p{n}"));
        for n in 0..4 {
            std::fs::create_dir_all(project(n)).unwrap();
        }
        let ids: Vec<String> = (0..300).map(|n| format!("many-{n}")).collect();
        let file = |n: usize, id: &str| project(n % 3).join(format!("{id}.jsonl"));
        let said = |text: &str| {
            format!(
                "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{text}\"}}]}}}}\n"
            )
        };
        for (n, id) in ids.iter().enumerate() {
            std::fs::write(file(n, id), said(id)).unwrap();
        }
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let list = || Transcripts(Transcripts::list_in(&root).map_err(|e| e.to_string()));
        let reply = |all: &Transcripts, id: &str| inspect_in(all, id, None).reply.map(|r| r.text);

        let first = list();
        for id in &ids {
            assert_eq!(reply(&first, id).as_deref(), Some(&**id));
        }
        let second = list();
        for (n, id) in ids.iter().enumerate() {
            mode(&file(n, id), 0o000);
        }
        for n in 0..4 {
            // What is in it can be looked at by name, and not listed.
            mode(&project(n), 0o100);
        }
        mode(&root, 0o100);
        let again: Vec<_> = ids.iter().map(|id| reply(&second, id)).collect();
        mode(&root, 0o700);
        for n in 0..4 {
            mode(&project(n), 0o700);
        }
        for (n, id) in ids.iter().enumerate() {
            mode(&file(n, id), 0o600);
        }
        for (id, again) in ids.iter().zip(again) {
            assert_eq!(again.as_deref(), Some(&**id), "it was read again");
        }

        // Added to, and one with a second conversation beside it.
        let mut text = std::fs::read_to_string(file(0, &ids[0])).unwrap();
        text += &said("新的回复");
        std::fs::write(file(0, &ids[0]), text).unwrap();
        let beside = project(3).join(format!("{}.jsonl", ids[1]));
        std::fs::write(&beside, said("另一份")).unwrap();
        let third = list();
        assert_eq!(reply(&third, &ids[0]).as_deref(), Some("新的回复"));
        assert!(third.find(&ids[1]).is_err());
        assert_eq!(inspect_in(&third, &ids[1], None).transcript_at, None);
        assert_eq!(third.find("no-such").unwrap(), None);
        mode(&project(3), 0o000);
        let unread = list().find(&ids[2]);
        mode(&project(3), 0o700);
        assert!(unread.is_err(), "it may have had one");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A ledger line is data: an id with a path in it must not pick the file
    /// that decides where a session came from.
    #[test]
    fn a_transcript_is_looked_up_only_under_the_projects() {
        let root = std::env::temp_dir().join(format!("ao-cli-transcript-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("projects/repo")).unwrap();
        let talk = r#"{"type":"user"}"#;
        std::fs::write(root.join("projects/repo/sid.jsonl"), talk).unwrap();
        std::fs::write(root.join("outside.jsonl"), talk).unwrap();
        let find = |id| find_transcript_in(&root.join("projects"), id).unwrap();
        assert!(find("sid").is_some());
        assert!(find("../../outside").is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `claude` can hang, or leave a daemon holding its output. Waiting on
    /// either would keep a session locked against its own stop.
    #[cfg(unix)]
    #[test]
    fn a_hung_command_or_an_open_pipe_does_not_hold_the_caller() {
        let sh = Path::new("/bin/sh");
        let start = Instant::now();
        let hung = run(
            sh,
            &["-c", "echo said; exec sleep 30"],
            None,
            Duration::from_secs(1),
        );
        match hung {
            Err(RunError::TimedOut { stdout, .. }) => assert_eq!(stdout, "said\n"),
            other => panic!("{other:?}"),
        }
        let took = start.elapsed();
        assert!(took < Duration::from_secs(15), "{took:?}");
        // Outlives the test's patience, so waiting for it would show.
        let start = Instant::now();
        let length = format!("30.{}", std::process::id());
        let left = run(
            sh,
            &["-c", &format!("sleep {length} & echo $!")],
            None,
            Duration::from_secs(20),
        )
        .unwrap();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(15), "{took:?}");
        let daemon: i32 = left.stdout.trim().parse().unwrap();
        assert!(daemon > 1);
        let marker = pixtuoid_core::source::pid_start_marker;
        let started = marker(daemon);
        let found = run(
            Path::new("/bin/ps"),
            &["-ww", "-o", "args=", "-p", &daemon.to_string()],
            None,
            Duration::from_secs(5),
        );
        // It ends by itself. By then its number can be somebody else's.
        if found.is_ok_and(|ps| ps.stdout.trim() == format!("sleep {length}"))
            && started.is_some()
            && marker(daemon) == started
        {
            let daemon = rustix::process::Pid::from_raw(daemon).unwrap();
            rustix::process::kill_process(daemon, rustix::process::Signal::TERM).unwrap();
        }
        // More than a pipe holds: unread, the child would never exit.
        let big = run(
            sh,
            &["-c", "head -c 300000 /dev/zero"],
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(big.stdout.len(), 300_000);
    }
}
