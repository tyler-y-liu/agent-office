//! What `agent-office <command>` does with each first word, as a separate
//! process. Every run has its own home and socket and is killed at a deadline:
//! the mistake these tests are for is a window opening.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const OP: &str = "2e40b521-c145-48f3-a1fa-6ebe3a0d6d5c";
const SID: &str = "1a2b3c4d-5e6f-4a1b-8c2d-0123456789ab";

struct Office {
    root: PathBuf,
}

struct Finished {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Office {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("agent-office-routes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["state", "home", "bin", "claude", "repo"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn spawn(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_agent-office"))
            .args(args)
            .current_dir(self.path("repo"))
            .env_clear()
            .env("AGENT_OFFICE_LANG", "zh")
            .env("AGENT_OFFICE_SUMMARY", "off")
            .env("AGENT_OFFICE_SOCKET", self.path("state/office.sock"))
            .env("HOME", self.path("home"))
            .env("PATH", self.path("bin"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CURSOR_CONFIG_DIR", self.path("cursor"))
            .env("CODEX_HOME", self.path("codex"))
            .env("DSH_HOME", self.path("dsh"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Finished {
        wait(self.spawn(args), args)
    }

    /// Run a control command and return its one line, checked against the
    /// exit code and stderr.
    fn ask(&self, args: &[&str]) -> Value {
        let got = self.run(args);
        assert_eq!(got.stdout.lines().count(), 1, "{args:?}: {}", got.stdout);
        let line: Value = serde_json::from_str(&got.stdout).unwrap();
        assert_eq!(got.code, Some(i32::from(line["ok"] != true)), "{line}");
        if line["ok"] != true {
            // An older bridge shows only stderr.
            assert_eq!(got.stderr.trim_end(), line["error"].as_str().unwrap());
            assert_eq!(line["op"], args[0]);
            for key in ["op_id", "task", "session_id", "code", "retry", "final"] {
                assert!(line.get(key).is_some(), "missing {key}: {line}");
            }
        }
        line
    }

    fn stub(&self, name: &str) {
        let path = self.path("bin").join(name);
        std::fs::write(&path, "#!/bin/sh\necho started\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn ledger_row(&self) {
        std::fs::write(
            self.path("state/dispatched.jsonl"),
            format!(
                r#"{{"session_id":"{SID}","host":"claude","role":"pm","dir":"/r","task":"写接口","ref":17,"at":5,"copy_of":null,"lineage":[]}}"#
            ) + "\n",
        )
        .unwrap();
    }

    /// Everything under the root but the program's inputs, sorted.
    fn files(&self, under: &str) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                }
                out.push(path);
            }
        }
        let (top, mut out) = (self.path(under), Vec::new());
        walk(&top, &mut out);
        let mut names: Vec<String> = out
            .iter()
            .map(|p| p.strip_prefix(&top).unwrap().display().to_string())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Office {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn wait(mut child: Child, args: &[&str]) -> Finished {
    drop(child.stdin.take());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{args:?} did not exit (did it open the window?); killed it");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let (mut stdout, mut stderr) = (String::new(), String::new());
    let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    out.read_to_string(&mut stdout).unwrap();
    err.read_to_string(&mut stderr).unwrap();
    Finished {
        code: status.code(),
        stdout,
        stderr,
    }
}

/// A mistyped command used to open a second office on the user's screen and
/// take the hook events with it. The caller is often an agent nobody watches.
#[test]
fn an_unknown_command_exits_2_and_never_listens_on_the_socket() {
    let office = Office::new("unknown");
    for args in [
        &["task"][..],
        // Once a command. The window's `say --deliver` took its place.
        &["deliver", "--op-id", OP],
        &["--help"],
        &["floating", "stpo"],
        &["--shot", "out.png", "extra"],
    ] {
        let got = office.run(args);
        assert_eq!(got.code, Some(2), "{args:?}: {}", got.stderr);
        assert!(got.stdout.is_empty(), "{args:?}: {}", got.stdout);
        let named = args.iter().find(|a| **a != "floating").unwrap();
        assert!(got.stderr.contains(named), "{args:?}: {}", got.stderr);
        assert_eq!(
            office.files("state"),
            [""; 0],
            "{args:?} got as far as the window"
        );
    }
}

/// Refusing what is unknown must not refuse what people and hooks already
/// run, with or without the old `floating` in front.
#[test]
fn every_existing_command_still_works() {
    let office = Office::new("known");
    office.stub("codex");
    for args in [&["--version"][..], &["floating", "--version"]] {
        let got = office.run(args);
        assert_eq!(got.code, Some(0), "{}", got.stderr);
        assert!(got.stdout.starts_with("agent-office "), "{}", got.stdout);
    }
    for args in [
        &["doctor"][..],
        &["roles"],
        &["connect"],
        &["disconnect"],
        &["connect", "cursor"],
        &["disconnect", "cursor"],
        &["connect", "codex"],
        &["disconnect", "codex"],
        &["connect", "dsh"],
        &["disconnect", "dsh"],
    ] {
        let got = office.run(args);
        assert_eq!(got.code, Some(0), "{args:?}: {}{}", got.stdout, got.stderr);
    }
    // Claude Code waits on every hook: silent, and no failure with no office.
    let mut hook = office.spawn(&["hook"]);
    let payload = br#"{"hook_event_name":"Stop"}"#;
    hook.stdin.take().unwrap().write_all(payload).unwrap();
    let got = wait(hook, &["hook"]);
    assert_eq!(
        (got.code, got.stdout, got.stderr),
        (Some(0), String::new(), String::new())
    );
    for args in [&["connect", "typo"][..], &["dispatch"]] {
        let got = office.run(args);
        assert_eq!(got.code, Some(1), "{args:?}: {}", got.stderr);
        assert!(got.stdout.is_empty(), "{args:?}: {}", got.stdout);
    }
}

/// A task that is not on the ledger is not ours, whatever runs under that
/// id. It is refused before any session is looked at.
#[test]
fn a_task_that_was_never_dispatched_is_refused() {
    let office = Office::new("no-task");
    office.ledger_row();
    let other = "00000000-5e6f-4a1b-8c2d-0123456789ab";
    for task in ["18", other] {
        for (cmd, rest) in [
            ("say", &["--", "x"][..]),
            ("say", &["--queue", "--", "x"]),
            ("redirect", &["--", "x"]),
            ("stop", &[]),
            ("finish", &[]),
            ("unarchive", &[]),
            ("cancel", &["--target", OP]),
        ] {
            let line = office.ask(&[&[cmd, "--task", task, "--op-id", OP], rest].concat());
            assert_eq!(
                (&line["code"], &line["retry"], &line["op_id"]),
                (&"no_such_task".into(), &"never".into(), &OP.into()),
                "{cmd}: {line}"
            );
        }
    }
    assert!(!office.path("state/ops.jsonl").exists());
    let line = office.ask(&["stop", "--task", "18"]);
    let id = line["op_id"].as_str().unwrap();
    assert_eq!(id.len(), 36, "each has an id to ask by");
}

/// A guess at a malformed request could stop another session. It is refused
/// as one, under the id its caller is waiting on.
#[test]
fn a_malformed_operation_is_a_bad_request() {
    let office = Office::new("malformed");
    office.ledger_row();
    for args in [
        &["stop", "--op-id", OP][..],
        &["stop", "--op-id", OP, "--task", "0"],
        &["stop", "--op-id", OP, "--task", "17", "--task", "18"],
        &["stop", "--op-id", OP, "--task", "17", "--force"],
        &["finish", "--op-id", OP, "--task", "17", "--", "x"],
        &["say", "--op-id", OP, "--task", "17", "--", " "],
        &["say", "--op-id", OP, "--", "x"],
        &["redirect", "--op-id", OP, "--task", "17"],
        &["op", "--op-id", OP, "--task", "17"],
        // Queued, the consent would wake old agents at some later time.
        &[
            "say",
            "--op-id",
            OP,
            "--task",
            "17",
            "--queue",
            "--allow-resume",
            "--",
            "x",
        ],
        &["stop", "--op-id", OP, "--task", "17", "--allow-resume"],
        &["op", "--op-id", OP, "--allow-resume"],
        &["tasks", "--op-id", OP, "--json", "--allow-resume"],
        &["cancel", "--op-id", OP, "--task", "17"],
        &["cancel", "--op-id", OP, "--task", "17", "--target", "../x"],
        &["stop", "--op-id", OP, "--task", "17", "--target", SID],
        &[
            "redirect", "--op-id", OP, "--task", "17", "--queue", "--", "x",
        ],
        &["tasks", "--op-id", OP, "--json"],
    ] {
        let line = office.ask(args);
        assert_eq!(line["code"], "bad_request", "{args:?}: {line}");
        assert_eq!(line["op_id"], OP, "{args:?}: {line}");
    }
    for args in [
        &["stop", "--task", "17", "--op-id", "1"][..],
        &["say"],
        &["say", "--host", "claude"],
        &["say", "--task"],
        &["op"],
        &["op", "--op-id", "../x"],
        &["tasks"],
    ] {
        let line = office.ask(args);
        assert_eq!(
            (&line["code"], &line["op_id"]),
            (&"bad_request".into(), &Value::Null)
        );
    }
}

/// The bridge runs this to tell a CLI that takes `--op-id` from an older one,
/// which would make the flag part of a task. It asks on the user's real
/// office, so the question must do nothing, and its answer must not change.
#[test]
fn the_bridges_version_probe_gets_a_receipt_and_has_no_effect() {
    let office = Office::new("probe");
    for has_tasks in [false, true] {
        if has_tasks {
            office.ledger_row();
        }
        let before = office.files("");
        let line = office.ask(&["say", "--task"]);
        assert_eq!((&line["ok"], &line["op"]), (&false.into(), &"say".into()));
        assert_eq!(
            (&line["code"], &line["retry"]),
            (&"bad_request".into(), &"never".into())
        );
        assert_eq!(office.files(""), before, "the probe left something behind");
    }
}

/// The page asks after a timeout. Repeating the request instead would carry
/// out one that never arrived, so this must only look.
#[test]
fn an_operation_query_only_looks() {
    let office = Office::new("op");
    let ask = |id: &str| office.ask(&["op", "--op-id", id]);
    let none = serde_json::json!(
        {"ok": true, "op": "op", "op_id": OP, "state": "none", "receipt": null}
    );
    assert_eq!(ask(OP), none);
    assert_eq!(ask(&OP.to_uppercase()), none);
    assert_eq!(
        office.files("state"),
        [""; 0],
        "a query left something behind"
    );

    let row = |phase: &str, receipt: &str| {
        format!(
            r#"{{"v":1,"at":5,"op_id":"{OP}","kind":"say","phase":"{phase}","session_id":"{SID}","fp":"x","run":null,"copies":[],"receipt":{receipt}}}"#
        ) + "\n"
    };
    let ops = office.path("state/ops.jsonl");
    let queued = row(
        "queued",
        r#"{"ok":true,"queued":true,"blocked_by":"background","other":null}"#,
    );
    std::fs::write(&ops, &queued).unwrap();
    let waiting = ask(OP);
    assert_eq!(
        (&waiting["state"], &waiting["blocked_by"]),
        (&"queued".into(), &"background".into())
    );
    assert_eq!(waiting["receipt"]["queued"], true);
    assert_eq!(waiting.get("other"), Some(&Value::Null));

    let begin = queued.clone() + &row("begin", "null");
    std::fs::write(&ops, &begin).unwrap();
    assert_eq!(ask(OP)["state"], "unknown");
    assert_eq!(office.files("state"), ["ops.jsonl"]);

    // Held by another process, whatever the journal says so far.
    std::fs::create_dir(office.path("state/locks")).unwrap();
    let lock = std::fs::File::create(office.path(&format!("state/locks/op-{OP}.lock"))).unwrap();
    lock.lock().unwrap();
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(600);
    lock.set_modified(long_ago).unwrap();
    assert_eq!(ask(OP)["state"], "running");
    lock.unlock().unwrap();
    assert_eq!(ask(OP)["state"], "unknown");

    // A cancelled message is done, and what is done is that it was not sent.
    let cancelled = r#"{"ok":false,"queued":false,"code":"cancelled","retry":"new_op"}"#;
    let journal = queued + &row("end", cancelled);
    std::fs::write(&ops, &journal).unwrap();
    let done = ask(OP);
    assert_eq!(
        (&done["state"], &done["receipt"]["ok"]),
        (&"done".into(), &false.into())
    );
    assert_eq!(done["receipt"]["code"], "cancelled");
    assert!(
        done.get("blocked_by").is_none(),
        "it waits for nothing: {done}"
    );

    let journal = begin + &row("end", r#"{"ok":false,"code":"busy","retry":"new_op"}"#);
    std::fs::write(&ops, &journal).unwrap();
    let done = ask(OP);
    assert_eq!(
        (&done["ok"], &done["state"]),
        (&true.into(), &"done".into())
    );
    assert_eq!(
        done["receipt"],
        serde_json::json!({"ok": false, "code": "busy", "retry": "new_op"})
    );
    assert_eq!(std::fs::read_to_string(&ops).unwrap(), journal);
}

/// Hermes lists tasks by number to ask which one is meant, also when the
/// office is down. An old snapshot's `running` would be a guess by then.
#[test]
fn tasks_come_from_a_fresh_snapshot_or_claim_no_run_state() {
    let office = Office::new("tasks");
    office.ledger_row();
    let list = |args: &[&str]| office.ask(&[&["tasks", "--json"], args].concat())["tasks"].clone();

    let offline = list(&[]);
    assert_eq!(
        offline,
        serde_json::json!([{
            "task": 17, "session_id": SID, "host": "claude", "role": "pm", "dir": "/r",
            "title": "写接口", "at": 5, "turn": 0, "group": "ended", "run": "unknown",
            "outcome": null, "by": null, "since": 5, "text": "", "wait": null, "ask": null,
            "background": false, "resumes_agents": false, "archived": false, "copy_of": null, "lineage": [], "queued": null, "can": [],
        }])
    );

    let mut live = offline[0].clone();
    live["run"] = "waiting".into();
    live["ask"] = serde_json::json!({"id": "toolu_1", "questions": [{
        "header": "h", "question": "q", "multi": false,
        "options": [{"label": "l", "description": "d"}],
    }]});
    let path = office.path("state/remote-state.json");
    let snapshot = serde_json::json!({"agents": [], "tasks": [live]});
    std::fs::write(&path, snapshot.to_string()).unwrap();
    assert_eq!(list(&[]), snapshot["tasks"]);

    // A message queued since then shows at once, or it could not be cancelled.
    // One the snapshot knows too is held up by what the snapshot says.
    let ops = office.path("state/ops.jsonl");
    let queued = format!(
        r#"{{"v":1,"at":7,"op_id":"{OP}","kind":"say","phase":"queued","session_id":"{SID}","fp":"x","receipt":{{"ok":true,"queued":true,"blocked_by":"locked","other":null}}}}"#
    );
    std::fs::write(&ops, queued + "\n").unwrap();
    std::fs::create_dir(office.path("state/queue")).unwrap();
    std::fs::write(
        office.path(&format!("state/queue/{OP}.json")),
        format!(
            r#"{{"v":1,"op_id":"{OP}","session_id":"{SID}","text":"再跑一次","turn_key":null,"question_key":null}}"#
        ),
    )
    .unwrap();
    let mut waiting = serde_json::json!(
        {"op_id": OP, "text": "再跑一次", "at": 7, "blocked_by": "locked", "other": null}
    );
    let mut live = snapshot["tasks"][0].clone();
    live["can"] = serde_json::json!(["queue", "stop"]);
    let save = |live: &Value| {
        std::fs::write(&path, serde_json::json!({"tasks": [live]}).to_string()).unwrap();
    };
    save(&live);
    let shown = list(&[])[0].clone();
    assert_eq!(shown["queued"], waiting);
    assert_eq!(shown["can"], serde_json::json!(["stop", "cancel"]));
    waiting["blocked_by"] = "background".into();
    live["queued"] = waiting.clone();
    save(&live);
    assert_eq!(list(&[])[0]["queued"], waiting);
    std::fs::remove_file(&ops).unwrap();
    live["can"] = serde_json::json!(["stop", "cancel"]);
    save(&live);
    let shown = list(&[])[0].clone();
    assert_eq!(
        (&shown["queued"], &shown["can"]),
        (&Value::Null, &serde_json::json!(["stop"]))
    );

    let file = std::fs::File::options().write(true).open(&path).unwrap();
    let stopped = std::time::SystemTime::now() - Duration::from_secs(96);
    file.set_modified(stopped).unwrap();
    assert_eq!(list(&[]), offline, "the office that wrote it has stopped");

    // The snapshot this build's window still writes has no tasks at all.
    std::fs::write(&path, r#"{"agents":[]}"#).unwrap();
    assert_eq!(list(&[]), offline);

    let finish = format!(
        r#"{{"v":1,"at":9,"op_id":"{OP}","kind":"finish","phase":"end","session_id":"{SID}","fp":"x","receipt":{{"ok":true}}}}"#
    );
    std::fs::write(office.path("state/ops.jsonl"), finish + "\n").unwrap();
    assert_eq!(list(&[]), serde_json::json!([]));
    assert_eq!(list(&["--all"])[0]["archived"], true);
}

/// Two phones can dispatch at once, each through a process of its own. And
/// with the socket moved, all of it stays there: a test that reached the home
/// directory, or imported `/tmp`, would mix with the user's real tasks.
#[test]
fn dispatches_at_once_get_their_own_numbers_and_stay_beside_the_socket() {
    let office = Office::new("dispatch");
    office.stub("cursor-agent");
    let connected = office.run(&["connect", "cursor"]);
    assert_eq!(connected.code, Some(0), "{}", connected.stderr);
    let home = office.files("home");
    let listener =
        std::os::unix::net::UnixListener::bind(office.path("state/office.sock")).unwrap();

    let repo = office.path("repo").display().to_string();
    #[rustfmt::skip]
    let args = [
        "dispatch", "--submit", "--role", "backend", "--agent", "cursor", "--dir", &repo, "--", "写接口",
    ];
    let children: Vec<Child> = (0..6).map(|_| office.spawn(&args)).collect();
    let mut sessions: Vec<String> = children
        .into_iter()
        .map(|child| {
            let got = wait(child, &args);
            assert_eq!(got.code, Some(0), "{}{}", got.stdout, got.stderr);
            let receipt: Value = serde_json::from_str(&got.stdout).unwrap();
            receipt["session_id"].as_str().unwrap().to_owned()
        })
        .collect();
    drop(listener);

    let text = std::fs::read_to_string(office.path("state/dispatched.jsonl")).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let refs: Vec<u64> = rows.iter().map(|r| r["ref"].as_u64().unwrap()).collect();
    assert_eq!(refs, [1, 2, 3, 4, 5, 6], "{text}");
    let mut recorded: Vec<String> = rows
        .iter()
        .map(|r| r["session_id"].as_str().unwrap().to_owned())
        .collect();
    recorded.sort();
    sessions.sort();
    assert_eq!(recorded, sessions, "a receipt and the ledger disagree");

    let mut want: Vec<String> = sessions
        .iter()
        .map(|id| format!("cursor-{id}.log"))
        .chain(
            [
                "dispatched.jsonl",
                "locks",
                "locks/ledger.lock",
                "office.sock",
            ]
            .map(str::to_owned),
        )
        .collect();
    want.sort();
    assert_eq!(office.files("state"), want, "no import, and nothing else");
    assert_eq!(
        office.files("home"),
        home,
        "a dispatch wrote to the home directory"
    );
}
