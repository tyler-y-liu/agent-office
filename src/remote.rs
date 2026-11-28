//! The office as one JSON file beside the hook socket, for the remote bridge
//! (`remote/bridge.mjs`) to carry to the web page. Written only when what it
//! says changes, so the bridge uploads news, not the panel's ticking clock.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use pixtuoid_core::{AgentId, SceneState};
use serde::Serialize;

use crate::panel::{self, Group};
use crate::tasks::{TaskViews, extract::TodoState};

/// How often the snapshot is rewritten when nothing changed; the bridge takes
/// a file older than three of these for an office that is not running.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(30);

pub fn state_path() -> PathBuf {
    crate::events::state_dir().join("remote-state.json")
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Snapshot {
    pub agents: Vec<Agent>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Agent {
    /// The host's own session id: what `--resume` and the transcript take.
    pub session_id: String,
    /// Set on a subagent: its parent's session id, so the page can file it
    /// under the session that dispatched it instead of offering it a chat.
    pub parent: Option<String>,
    pub source: String,
    pub label: String,
    pub cwd: String,
    pub group: &'static str,
    /// The panel's chip, its clock cut off: the page counts from `since`.
    pub status: String,
    /// When the current state began, in unix seconds.
    pub since: u64,
    pub role: Option<&'static str>,
    pub line: Option<String>,
    pub outcome: Option<String>,
    pub todos: Vec<Todo>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Todo {
    pub state: &'static str,
    pub text: String,
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn group_id(g: Group) -> &'static str {
    match g {
        Group::Waiting => "waiting",
        Group::Stuck => "stuck",
        Group::Done => "done",
        Group::Working => "working",
        Group::Idle => "idle",
    }
}

pub fn snapshot(
    scene: &SceneState,
    views: &TaskViews,
    seen: &HashMap<AgentId, SystemTime>,
    now: SystemTime,
) -> Snapshot {
    let mut agents: Vec<Agent> = scene
        .agents
        .values()
        .map(|slot| {
            let view = views.get(&slot.agent_id);
            let read = panel::read_since_idle(slot, seen);
            let (status, _) = panel::status(slot, view, read, now);
            Agent {
                session_id: slot.session_id.to_string(),
                parent: slot
                    .parent_id
                    .and_then(|p| scene.agents.get(&p))
                    .map(|p| p.session_id.to_string()),
                source: slot.source.to_string(),
                label: slot.label.text().to_string(),
                cwd: slot.cwd.display().to_string(),
                group: group_id(Group::of(slot, view, now, read)),
                status: crate::events::strip_clock(&status),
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
            }
        })
        .collect();
    // A stable order, so an unchanged office writes the same bytes.
    agents.sort_by(|a, b| a.session_id.cmp(&b.session_id).then(a.label.cmp(&b.label)));
    Snapshot { agents }
}

/// Write `snap` unless it says what `last` already said. Returns the bytes
/// now on disk, for the next call to compare against.
pub fn write_if_changed(
    path: &std::path::Path,
    snap: &Snapshot,
    last: Option<&str>,
) -> std::io::Result<Option<String>> {
    let body = serde_json::to_string(snap).map_err(std::io::Error::other)?;
    if last == Some(body.as_str()) {
        return Ok(None);
    }
    let tmp = path.with_extension("json.tmp");
    crate::atomic::write_private(path, &tmp, body.as_bytes())?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_office_is_not_rewritten() {
        // The bridge uploads on every write; rewriting an unchanged office
        // each tick would push the same state to the phone once a second.
        let dir = std::env::temp_dir().join(format!("ao-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("remote-state.json");
        let snap = Snapshot { agents: vec![] };
        let first = write_if_changed(&path, &snap, None).unwrap();
        assert!(first.is_some());
        std::fs::remove_file(&path).unwrap();
        assert!(write_if_changed(&path, &snap, first.as_deref()).unwrap().is_none());
        assert!(!path.exists(), "an unchanged office must not touch the file");
        let changed = Snapshot { agents: vec![agent("a")] };
        assert!(write_if_changed(&path, &changed, first.as_deref()).unwrap().is_some());
        assert!(std::fs::read_to_string(&path).unwrap().contains(r#""session_id":"a""#));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn agent(id: &str) -> Agent {
        Agent {
            session_id: id.into(),
            parent: None,
            source: "claude-code".into(),
            label: "cc·repo".into(),
            cwd: "/r".into(),
            group: "working",
            status: "写代码".into(),
            since: 0,
            role: None,
            line: None,
            outcome: None,
            todos: vec![],
        }
    }
}

const SAY_USAGE: &str =
    "用法：agent-office say --host claude|cursor --session <id> --dir <目录> -- <消息>";

#[derive(Debug, PartialEq)]
pub struct Say {
    pub host: SayHost,
    pub session: String,
    pub dir: PathBuf,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SayHost {
    Claude,
    Cursor,
}

pub fn parse_say(args: &[&str]) -> anyhow::Result<Say> {
    let (mut host, mut session, mut dir) = (None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--host" => {
                host = Some(match it.next().copied() {
                    Some("claude" | "claude-code") => SayHost::Claude,
                    Some("cursor") => SayHost::Cursor,
                    Some(other) => anyhow::bail!(
                        "{other} 的会话不能从这里续聊：只支持 Claude Code 和 Cursor"
                    ),
                    None => anyhow::bail!("{SAY_USAGE}"),
                })
            }
            "--session" => session = it.next().map(|s| (*s).to_owned()),
            "--dir" => dir = it.next().map(PathBuf::from),
            "--" => break,
            _ => anyhow::bail!("{SAY_USAGE}"),
        }
    }
    let text = it.copied().collect::<Vec<_>>().join(" ");
    let (Some(host), Some(session), Some(dir)) = (host, session, dir) else {
        anyhow::bail!("{SAY_USAGE}");
    };
    // The id lands in argv and in a log file name: only a uuid's shape, so
    // nothing like `-` or `--x` can pass for one.
    anyhow::ensure!(is_uuid(&session), "会话 id 不对：{session}");
    anyhow::ensure!(!text.trim().is_empty(), "消息是空的");
    Ok(Say { host, session, dir, text })
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The arguments that continue `session` with `text`, unattended as a
/// `--submit` dispatch is: nobody is at the Mac to approve a tool.
pub fn say_args(say: &Say) -> Vec<String> {
    match say.host {
        SayHost::Claude => vec![
            "--bg".into(),
            "--resume".into(),
            say.session.clone(),
            "--permission-mode".into(),
            "bypassPermissions".into(),
            // A message is text: `- 列表` or `--add-dir=/` must not parse as a flag.
            "--".into(),
            say.text.clone(),
        ],
        SayHost::Cursor => vec![
            "--print".into(),
            "--trust".into(),
            "--force".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--resume".into(),
            say.session.clone(),
            "--".into(),
            say.text.clone(),
        ],
    }
}

pub fn say_cli(args: &[&str]) -> anyhow::Result<()> {
    let say = parse_say(args)?;
    let dir = say
        .dir
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("没有 {} 这个目录", say.dir.display()))?;
    let id = match say.host {
        SayHost::Claude => {
            let bin = crate::roles::claude_bin()
                .ok_or_else(|| anyhow::anyhow!("找不到 claude 命令：装好 Claude Code"))?;
            crate::roles::claude_signed_in(&bin).map_err(anyhow::Error::msg)?;
            crate::roles::start_bg(&bin, &dir, &say_args(&say)).map_err(anyhow::Error::msg)?
        }
        SayHost::Cursor => {
            say_cursor(&say, &dir)?;
            say.session.clone()
        }
    };
    // `--bg --resume` on a session still open elsewhere runs a copy under a
    // new id. Saying so, and keeping the copy on the ledger, is how its reply
    // can be found at all.
    let copy = id != say.session;
    if copy {
        let row = crate::events::LedgerRow::new(&id, "claude", "", &dir.display().to_string(), &say.text);
        crate::events::append_ledger(&crate::events::ledger_path(), &row)?;
    }
    println!("{}", serde_json::json!({ "ok": true, "session_id": id, "copy": copy }));
    Ok(())
}

#[cfg(unix)]
fn say_cursor(say: &Say, dir: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    let bin = crate::cursor::bin()
        .ok_or_else(|| anyhow::anyhow!("找不到 cursor-agent：装好 Cursor CLI"))?;
    let log_path = crate::events::cursor_log_path(&say.session);
    // Appended: the dispatch's own lines stay for whoever reads why it failed.
    let before = std::fs::metadata(&log_path).map_or(0, |m| m.len());
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)?;
    let mut child = std::process::Command::new(&bin)
        .args(say_args(say))
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    // A turn runs for minutes; only a quick non-zero exit is a failure here.
    match crate::roles::wait_up_to(&mut child, std::time::Duration::from_secs(5))? {
        Some(status) if !status.success() => {
            // Only this run's lines: the last line before it is an old result.
            let all = std::fs::read(&log_path)?;
            let mine = all.get(usize::try_from(before).unwrap_or(0)..).unwrap_or_default();
            let err = crate::roles::last_line(&String::from_utf8_lossy(mine));
            anyhow::bail!(if err.is_empty() { "cursor-agent 续聊失败".into() } else { err })
        }
        _ => Ok(()),
    }
}

#[cfg(not(unix))]
fn say_cursor(_: &Say, _: &std::path::Path) -> anyhow::Result<()> {
    anyhow::bail!("cursor 续聊只支持 macOS / Linux")
}

#[cfg(test)]
mod say_tests {
    use super::*;

    #[test]
    fn a_reply_continues_the_same_session_unattended() {
        // The page's reply must land in the session it was typed under, and
        // run without a prompt: nobody is at the Mac to click Allow.
        let id = "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c";
        let say = parse_say(&["--host", "claude-code", "--session", id, "--dir", "/r", "--", "再", "跑一次"]).unwrap();
        assert_eq!(say.text, "再 跑一次");
        let args = say_args(&say);
        assert_eq!(&args[..3], ["--bg", "--resume", id]);
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "bypassPermissions"]));
        assert_eq!(args.last().unwrap(), "再 跑一次");
        let cursor = say_args(&Say { host: SayHost::Cursor, ..say });
        assert!(cursor.windows(2).any(|w| w == ["--resume", id]));
    }

    #[test]
    fn a_message_that_looks_like_a_flag_stays_a_message() {
        // A markdown list item failed as `unknown option`, and `--add-dir=/`
        // would have changed how the session runs.
        let id = "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c";
        for host in ["claude", "cursor"] {
            let say = parse_say(&["--host", host, "--session", id, "--dir", "/r", "--", "--add-dir=/"]).unwrap();
            let args = say_args(&say);
            let n = args.len();
            assert_eq!(&args[n - 2..], ["--", "--add-dir=/"], "{host}: {args:?}");
        }
    }

    #[test]
    fn hosts_and_ids_that_cannot_be_resumed_are_refused() {
        // dsh and Codex have no resume path here; saying so beats a silent no-op.
        assert!(parse_say(&["--host", "dsh", "--session", "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c", "--dir", "/r", "--", "x"]).is_err());
        // The id becomes a file name and an argument: nothing but a uuid's characters.
        assert!(parse_say(&["--host", "claude", "--session", "../x", "--dir", "/r", "--", "x"]).is_err());
        assert!(parse_say(&["--host", "claude", "--session", "--", "--dir", "/r", "--", "x"]).is_err());
        assert!(parse_say(&["--host", "claude", "--session", "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c", "--dir", "/r", "--", " "]).is_err());
    }
}
