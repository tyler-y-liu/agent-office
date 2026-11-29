//! What the `claude` command and its transcripts say about background
//! sessions. Every command here has a deadline: a hung one would hold the
//! operation's locks, or leave the window without its answer.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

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

/// The sessions `session_id` was copied from, its direct source last. `None`
/// when it is no copy, or its transcript cannot be found or read.
pub fn lineage(session_id: &str) -> Option<Vec<String>> {
    let found = transcript(session_id)?;
    let file = std::fs::File::open(&found)
        .inspect_err(|e| eprintln!("agent-office: 读 {} 失败：{e}", found.display()))
        .ok()?;
    let mut head = Vec::new();
    file.take(LINEAGE_HEAD)
        .read_to_end(&mut head)
        .inspect_err(|e| eprintln!("agent-office: 读 {} 失败：{e}", found.display()))
        .ok()?;
    derived_from(&head, session_id)
}

/// The record comes before the copied conversation, about a kilobyte in.
const LINEAGE_HEAD: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct DerivedFrom {
    r#type: String,
    #[serde(rename = "sessionId")]
    session_id: String,
    sessions: Vec<Ancestor>,
}

#[derive(Deserialize)]
struct Ancestor {
    id: String,
}

fn derived_from(head: &[u8], session_id: &str) -> Option<Vec<String>> {
    head.split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<DerivedFrom>(line).ok())
        // A copy of a copy can carry its source's own record along.
        .find(|r| r.r#type == "derived-from" && r.session_id == session_id)
        .map(|r| r.sessions.into_iter().map(|a| a.id).collect::<Vec<_>>())
        .filter(|ids| !ids.is_empty())
}

/// Claude Code's transcript of `session_id`, whichever project it is under.
pub fn transcript(session_id: &str) -> Option<PathBuf> {
    transcript_in(&crate::tasks::projects_root()?, session_id)
}

fn transcript_in(projects: &Path, session_id: &str) -> Option<PathBuf> {
    if !crate::store::valid_id(session_id) {
        return None;
    }
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|project| project.path().join(format!("{session_id}.jsonl")))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The wrong ancestor files a copy under somebody else's task, and a copy
    /// of a copy may carry its source's own record in front of its own.
    #[test]
    fn a_copy_names_its_own_ancestors_with_the_direct_source_last() {
        let head = concat!(
            "{\"type\":\"user\"}\n",
            "not json\n",
            r#"{"type":"derived-from","v":1,"sessionId":"source","sessions":[{"id":"wrong"}]}"#,
            "\n",
            r#"{"type":"derived-from","v":1,"sessionId":"copy","sessions":[{"type":"x","id":"root","via":"fork"},{"type":"x","id":"source","via":"fork"}]}"#,
            "\n{\"cut",
        );
        assert_eq!(
            derived_from(head.as_bytes(), "copy"),
            Some(vec!["root".to_owned(), "source".to_owned()])
        );
        assert_eq!(derived_from(head.as_bytes(), "another"), None);
    }

    /// A ledger line is data: an id with a path in it must not pick the file
    /// that decides where a session came from.
    #[test]
    fn a_transcript_is_looked_up_only_under_the_projects() {
        let root = std::env::temp_dir().join(format!("ao-cli-transcript-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("projects/repo")).unwrap();
        std::fs::write(root.join("projects/repo/sid.jsonl"), "").unwrap();
        std::fs::write(root.join("outside.jsonl"), "").unwrap();
        let projects = root.join("projects");
        assert!(transcript_in(&projects, "sid").is_some());
        assert!(transcript_in(&projects, "../../outside").is_none());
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
        assert!(start.elapsed() < Duration::from_secs(15));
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
        assert!(start.elapsed() < Duration::from_secs(15));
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
