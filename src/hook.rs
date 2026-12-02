//! agent-office's own Claude Code hooks, in place of pixtuoid's plugin and its
//! `pixtuoid-hook` shim: `connect` points every hook event Claude Code fires at
//! `agent-office hook`, which forwards the payload as one line to the office's
//! socket, the line `HookRouter` reads. A socket of its own also lets the office
//! run beside pixtuoid.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

/// The events the reducer reads; the ones pixtuoid's plugin hooks, and the
/// prompt and its end, which keep a figure at its desk for its whole turn.
const EVENTS: [&str; 10] = [
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "Stop",
    "PreToolUse",
    "PostToolUse",
    "Notification",
    "PermissionRequest",
    "SubagentStart",
    "SubagentStop",
];

/// Under the listener's 2 MiB per-connection cap. A larger payload (a huge
/// tool output) is dropped, and the transcript still carries that step.
const STDIN_CAP: u64 = 1024 * 1024;

/// `/tmp/agent-office-<uid>/`, as pixtuoid keeps its socket: not `TMPDIR` or
/// `USER`, which the hook process Claude Code spawns need not share with the
/// window.
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("AGENT_OFFICE_SOCKET").filter(|p| !p.is_empty()) {
        return p.into();
    }
    #[cfg(unix)]
    let dir = format!("/tmp/agent-office-{}", rustix::process::getuid().as_raw());
    #[cfg(not(unix))]
    let dir = std::env::temp_dir().join("agent-office");
    PathBuf::from(dir).join("agent-office.sock")
}

/// The socket's directory, which must be ours alone: in a shared `/tmp` another
/// user could have made it first and would then receive every hook payload.
/// A path from `AGENT_OFFICE_SOCKET` is the user's choice and is not checked.
pub fn prepare_socket_dir(socket: &std::path::Path) -> Result<()> {
    let Some(dir) = socket.parent() else {
        return Ok(());
    };
    if std::env::var_os("AGENT_OFFICE_SOCKET").is_some_and(|p| !p.is_empty()) {
        return Ok(());
    }
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
        .with_context(|| crate::tr!("创建 {} 失败", "could not create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let m = std::fs::symlink_metadata(dir)?;
        let mine = m.uid() == rustix::process::getuid().as_raw();
        if !m.is_dir() || !mine || m.permissions().mode() & 0o077 != 0 {
            anyhow::bail!(crate::tr!(
                "{} 不是只属于你的目录（可能被别人抢先建了）：删掉它，或者用 AGENT_OFFICE_SOCKET 换个路径",
                "{} is not a directory only you own (someone may have made it first): delete it, or pick another path with AGENT_OFFICE_SOCKET",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// `agent-office hook`. Claude Code waits on every hook, so this never fails,
/// prints only the answers a CLI reads (Cursor's go-ahead, a PM's refusal in
/// [`crate::gate`]) and gives up quickly: with no office running the event is
/// simply not seen.
///
/// `source` is the CLI a non-Claude caller speaks for (`--source dsh`): the
/// router reads it from the stamp pixtuoid's shim writes, and an unstamped
/// payload is Claude Code's.
pub fn forward(source: Option<&str>) {
    let mut raw = String::new();
    if std::io::stdin()
        .take(STDIN_CAP)
        .read_to_string(&mut raw)
        .is_err()
    {
        return;
    }
    if source == Some(crate::pipeline::CURSOR_SOURCE)
        && let Ok(v) = serde_json::from_str::<Value>(&raw)
    {
        crate::cursor::record(&v);
        // Cursor reads the answer to the prompt's hook; the prompt also opens
        // the session's turn. Only the task log takes the reply: pixtuoid's
        // decoder refuses an event it does not know.
        if v["hook_event_name"] == crate::cursor::PROMPT_EVENT {
            println!("{}", json!({ "continue": true }));
        }
        if v["hook_event_name"] == crate::cursor::REPLY_EVENT {
            return;
        }
    }
    if source.is_none()
        && let Ok(v) = serde_json::from_str::<Value>(&raw)
        && let Some(reason) = crate::gate::refusal(&v, std::time::SystemTime::now())
    {
        println!("{}", deny(&reason));
        // The call never runs, so the office must not draw it starting.
        return;
    }
    send(&raw, source, &socket_path());
}

/// Claude Code's answer that refuses a tool call, with the reason the model
/// reads in place of the tool's result.
fn deny(reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
}

fn send(raw: &str, source: Option<&str>, socket: &std::path::Path) -> Option<()> {
    let mut v: Value = serde_json::from_str(raw).ok()?;
    if let Some(source) = source {
        v.as_object_mut()?.insert(
            pixtuoid_core::source::decoder::SOURCE_STAMP.to_owned(),
            source.into(),
        );
    }
    // The router keeps this pid on the session for a double-click to walk up
    // to its terminal from. dsh's plugin stamps its own; Claude Code and Codex
    // are found from their own files.
    if source == Some(crate::pipeline::CURSOR_SOURCE)
        && let Some(pid) = cli_pid(std::process::id() as i32, crate::jump::ps_row)
    {
        v.as_object_mut()?
            .entry(pixtuoid_core::source::decoder::PID_STAMP)
            .or_insert(pid.into());
    }
    #[cfg(unix)]
    {
        let mut s = std::os::unix::net::UnixStream::connect(socket).ok()?;
        s.set_write_timeout(Some(Duration::from_millis(500))).ok()?;
        writeln!(s, "{v}").ok()?;
    }
    Some(())
}

/// Shells a CLI may run its hook through, by image name.
const SHELLS: [&str; 7] = ["sh", "bash", "zsh", "dash", "ksh", "fish", "busybox"];

/// The CLI that ran the hook process `me`: its first ancestor that is not a
/// shell. Cursor `eval`s a hook inside a shell that exits after it, which a
/// click would find gone (pixtuoid-hook's `cli_pid`, MIT, pixtuoid authors).
fn cli_pid(me: i32, row_of: impl Fn(i32) -> Option<(i32, String)>) -> Option<i32> {
    // Each row is read once: the parent's row read for its name also says
    // who its parent is. Cursor waits on this hook, once per tool call.
    let (mut parent, _) = row_of(me)?;
    // A real chain has a shell or two in it; the bound ends a corrupt one.
    for _ in 0..8 {
        if parent <= 1 {
            return None;
        }
        let (grandparent, name) = row_of(parent)?;
        if !SHELLS.contains(&name.as_str()) {
            return Some(parent);
        }
        parent = grandparent;
    }
    None
}

fn settings_path() -> Result<PathBuf> {
    Ok(crate::tasks::claude_dir()
        .context(crate::i18n::t(
            "找不到 Claude 配置目录",
            "cannot find the Claude config directory",
        ))?
        .join("settings.json"))
}

/// The settings and their text as read, `None` when the file does not exist.
fn read_settings() -> Result<(PathBuf, Option<String>, Value)> {
    let path = settings_path()?;
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e)
                .with_context(|| crate::tr!("读 {} 失败", "could not read {}", path.display()));
        }
    };
    let v = serde_json::from_str(raw.as_deref().unwrap_or("{}"))
        .with_context(|| crate::tr!("{} 不是合法 JSON", "{} is not valid JSON", path.display()))?;
    Ok((path, raw, v))
}

fn is_ours(command: &str) -> bool {
    command.contains("agent-office") && command.ends_with(" hook")
}

/// Drop our commands, then the groups and events only ours were under.
fn remove_ours(settings: &mut Value) {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let mut emptied = Vec::new();
    for (event, groups) in hooks.iter_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        let before = groups.len();
        groups.retain_mut(|g| {
            let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let had_ours = hs
                .iter()
                .any(|h| h["command"].as_str().is_some_and(is_ours));
            if had_ours {
                hs.retain(|h| !h["command"].as_str().is_some_and(is_ours));
            }
            !had_ours || !hs.is_empty()
        });
        if groups.is_empty() && before > 0 {
            emptied.push(event.clone());
        }
    }
    for event in emptied {
        hooks.shift_remove(&event);
    }
}

fn add_ours(settings: &mut Value, command: &str) -> Result<()> {
    let root = settings.as_object_mut().context(crate::i18n::t(
        "settings.json 顶层不是对象",
        "settings.json is not an object at its top level",
    ))?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context(crate::i18n::t(
            "settings.json 的 hooks 不是对象",
            "hooks in settings.json is not an object",
        ))?;
    for event in EVENTS {
        hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| crate::tr!("hooks.{event} 不是数组", "hooks.{event} is not an array"))?
            .push(json!({
                "matcher": "",
                "hooks": [{"type": "command", "command": command, "timeout": 5}],
            }));
    }
    Ok(())
}

/// Whether every event in [`EVENTS`] reaches us: a connect from an older
/// build lacks the turn's own events, and its figures leave their desks
/// between calls.
pub fn installed() -> bool {
    read_settings().is_ok_and(|(_, _, s)| has_every_event(&s))
}

fn has_every_event(settings: &Value) -> bool {
    EVENTS.iter().all(|event| {
        settings["hooks"][event].as_array().is_some_and(|groups| {
            groups.iter().any(|g| {
                g["hooks"].as_array().is_some_and(|hs| {
                    hs.iter()
                        .any(|h| h["command"].as_str().is_some_and(is_ours))
                })
            })
        })
    })
}

fn write_settings(path: &PathBuf, before: Option<&str>, settings: &Value) -> Result<()> {
    if let Some(before) = before {
        let backup = path.with_extension("json.agent-office.bak");
        // The original's env may hold an API key: the copy is ours, so 0600.
        let tmp = path.with_extension("json.agent-office.bak.tmp");
        crate::atomic::write_private(&backup, &tmp, before.as_bytes()).with_context(|| {
            crate::tr!(
                "备份到 {} 失败",
                "could not back up to {}",
                backup.display()
            )
        })?;
        println!(
            "{}",
            crate::tr!(
                "原文件备份在 {}",
                "Backed up the original to {}",
                backup.display()
            )
        );
    }
    let text = serde_json::to_string_pretty(settings)? + "\n";
    // Claude Code reads this file while running: a rename never shows it half
    // written. A symlinked settings.json (dotfiles) is written through instead,
    // so the link survives.
    let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let result = if linked {
        std::fs::write(path, text)
    } else {
        let tmp = path.with_extension("json.agent-office.tmp");
        crate::atomic::write_keeping_mode(path, &tmp, text.as_bytes())
    };
    result.with_context(|| crate::tr!("写 {} 失败", "could not write {}", path.display()))?;
    println!("{}", crate::tr!("已更新 {}", "Updated {}", path.display()));
    Ok(())
}

/// The path hooks call this binary by. A Homebrew install resolves to a
/// versioned `Cellar/agent-office/<ver>/bin`, which `brew upgrade` deletes;
/// its `opt` link follows upgrades, so hooks keep working without reconnecting.
pub fn exe_for_hooks() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    Ok(brew_opt_path(&exe).filter(|p| p.exists()).unwrap_or(exe))
}

fn brew_opt_path(exe: &std::path::Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    let version = bin.parent()?;
    let formula = version.parent()?;
    let cellar = formula.parent()?;
    if bin.file_name()? != "bin" || cellar.file_name()? != "Cellar" {
        return None;
    }
    Some(
        cellar
            .parent()?
            .join("opt")
            .join(formula.file_name()?)
            .join("bin")
            .join(exe.file_name()?),
    )
}

/// `agent-office connect`: hook this binary in, replacing an earlier install.
pub fn connect() -> Result<()> {
    let exe = exe_for_hooks()?;
    let quoted = exe.display().to_string().replace('\'', "'\\''");
    let command = format!("'{quoted}' hook");
    let (path, raw, mut settings) = read_settings()?;
    remove_ours(&mut settings);
    add_ours(&mut settings, &command)?;
    write_settings(&path, raw.as_deref(), &settings)?;
    println!(
        "{}",
        crate::tr!(
            "hooks 指向 {}；新开的 Claude 会话才生效。移动或删除这个程序后要重新 connect。",
            "Hooks now point to {}; they apply to new Claude sessions. Run connect again after moving or deleting this program.",
            exe.display()
        )
    );
    Ok(())
}

/// `agent-office disconnect`.
pub fn disconnect() -> Result<()> {
    let (path, raw, mut settings) = read_settings()?;
    remove_ours(&mut settings);
    write_settings(&path, raw.as_deref(), &settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `brew upgrade` removes the old Cellar version, so hooks written with it
    /// would silently stop firing; they must point at the stable `opt` link.
    #[test]
    fn brew_cellar_path_maps_to_opt_link() {
        let cellar =
            std::path::Path::new("/opt/homebrew/Cellar/agent-office/0.1.0/bin/agent-office");
        assert_eq!(
            brew_opt_path(cellar).unwrap(),
            std::path::Path::new("/opt/homebrew/opt/agent-office/bin/agent-office")
        );
        let cargo = std::path::Path::new("/Users/me/.cargo/bin/agent-office");
        assert_eq!(brew_opt_path(cargo), None);
    }

    /// The user's own hooks and every other key must come through untouched,
    /// and reconnecting must not stack a second copy of ours.
    #[test]
    fn connect_twice_then_disconnect_leaves_other_hooks_alone() {
        let theirs =
            json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.py"}]});
        let original =
            json!({"model": "opus", "hooks": {"PreToolUse": [theirs.clone()], "PreCompact": []}});
        let mut s = original.clone();
        let cmd = "'/usr/local/bin/agent-office' hook";
        for _ in 0..2 {
            remove_ours(&mut s);
            add_ours(&mut s, cmd).unwrap();
        }
        assert_eq!(s["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(s["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(s["hooks"]["SessionStart"][0]["hooks"][0]["command"], cmd);
        remove_ours(&mut s);
        assert_eq!(s, original);
    }

    /// A group is a matcher plus a list of commands, not a single ownership
    /// unit. Removing the whole mixed group would silently disable the user's
    /// guards; empty groups the user wrote must survive for the same reason.
    #[test]
    fn remove_ours_filters_commands_without_dropping_unrelated_groups() {
        let ours = json!({
            "type": "command",
            "command": "'/usr/local/bin/agent-office' hook",
            "timeout": 5,
        });
        let guard = json!({"type": "command", "command": "guard.py", "timeout": 12});
        let audit = json!({"type": "command", "command": "audit.sh", "async": true});
        let unrelated = json!({
            "matcher": "Write",
            "hooks": [{"type": "command", "command": "format.py"}],
        });
        let unrelated_empty = json!({"matcher": "Custom", "hooks": []});
        let mut s = json!({
            "model": "opus",
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [ours.clone(), guard.clone(), audit.clone()],
                        "keep": "group metadata",
                    },
                    unrelated.clone(),
                ],
                "PostToolUse": [{"matcher": "", "hooks": [ours]}],
                "Notification": [unrelated_empty.clone()],
                "PreCompact": [],
            },
            "other": {"keep": true},
        });
        let expected = json!({
            "model": "opus",
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [guard, audit],
                        "keep": "group metadata",
                    },
                    unrelated,
                ],
                "Notification": [unrelated_empty],
                "PreCompact": [],
            },
            "other": {"keep": true},
        });
        remove_ours(&mut s);
        assert_eq!(s, expected);
    }

    /// Reconnecting removes the previous executable path before adding the
    /// current one. That cleanup must be repeatable without consuming user
    /// commands sharing its old group, and disconnect must leave them intact.
    #[test]
    fn reconnecting_a_mixed_group_is_idempotent_and_disconnect_preserves_users() {
        let cmd = "'/usr/local/bin/agent-office' hook";
        let mixed = json!({
            "matcher": "Bash",
            "hooks": [
                {"type": "command", "command": cmd, "timeout": 5},
                {"type": "command", "command": "guard.py", "timeout": 12},
                {"type": "command", "command": "audit.sh", "async": true},
            ],
            "keep": "group metadata",
        });
        let user_only = json!({
            "matcher": "Bash",
            "hooks": [
                {"type": "command", "command": "guard.py", "timeout": 12},
                {"type": "command", "command": "audit.sh", "async": true},
            ],
            "keep": "group metadata",
        });
        let mut once = json!({"model": "opus", "hooks": {"PreToolUse": [mixed]}});
        remove_ours(&mut once);
        add_ours(&mut once, cmd).unwrap();
        assert_eq!(once["hooks"]["PreToolUse"][0], user_only);

        let mut twice = once.clone();
        remove_ours(&mut twice);
        add_ours(&mut twice, cmd).unwrap();
        assert_eq!(twice, once);

        remove_ours(&mut twice);
        assert_eq!(
            twice,
            json!({"model": "opus", "hooks": {"PreToolUse": [user_only]}})
        );
    }

    /// settings.json's env often holds an API key: connect and disconnect
    /// must not leave it, or the backup of it, readable by other users of
    /// the Mac, and a mode the owner widened on purpose (0640) stays theirs.
    #[cfg(unix)]
    #[test]
    fn rewriting_settings_keeps_its_mode_and_the_backup_is_private() {
        use crate::atomic::tests::{mode, scratch};
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("hook-settings");
        let path = dir.join("settings.json");
        let backup = dir.join("settings.json.agent-office.bak");
        // An older build left a world-readable backup behind.
        std::fs::write(&backup, "{}").unwrap();
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o644)).unwrap();
        for want in [0o600, 0o640] {
            let before = r#"{"env": {"ANTHROPIC_API_KEY": "sk-x"}}"#;
            std::fs::write(&path, before).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(want)).unwrap();
            write_settings(&path, Some(before), &json!({"model": "opus"})).unwrap();
            assert_eq!(mode(&path), want);
            assert_eq!(mode(&backup), 0o600);
            assert_eq!(std::fs::read_to_string(&backup).unwrap(), before);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A settings.json linked from a dotfiles repo must stay a link, with
    /// the change and the target's mode where the link points.
    #[cfg(unix)]
    #[test]
    fn a_linked_settings_file_is_written_through_and_keeps_its_mode() {
        use crate::atomic::tests::{mode, scratch};
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("hook-link");
        let target = dir.join("dotfiles.json");
        let path = dir.join("settings.json");
        std::fs::write(&target, "{}").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        write_settings(&path, Some("{}"), &json!({"model": "opus"})).unwrap();
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::read_to_string(&target).unwrap().contains("opus"));
        assert_eq!(mode(&target), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An install from before the turn's events must read as not connected,
    /// so doctor sends the user back to `connect`.
    #[test]
    fn an_install_missing_an_event_is_not_connected() {
        let cmd = "'/usr/local/bin/agent-office' hook";
        let mut s = json!({});
        add_ours(&mut s, cmd).unwrap();
        assert!(has_every_event(&s));
        s["hooks"].as_object_mut().unwrap().shift_remove("Stop");
        assert!(!has_every_event(&s));
    }

    /// Payloads must reach the router as one line it can parse.
    #[cfg(unix)]
    #[test]
    fn a_forwarded_payload_arrives_as_one_json_line() {
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!("ao-hook-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let pretty = "{\n \"hook_event_name\": \"Stop\",\n \"session_id\": \"s1\"\n}";
        assert!(send(pretty, None, &sock).is_some());
        let (conn, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(conn).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(v["session_id"], "s1");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Unstamped, the router reads a dsh payload as Claude Code's and keys
    /// the figure under the wrong CLI; stamped, the dsh decoder claims it.
    #[cfg(unix)]
    #[test]
    fn a_dsh_payload_arrives_stamped_and_decodes_as_dsh() {
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!("ao-hook-dsh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let raw = r#"{"type":"session_start","sessionId":"session-1","cwd":"/repo"}"#;
        assert!(send(raw, Some("dsh"), &sock).is_some());
        let (conn, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(conn).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(line.trim_end()).unwrap();
        let evs = pixtuoid_core::source::decoder::decode_hook_payload(v).unwrap();
        assert!(
            evs.iter().any(|e| matches!(e,
                pixtuoid_core::AgentEvent::SessionStart { source, session_id, .. }
                    if source == "dsh" && session_id == "session-1")),
            "{evs:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Cursor runs the hook in a shell that exits right after; stamping that
    /// shell would send a double-click to a dead pid. The CLI above it is
    /// what the session's terminal is found from.
    #[test]
    fn the_cli_pid_skips_the_shell_the_hook_ran_in() {
        let rows = std::collections::HashMap::from([
            (50, (40, "agent-office".to_owned())),
            (40, (30, "zsh".to_owned())),
            (30, (20, "cursor-agent".to_owned())),
            (20, (1, "login".to_owned())),
        ]);
        let row_of = |pid| rows.get(&pid).cloned();
        assert_eq!(cli_pid(50, row_of), Some(30));
        // Started straight from launchd: nobody's CLI.
        assert_eq!(cli_pid(20, row_of), None);
    }
}
