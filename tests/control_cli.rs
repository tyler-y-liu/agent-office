//! The control commands as the bridge and Hermes run them: separate
//! processes, against a stand-in `claude`, `cursor-agent` or DSH Host.
//!
//! Nothing here can reach a real one. Every run has its own home, socket and
//! configuration, and a `PATH` with only the stand-ins, which is looked in
//! first.
//!
//! The stand-ins' processes are never signalled by a test. Each ends by
//! itself once its own file is gone, or after a few minutes. Only commands
//! this file started and still holds are killed.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::{Started, write_exe};

const SID: &str = "1a2b3c4d-5e6f-4a1b-8c2d-0123456789ab";
const SHORT: &str = "1a2b3c4d";
const COPY: &str = "c0c0c0c0-5e6f-4a1b-8c2d-0123456789ab";
const COPY_SHORT: &str = "c0c0c0c0";
const ROOT: &str = "20000000-5e6f-4a1b-8c2d-0123456789ab";

/// `claude` as it was seen to behave: `stop` is done about a second before
/// the process is, and `--bg --resume` starts another one. A test changes one
/// step by writing `on_agents`, `on_stop` or `on_wake`, which run in its place
/// with the same functions.
const CLAUDE: &str = r#"#!/bin/sh
PATH=/bin:/usr/bin
# row <short> <session> <status> <state> <pid> [kind]
row() {
    r="{\"id\":\"$1\",\"sessionId\":\"$2\",\"kind\":\"${6:-background}\""
    [ -n "$3" ] && r="$r,\"status\":\"$3\""
    [ -n "$4" ] && r="$r,\"state\":\"$4\""
    [ -n "$5" ] && r="$r,\"pid\":$5"
    printf '%s}' "$r" > "$STUB/row.$$"
    mv "$STUB/row.$$" "$STUB/rows/$1"
}
start() {
    # The test is over, and nothing would end what is started now.
    [ -d "$STUB/rows" ] || exit 9
    life="$STUB/lives/$1.$$"
    : > "$life"
    "$STUB/session" "$life" < /dev/null > /dev/null 2>&1 &
    pid=$!
    echo "$pid" >> "$STUB/pids"
    echo "$pid" > "$STUB/pid.$1"
    echo "$life" > "$STUB/life.$1"
}
# say <session> <text>: a message, its reply and the end of the turn.
say() {
    n=$(($(cat "$STUB/n") + 1))
    echo "$n" > "$STUB/n"
    at=$(printf '2026-01-02T%02d:%02d:%02d.000Z' $((n / 3600)) $((n / 60 % 60)) $((n % 60)))
    {
        printf '{"type":"user","uuid":"w%s","timestamp":"%s","origin":{"kind":"human"},"message":{"content":"%s"}}\n' "$n" "$at" "$2"
        printf '{"type":"assistant","message":{"content":[{"type":"text","text":"收到"}]}}\n'
        printf '{"type":"system","subtype":"turn_duration"}\n'
    } >> "$CLAUDE_CONFIG_DIR/projects/p/$1.jsonl"
}
# down <short> <session> <state>
down() {
    row "$1" "$2" "" "$3" ""
    if [ -f "$STUB/life.$1" ]; then
        life=$(cat "$STUB/life.$1")
        after=$(cat "$STUB/exit_after")
        (sleep "$after"; [ -n "$life" ] && rm -f "$life") < /dev/null > /dev/null 2>&1 &
    fi
    echo "stopped $1"
}
woken() { printf 'backgrounded \302\267 %s \302\267 task\n' "$1"; }
case "$1" in
auth)
    [ -f "$STUB/on_auth" ] && . "$STUB/on_auth"
    echo '{"loggedIn": true}'
    exit 0
    ;;
agents)
    echo x >> "$STUB/agents"
    [ -f "$STUB/on_agents" ] && . "$STUB/on_agents"
    printf '['
    sep=
    for f in "$STUB"/rows/*; do
        [ -f "$f" ] || continue
        printf '%s' "$sep"
        cat "$f"
        sep=,
    done
    echo ']'
    exit 0
    ;;
stop)
    echo "stop $2" >> "$STUB/calls"
    [ -f "$STUB/on_stop" ] && . "$STUB/on_stop"
    down "$2" "$STUB_SID" done
    exit 0
    ;;
daemon)
    echo "$*" >> "$STUB/calls"
    [ -f "$STUB/on_daemon" ] && . "$STUB/on_daemon"
    exit 9
    ;;
--bg)
    old=$(cat "$STUB/pid.$STUB_SHORT" 2> /dev/null)
    alive=
    # A killed process stays as a zombie until it is waited for.
    case "$(ps -o stat= -p "${old:-0}" 2> /dev/null)" in '' | Z*) ;; *) alive=' early' ;; esac
    echo "wake$alive" >> "$STUB/calls"
    printf '%s\0' "$@" >> "$STUB/args"
    printf '\n' >> "$STUB/args"
    [ -f "$STUB/on_wake" ] && . "$STUB/on_wake"
    start "$STUB_SHORT"
    say "$STUB_SID" "wake"
    row "$STUB_SHORT" "$STUB_SID" idle done "$pid"
    woken "$STUB_SHORT"
    exit 0
    ;;
attach)
    # Draws, takes one pasted line as typed at its prompt, and stays until
    # it is sent away. The session's own process is not touched.
    echo "attach $2" >> "$STUB/calls"
    [ -f "$STUB/on_attach" ] && . "$STUB/on_attach"
    echo attached
    IFS= read -r line || exit 0
    esc=$(printf '\033')
    text=${line#"$esc[200~"}
    text=${text%"$esc[201~"}
    printf '%s\n' "$text" >> "$STUB/typed"
    [ -f "$STUB/on_typed" ] && . "$STUB/on_typed"
    say "$STUB_SID" "$text"
    n=0
    while [ -d "$STUB/rows" ] && [ $n -lt 600 ]; do
        n=$((n + 1))
        sleep 0.1
    done
    exit 0
    ;;
esac
echo "other $*" >> "$STUB/calls"
exit 9
"#;

/// A session's process: there for as long as its file is.
const SESSION: &str = r#"#!/bin/sh
PATH=/bin:/usr/bin
[ -n "$1" ] || exit 9
[ "$2" = stubborn ] && trap '' TERM
n=0
while [ -e "$1" ] && [ $n -lt 3000 ]; do
    n=$((n + 1))
    sleep 0.1
done
"#;

/// The same as one process that starts nothing, so what is below a session
/// can be listed the same way every time.
const STILL: &str = r#"#!/usr/bin/perl
my ($life) = @ARGV or exit 9;
for (1 .. 3000) { last unless -e $life; select(undef, undef, undef, 0.1); }
"#;

/// A command that hangs, until it is killed or the test is over.
const HUNG: &str = r#"n=0
while [ -d "$STUB/rows" ] && [ $n -lt 600 ]; do
    n=$((n + 1))
    sleep 0.1
done
exit 9"#;

/// Stays in this step for as long as the test needs, and goes no further
/// than that: the command it was run by is dead by then.
const HANG: &str = r#"touch "$STUB/here"
n=0
while [ -d "$STUB/rows" ] && [ $n -lt 200 ]; do
    n=$((n + 1))
    sleep 0.1
done
exit 9"#;

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Office {
    root: PathBuf,
    /// The end of the folder's name, of this test and this run alone.
    tag: String,
    listener: Option<UnixListener>,
}

/// Stops the test unless `root` can only be a folder of its own. Everything
/// in it is deleted in the end, and that ends every process that looks at it.
fn check_root(root: &Path, tag: &str) {
    let temp = std::env::temp_dir();
    let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let own = !tag.is_empty() && name.starts_with("ao-ctl-") && name.ends_with(tag);
    let placed = temp.is_absolute()
        && temp.parent().is_some()
        && root.is_absolute()
        && root.parent() == Some(temp.as_path());
    let real = std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir());
    assert!(own && placed && real, "not this test's folder: {root:?}");
}

fn op_id() -> String {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{:08x}-0000-4000-8000-{n:012x}", std::process::id())
}

/// As `Command::output`, without waiting for anybody else's copy of a pipe.
fn output(command: &mut Command) -> Output {
    let mut child = common::start(command.stdin(Stdio::null()), &std::env::temp_dir());
    let status = child.wait().unwrap();
    let [stdout, stderr] = child.read();
    Output {
        status,
        stdout,
        stderr,
    }
}

fn ps(pid: i32, column: &str) -> String {
    let out = output(Command::new("/bin/ps").args(["-ww", "-o", column, "-p", &pid.to_string()]));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn alive(pid: i32) -> bool {
    let stat = ps(pid, "stat=");
    !stat.is_empty() && !stat.starts_with('Z')
}

fn gone(pid: i32) -> bool {
    let start = Instant::now();
    while alive(pid) {
        if start.elapsed() > Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

impl Office {
    /// A task that is done and idle, with its window running.
    fn new(name: &str) -> Self {
        // Short: a socket's path may have about a hundred characters.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tag = format!("-{:x}-{:x}", std::process::id(), now.subsec_micros() ^ n);
        let root = std::env::temp_dir().join(format!("ao-ctl-{name}{tag}"));
        // Not `create_dir_all`: one that is there already is not ours.
        std::fs::create_dir(&root).unwrap();
        check_root(&root, &tag);
        for dir in [
            "state",
            "home",
            "bin",
            "claude/projects/p",
            "repo",
            "stub/rows",
            "stub/lives",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let office = Self {
            listener: Some(UnixListener::bind(root.join("state/s.sock")).unwrap()),
            root,
            tag,
        };
        write_exe(&office.path("stub/session"), SESSION);
        write_exe(&office.path("stub/still"), STILL);
        write_exe(&office.path("bin/claude"), CLAUDE);
        office.stub("n", "0");
        office.stub("exit_after", "0.1");
        office.ledger(&[office.task(SID, 17, "写接口")]);
        office.transcript(SID, &[human(0, "写接口"), says("做完了"), over()]);
        office.job(json!({"tasks":0,"queued":0,"kinds":[],"drainableMonitors":0}));
        office.live("idle", "done");
        office
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn stub(&self, name: &str, text: &str) {
        std::fs::write(self.path("stub").join(name), text).unwrap();
    }

    fn unstub(&self, name: &str) {
        let _ = std::fs::remove_file(self.path("stub").join(name));
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn task(&self, sid: &str, number: u64, title: &str) -> Value {
        json!({"session_id":sid,"host":"claude","role":"backend",
            "dir":self.path("repo").display().to_string(),"task":title,
            "ref":number,"at":5,"copy_of":null,"lineage":[]})
    }

    fn ledger(&self, rows: &[Value]) {
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(self.path("state/dispatched.jsonl"), text).unwrap();
    }

    fn transcript_path(&self, sid: &str) -> PathBuf {
        self.path(&format!("claude/projects/p/{sid}.jsonl"))
    }

    fn transcript(&self, sid: &str, lines: &[Value]) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(self.transcript_path(sid), text).unwrap();
    }

    fn append(&self, sid: &str, lines: &[Value]) {
        let path = self.transcript_path(sid);
        let mut file = std::fs::File::options().append(true).open(path).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn job(&self, flight: Value) {
        self.job_state("done", flight);
    }

    fn job_state(&self, state: &str, flight: Value) {
        let dir = self.path("claude/jobs").join(SHORT);
        std::fs::create_dir_all(&dir).unwrap();
        let job = json!({"sessionId":SID,"state":state,"inFlight":flight});
        std::fs::write(dir.join("state.json"), job.to_string()).unwrap();
    }

    fn row(&self, short: &str, row: Value) {
        let mut all = json!({"id":short,"sessionId":SID,"kind":"background"});
        for (key, value) in row.as_object().unwrap() {
            all[key] = value.clone();
        }
        std::fs::write(self.path("stub/rows").join(short), all.to_string()).unwrap();
    }

    /// A process outside this test's own children: when it ends it is gone,
    /// as a session's is, and not a zombie waiting for this test. Its file is
    /// made here and removed to end it.
    fn orphan(&self, script: &str, life: &str) -> i32 {
        std::fs::write(self.path("stub/lives").join(life), "").unwrap();
        let script = format!("{script} < /dev/null > /dev/null 2>&1 & echo $!");
        let out = output(
            Command::new("/bin/sh")
                .args(["-c", &script])
                .env("STUB", self.path("stub"))
                .env("LIFE", self.path("stub/lives").join(life)),
        );
        let pid = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        self.note_pid(pid);
        pid
    }

    /// Only to wait for it in the end.
    fn note_pid(&self, pid: i32) {
        let path = self.path("stub/pids");
        let mut options = std::fs::File::options();
        let mut file = options.create(true).append(true).open(path).unwrap();
        writeln!(file, "{pid}").unwrap();
    }

    /// Give the session a process of its own.
    fn live(&self, status: &str, state: &str) -> i32 {
        let life = format!("live.{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let pid = self.orphan("\"$STUB/session\" \"$LIFE\"", &life);
        self.give(pid, &life, status, state);
        pid
    }

    fn give(&self, pid: i32, life: &str, status: &str, state: &str) {
        let life = self.path("stub/lives").join(life);
        self.stub(&format!("life.{SHORT}"), &life.display().to_string());
        self.live_as(pid, status, state);
    }

    fn live_as(&self, pid: i32, status: &str, state: &str) {
        self.stub(&format!("pid.{SHORT}"), &pid.to_string());
        self.row(SHORT, json!({"status":status,"state":state,"pid":pid}));
    }

    fn down(&self, state: &str) {
        self.unstub(&format!("pid.{SHORT}"));
        self.unstub(&format!("life.{SHORT}"));
        self.row(SHORT, json!({"state":state}));
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-office"));
        command
            .args(args)
            .current_dir(self.path("repo"))
            .env_clear()
            .env("AGENT_OFFICE_LANG", "zh")
            .env("AGENT_OFFICE_SUMMARY", "off")
            .env("AGENT_OFFICE_SOCKET", self.path("state/s.sock"))
            .env("HOME", self.path("home"))
            .env("PATH", self.path("bin"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CURSOR_CONFIG_DIR", self.path("cursor"))
            .env("CODEX_HOME", self.path("codex"))
            .env("DSH_HOME", self.path("dsh"))
            .env("STUB", self.path("stub"))
            .env("STUB_SID", SID)
            .env("STUB_SHORT", SHORT)
            .stdin(Stdio::null());
        command
    }

    fn spawn(&self, args: &[&str]) -> Started {
        self.start(&mut self.command(args))
    }

    fn start(&self, command: &mut Command) -> Started {
        common::start(command, &self.root)
    }

    /// Run a control command and return its one line, checked against the
    /// exit code and stderr.
    /// For one command at a time: `sent` is also checked against what the
    /// stand-in saw, which knows nothing of codes and wording.
    fn ask(&self, args: &[&str]) -> Value {
        let (started, used) = (self.started(), self.used());
        let line = answer(self.spawn(args), args);
        let says = line["op"] == "say" || line["op"] == "redirect";
        // A Host starts nothing here. What it answers is checked with it.
        if says && line["replayed"] != true && !self.path("dsh").exists() {
            let began = used.iter().any(|id| line["op_id"] == id.as_str());
            let want = match (self.started() - started, line["ok"] == true) {
                // Not by this one. An earlier one under its id may have.
                (0, _) if began => Value::Null,
                (0, _) => false.into(),
                (1, true) => true.into(),
                (1, false) => Value::Null,
                (n, _) => panic!("started {n} times: {line}"),
            };
            assert_eq!(line["sent"], want, "{args:?}: {line}");
        }
        line
    }

    /// How often the stand-in was started with a message.
    fn started(&self) -> usize {
        let calls = self.calls();
        let sends = |call: &&String| call.starts_with("wake") || *call == "run";
        // An attach that took nothing typed sent nothing.
        calls.iter().filter(sends).count() + self.read("stub/typed").lines().count()
    }

    /// The operations that have begun by now.
    fn used(&self) -> Vec<String> {
        let journal = self.read("state/ops.jsonl");
        let rows = journal
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok());
        rows.filter(|r| r["phase"] != "queued")
            .filter_map(|r| Some(r["op_id"].as_str()?.to_owned()))
            .collect()
    }

    fn say(&self, rest: &[&str]) -> Value {
        self.ask(&[&["say", "--task", "17"], rest].concat())
    }

    fn do_it(&self, cmd: &str) -> Value {
        match cmd {
            "say" | "redirect" => self.ask(&[cmd, "--task", "17", "--", "改一下"]),
            _ => self.ask(&[cmd, "--task", "17"]),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.read("stub/calls").lines().map(str::to_owned).collect()
    }

    /// The arguments of each `--bg`.
    fn wakes(&self) -> Vec<Vec<String>> {
        self.read("stub/args")
            .split("\0\n")
            .filter(|call| !call.is_empty())
            .map(|call| call.split('\0').map(str::to_owned).collect())
            .collect()
    }

    fn ops(&self) -> Vec<Value> {
        let ops = self.read("state/ops.jsonl");
        ops.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn state(&self, id: &str) -> Value {
        // A query leaves an operation alone for the first seconds.
        let lock = self.path(&format!("state/locks/op-{id}.lock"));
        if let Ok(file) = std::fs::File::options().write(true).open(lock) {
            let before = std::time::SystemTime::now() - Duration::from_secs(60);
            file.set_modified(before).unwrap();
        }
        self.ask(&["op", "--op-id", id])["state"].clone()
    }

    fn wait_for(&self, what: &str) {
        let start = Instant::now();
        while !self.path(what).exists() {
            let took = start.elapsed();
            assert!(took < Duration::from_secs(20), "no {what} in {took:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn queue(&self, text: &str) -> String {
        let id = op_id();
        let queued = self.say(&["--queue", "--op-id", &id, "--", text]);
        assert_eq!(queued["queued"], true, "{queued}");
        id
    }

    /// Typed into its running process by `claude attach`, which nothing else
    /// was asked of: what runs beside its turn goes on. The calls and the
    /// transcript are put back as they were.
    fn typed_in(&self, line: &Value, text: &str, why: &str) {
        assert_eq!((&line["ok"], &line["sent"]), (&true.into(), &true.into()), "{why}: {line}");
        assert_eq!(self.calls(), [format!("attach {SHORT}")], "{why}");
        assert_eq!(self.read("stub/typed"), format!("{text}\n"), "{why}");
        let _ = std::fs::remove_file(self.path("stub/calls"));
        let _ = std::fs::remove_file(self.path("stub/typed"));
    }

    /// Asks with `args`, which end in `text`, and checks that it was typed
    /// in. The transcript is put back as it was.
    fn ask_typed(&self, args: &[&str], why: &str) {
        let was = std::fs::read(self.transcript_path(SID)).unwrap();
        let line = self.ask(args);
        self.typed_in(&line, args.last().unwrap(), why);
        std::fs::write(self.transcript_path(SID), was).unwrap();
    }

    /// Nothing was asked of any session.
    fn untouched(&self, why: &str) {
        assert_eq!(self.calls(), [""; 0], "{why}");
    }
}

impl Drop for Office {
    /// Also after a failed assertion. Nothing is signalled: with the folder
    /// gone, whatever still runs here ends by itself and starts nothing more.
    fn drop(&mut self) {
        use pixtuoid_core::source::pid_start_marker;
        drop(self.listener.take());
        let pids = self.read("stub/pids");
        let pids = pids.lines().filter_map(|l| l.parse().ok());
        let left: Vec<(i32, u64)> = pids
            .filter_map(|pid| Some((pid, pid_start_marker(pid)?)))
            .collect();
        check_root(&self.root, &self.tag);
        // A stand-in may be writing one last file.
        let start = Instant::now();
        while std::fs::remove_dir_all(&self.root).is_err() && self.root.exists() {
            if start.elapsed() > Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let still = |(pid, start): &(i32, u64)| pid_start_marker(*pid) == Some(*start);
        while left.iter().any(still) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let rest: Vec<_> = left.into_iter().filter(still).collect();
        let clean = rest.is_empty() && !self.root.exists();
        if std::thread::panicking() {
            if !clean {
                eprintln!("left behind: {:?} {rest:?}", self.root);
            }
        } else {
            assert!(clean, "left behind: {:?} {rest:?}", self.root);
        }
    }
}

fn answer(mut child: Started, args: &[&str]) -> Value {
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(100) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{args:?} did not finish");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let [stdout, stderr] = child.read().map(|text| String::from_utf8(text).unwrap());
    assert_eq!(stdout.lines().count(), 1, "{args:?}: {stdout}{stderr}");
    let line: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(status.success(), line["ok"] == true, "{line}");
    if line["ok"] != true {
        // An older bridge shows only stderr.
        let error = line["error"].as_str().unwrap();
        assert!(stderr.trim_end().ends_with(error), "{stderr}\n{line}");
        for key in ["op", "op_id", "code", "retry", "final"] {
            assert!(line.get(key).is_some(), "missing {key}: {line}");
        }
    }
    // Null is an answer. Left out, it is an older receipt, or another kind.
    if let Some(sent) = line.get("sent") {
        assert!(sent.is_boolean() || sent.is_null(), "{line}");
        let own = ["say", "redirect", "deliver"]
            .iter()
            .any(|op| line["op"] == *op);
        assert!(own, "{line}");
        assert!(line["queued"] != true || sent == false, "{line}");
    } else {
        let other = line["op"] != "say" && line["op"] != "redirect";
        assert!(other || line["replayed"] == true, "{line}");
    }
    // To read the receipts in a report: `SHOW=1 … -- --nocapture`.
    if std::env::var_os("SHOW").is_some() {
        println!("{args:?}\n{line}");
    }
    line
}

fn human(second: u32, text: &str) -> Value {
    let at = format!("2026-01-01T00:{:02}:{:02}.000Z", second / 60, second % 60);
    json!({"type":"user","uuid":format!("u{second}"),"timestamp":at,
        "origin":{"kind":"human"},"message":{"content":text}})
}

fn says(text: &str) -> Value {
    json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}})
}

fn over() -> Value {
    json!({"type":"system","subtype":"turn_duration"})
}

fn launched(agent: &str) -> Value {
    json!({"type":"user","toolUseResult":{"status":"async_launched","isAsync":true,
        "agentId":agent},"message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}})
}

fn code(line: &Value) -> (&str, &str) {
    let word = |key: &str| line[key].as_str().unwrap_or("");
    (word("code"), word("retry"))
}

// ── how these tests read an answer ──

/// A process a command leaves behind can hold its output open, and so can one
/// of another test that was started at the same moment. Waited for, it counts
/// as the command's own time, which then fails a limit that was kept.
#[test]
fn what_outlives_a_command_never_holds_its_answer() {
    let office = Office::new("outlives");
    let said =
        r#"{"ok":false,"op":"op","op_id":null,"code":"x","retry":"x","final":null,"error":"坏了"}"#;
    let script =
        format!("sleep 3 & echo $! > \"$STUB/left\"; echo '{said}'; echo 坏了 >&2; exit 1");
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &script])
        .env("STUB", office.path("stub"));
    let start = Instant::now();
    let line = answer(office.start(&mut command), &["-c"]);
    let took = start.elapsed();
    assert_eq!(line["error"], "坏了", "all of both outputs: {line}");
    let left: i32 = office.read("stub/left").trim().parse().unwrap();
    assert!(alive(left), "it waited for what was left: {took:?}");
    assert!(took < Duration::from_secs(3), "{took:?}");
}

/// The other way round: a slow command has to look slow, or no limit on its
/// time would mean anything.
#[test]
fn all_the_time_a_command_takes_is_counted() {
    let office = Office::new("counted");
    let mut command = Command::new("/bin/sh");
    command.args(["-c", r#"sleep 3; echo '{"ok":true,"op":"op"}'"#]);
    let start = Instant::now();
    let line = answer(office.start(&mut command), &["-c"]);
    let took = start.elapsed();
    assert_eq!(line["ok"], true, "{line}");
    assert!(took >= Duration::from_secs(3), "{took:?}");
}

// ── Claude: the same session, once ───────────────────────────────────────

/// `claude stop` returns while the process is still there, and a wake in that
/// second starts a copy with full permissions. Any argument beside the
/// message does the same, or changes how the session runs.
#[test]
fn a_reply_waits_for_the_old_process_and_passes_nothing_but_the_message() {
    let office = Office::new("reply");
    office.stub("exit_after", "1");
    let old = office.live("idle", "done");
    let id = op_id();
    let start = Instant::now();
    let args = ["--op-id", &id, "--", "--add-dir=/", "- 列表"];
    let line = office.say(&args);
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(!alive(old));
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(office.calls(), [&format!("stop {SHORT}"), "wake"]);
    let sent = ["--bg", "--resume", SID, "--", "--add-dir=/ - 列表"];
    assert_eq!(office.wakes(), [sent]);
    assert_eq!(
        (&line["session_id"], &line["task"], &line["copy"]),
        (&SID.into(), &17.into(), &false.into())
    );
    assert_eq!(
        (&line["interrupted"], &line["final"]["run"]),
        (&false.into(), &"idle".into())
    );
    assert_eq!(line["final"]["verified_by"], "claude-agents");
    assert_ne!(line["final"]["pid"], old);

    // A retry is given the same answer, and sends nothing.
    let again = office.say(&args);
    assert_eq!(again["replayed"], true);
    assert_eq!(again["final"], line["final"]);
    let other = office.say(&["--op-id", &id, "--", "别的"]);
    assert_eq!(code(&other), ("op_conflict", "never"));
    assert_eq!(office.wakes().len(), 1);
    let phases: Vec<Value> = office.ops().iter().map(|r| r["phase"].clone()).collect();
    assert_eq!(phases, ["begin", "end"]);
    assert_eq!(office.ops()[0]["before"]["pid"], old);
    assert_eq!(office.ops()[0]["before"]["unfinished_agents"], false);
}

/// The whole point: however often it is replied to, it stays one session.
#[test]
fn twenty_replies_in_a_row_stay_in_one_session() {
    let office = Office::new("twenty");
    for n in 1..=20 {
        let line = office.say(&["--", &format!("第 {n} 次")]);
        assert_eq!(
            (&line["ok"], &line["session_id"], &line["copy"]),
            (&true.into(), &SID.into(), &false.into()),
            "{n}: {line}"
        );
    }
    assert_eq!(office.wakes().len(), 20);
    let early = office.calls().iter().any(|c| c.contains("early"));
    assert!(!early, "{:?}", office.calls());
    let rows = std::fs::read_dir(office.path("stub/rows")).unwrap();
    assert_eq!(rows.count(), 1, "another session was started");
}

/// Nobody is told a question was answered unless the answer arrived. Such a
/// session turns `stopped` without any turn having been cut off.
#[test]
fn a_blocked_question_that_turns_stopped_still_gets_its_answer() {
    let office = Office::new("blocked");
    office.live("idle", "blocked");
    office.append(
        SID,
        &[human(60, "做"), says("好。\n\n问：红还是蓝？"), over()],
    );
    office.stub("on_stop", "down \"$2\" \"$STUB_SID\" stopped; exit 0");
    let line = office.say(&["--", "蓝"]);
    assert_eq!(
        (&line["ok"], &line["interrupted"]),
        (&true.into(), &false.into()),
        "{line}"
    );
    assert_eq!(office.wakes().len(), 1);
}

/// Whoever typed on the Mac in that moment has the turn. Sending as well
/// would answer something its sender never saw.
#[test]
fn a_session_that_moved_during_the_stop_is_not_sent_to() {
    let moved = |name: &str, on_stop: &str| {
        let office = Office::new(name);
        office.stub("on_stop", on_stop);
        let line = office.say(&["--", "继续"]);
        assert_eq!(code(&line), ("raced", "check"), "{name}: {line}");
        assert_eq!(
            line["sent"], false,
            "{name}: look first, but nothing went out"
        );
        assert_eq!(office.wakes().len(), 0, "{name}");
        assert_eq!(office.calls().len(), 1, "{name} was stopped again");
        assert!(line["final"].is_object(), "{name}: {line}");
        line
    };
    let log = "$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl";
    // Done and idle, it turns `stopped` only if a new turn had begun.
    let line = moved("r-stopped", "down \"$2\" \"$STUB_SID\" stopped; exit 0");
    assert_eq!(
        (&line["interrupted"], &line["final"]["run"]),
        (&true.into(), &"stopped".into())
    );
    moved("r-human", "say \"$STUB_SID\" 新消息");
    let queued = r#"{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"x\"}"#;
    moved("r-queued", &format!("echo \"{queued}\" >> \"{log}\""));
    moved("r-torn", &format!("printf '{{\"type' >> \"{log}\""));
    moved("r-lost", &format!("rm \"{log}\""));
    let line = moved(
        "r-back",
        "down \"$2\" \"$STUB_SID\" done; start \"$2\"; row \"$2\" \"$STUB_SID\" busy working $pid; exit 0",
    );
    assert_eq!(line["final"]["run"], "running", "it runs, and says so");
    moved(
        "r-opened",
        "down \"$2\" \"$STUB_SID\" done; row \"$2\" \"$STUB_SID\" idle '' '' interactive; exit 0",
    );

    // Only once the process had gone: the last look before the wake.
    let office = Office::new("r-late");
    office.stub(
        "on_agents",
        "n=$(wc -l < \"$STUB/agents\"); [ $n -eq 5 ] && { start $STUB_SHORT; row $STUB_SHORT $STUB_SID busy working $pid; }",
    );
    let line = office.say(&["--", "继续"]);
    assert_eq!(code(&line), ("raced", "check"), "{line}");
    assert_eq!(office.wakes().len(), 0);
}

/// A redirect cuts off a turn on purpose, so what that turn still wrote is no
/// reason to hold it back. A person's message is.
#[test]
fn a_redirect_cuts_a_turn_off_but_gives_way_to_a_person() {
    let log = "$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl";
    let busy = |name: &str| {
        let office = Office::new(name);
        office.live("busy", "working");
        office.append(SID, &[human(60, "再做"), says("在做")]);
        office
    };
    let office = busy("redirect");
    let wrote = r#"{\"type\":\"assistant\",\"message\":{\"content\":[]}}"#;
    let stopped = "down \"$2\" \"$STUB_SID\" stopped; exit 0";
    office.stub(
        "on_stop",
        &format!("echo \"{wrote}\" >> \"{log}\"; {stopped}"),
    );
    let line = office.ask(&["redirect", "--task", "#17", "--", "改成这样"]);
    assert_eq!(
        (&line["ok"], &line["interrupted"], &line["op"]),
        (&true.into(), &true.into(), &"redirect".into()),
        "{line}"
    );
    assert_eq!(office.wakes().len(), 1);

    let office = busy("redirect-human");
    office.stub("on_stop", &format!("say \"$STUB_SID\" 新消息; {stopped}"));
    let line = office.do_it("redirect");
    assert_eq!(code(&line), ("raced", "check"), "{line}");
    assert_eq!(line["interrupted"], true);
    assert_eq!(office.wakes().len(), 0);

    // A native question: the stop voids it, and the answer goes in as text.
    let office = Office::new("redirect-ask");
    office.live("waiting", "blocked");
    office.append(
        SID,
        &[
            human(60, "问我"),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"q1",
                "name":"AskUserQuestion","input":{"questions":[{"question":"颜色？",
                "header":"h","options":[{"label":"红","description":""}]}]}}]}}),
        ],
    );
    office.stub("on_stop", stopped);
    assert_eq!(code(&office.do_it("say")), ("waiting", "new_op"));
    office.untouched("a say has no business with a native question");
    let line = office.do_it("redirect");
    assert_eq!(
        (&line["ok"], &line["interrupted"]),
        (&true.into(), &true.into()),
        "{line}"
    );
}

/// Everything here is a session that is not ours to stop, or one that cannot
/// be told from that. Not one may be stopped, and none started beside it.
#[test]
fn what_cannot_be_told_apart_from_someone_elses_work_is_never_stopped() {
    let office = Office::new("refuse");
    let pid = office.live("idle", "done");
    let good = json!({"status":"idle","state":"done","pid":pid});
    let with = |key: &str, value: Value| {
        let mut row = good.clone();
        row[key] = value;
        row
    };
    let opened = json!({"id":null,"kind":"interactive","status":"idle","pid":pid});
    for (row, want) in [
        // Its window is what `phase` calls done. That never makes it ours.
        (opened, "interactive"),
        (with("kind", "interactive".into()), "interactive"),
        (with("kind", "".into()), "interactive"),
        (with("id", Value::Null), "locked"),
        (with("pid", pid.to_string().into()), "locked"),
        (with("pid", (-1).into()), "locked"),
        (with("status", 1.into()), "locked"),
        (with("status", "new".into()), "locked"),
        (with("state", json!({"is":"done"})), "locked"),
        (with("state", "new".into()), "locked"),
        (with("state", Value::Null), "locked"),
        (with("state", "stopped".into()), "locked"),
    ] {
        office.row(SHORT, row.clone());
        for cmd in ["say", "redirect", "stop", "finish"] {
            let line = office.do_it(cmd);
            assert_eq!(line["code"], want, "{cmd} {row}: {line}");
        }
    }
    // Opened by hand beside the background one.
    office.row(SHORT, good.clone());
    office.row("z", with("kind", "interactive".into()));
    assert_eq!(office.do_it("stop")["code"], "interactive");
    office.row("z", good.clone());
    assert_eq!(office.do_it("stop")["code"], "locked");
    std::fs::remove_file(office.path("stub/rows/z")).unwrap();

    for (answer, why) in [
        ("exit 1", "a failed query"),
        ("echo 'not json'; exit 0", "an unreadable list"),
        (HUNG, "a hung query"),
    ] {
        office.stub("on_agents", answer);
        for cmd in ["say", "stop"] {
            let line = office.do_it(cmd);
            assert_eq!(code(&line), ("locked", "new_op"), "{why}: {line}");
        }
    }
    office.unstub("on_agents");
    office.untouched("a session that cannot be told apart was touched");
    assert!(alive(pid));
    assert_eq!(office.ops(), [""; 0], "a refusal leaves the id usable");
}

/// A reply must not take the place of work still going on. "Not sure" counts
/// as going on, in each of the things it depends on. Beside what runs after
/// its turn, it is typed into the running process, which stops nothing.
#[test]
fn a_reply_never_stops_a_session_that_may_be_at_work() {
    let office = Office::new("busy");
    let check = |want: &str, why: &str| {
        let line = office.say(&["--", "继续"]);
        assert_eq!(code(&line), (want, "new_op"), "{why}: {line}");
        assert!(line["final"].is_object(), "{line}");
    };
    let typed = |why: &str| {
        let was = std::fs::read(office.transcript_path(SID)).unwrap();
        let line = office.say(&["--", "继续"]);
        office.typed_in(&line, "继续", why);
        std::fs::write(office.transcript_path(SID), was).unwrap();
    };
    let pid = office.live("busy", "working");
    check("busy", "busy");
    office.live_as(pid, "idle", "working");
    check("busy", "just started");
    office.live_as(pid, "waiting", "blocked");
    check("waiting", "waiting");
    office.live_as(pid, "idle", "done");
    let before = std::fs::read(office.transcript_path(SID)).unwrap();
    office.append(SID, &[human(60, "新消息")]);
    check("busy", "the list is behind the transcript");
    std::fs::write(office.transcript_path(SID), &before).unwrap();

    let flight = |kinds: &[&str]| json!({"tasks":kinds.len(),"kinds":kinds});
    office.live_as(pid, "busy", "done");
    office.job(flight(&["local_bash"]));
    typed("a background command");
    assert!(alive(pid));
    office.live_as(pid, "idle", "done");
    for kinds in [&["local_agent"][..], &["new"]] {
        office.job(flight(kinds));
        typed("a subagent, or who knows what");
    }
    office.job(Value::Null);
    typed("no word on subagents");
    office.job(flight(&[]));
    office.append(SID, &[launched("a1"), says("已派出"), over()]);
    typed("a subagent only the transcript shows");
    std::fs::write(office.transcript_path(SID), &before).unwrap();

    // Woken five seconds ago, it has not listed yet what came back with it.
    let mut woken = human(60, "好");
    let date = |back: &str| {
        let script = format!(
            "date -u -v-{back}S +%FT%T.000Z 2>/dev/null || date -u -d '-{back} seconds' +%FT%T.000Z"
        );
        let out = output(Command::new("/bin/sh").args(["-c", &script]));
        Value::from(String::from_utf8(out.stdout).unwrap().trim())
    };
    woken["timestamp"] = date("5");
    let note =
        "<task-notification><task-id>a1</task-id><status>failed</status></task-notification>";
    let failed = json!({"type":"user","origin":{"kind":"task-notification"},
        "message":{"content":note}});
    office.append(SID, &[woken, says("好"), over()]);
    typed("just woken");
    office.append(SID, &[launched("a1"), failed, says("好"), over()]);
    typed("just woken, with a subagent that failed");
    std::fs::write(office.transcript_path(SID), &before).unwrap();

    // Without a process it may be about to restart, and then run beside ours.
    office.row(SHORT, json!({"state":"working"}));
    check("busy", "crashed at work");
    office.append(SID, &[human(120, "再来"), says("在做")]);
    office.row(SHORT, json!({"state":"blocked"}));
    check("busy", "it left in the middle of a turn");
    office.row(SHORT, json!({"state":"blocked","status":"idle"}));
    check("busy", "a status with no process to have it");
    office.untouched("a session at work was touched");
}

/// Typed in, a reply counts as sent only once the conversation shows it. One
/// that could not be typed was not sent and may go again; one typed but not
/// seen may have gone in, and is never said to have arrived.
#[test]
fn a_reply_typed_in_is_sent_only_when_the_conversation_shows_it() {
    let office = Office::new("typed");
    let pid = office.live("busy", "done");
    office.job(json!({"tasks":1,"kinds":["local_bash"]}));
    office.stub("on_attach", "echo 'no such session' >&2; exit 1");
    let line = office.say(&["--", "继续"]);
    assert_eq!(code(&line), ("wake_failed", "new_op"), "{line}");
    assert_eq!(line["sent"], false, "{line}");
    office.unstub("on_attach");
    office.stub("on_typed", "exit 0");
    let line = office.say(&["--", "继续"]);
    assert_eq!(line["ok"], false, "{line}");
    assert_eq!(line["sent"], Value::Null, "{line}");
    assert_ne!(line["retry"], "new_op", "it may have gone in: {line}");
    assert!(alive(pid), "nothing was stopped");
    let calls = office.calls();
    assert!(calls.iter().all(|c| c.starts_with("attach ")), "{calls:?}");
    office.unstub("on_typed");

    // It went on by itself while the screen was drawn: the keys would land
    // in whatever it does now, a prompt to allow a command say.
    let _ = std::fs::remove_file(office.path("stub/typed"));
    office.stub(
        "on_attach",
        "printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"接着做\"}]}}' >> \"$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl\"",
    );
    let line = office.say(&["--", "继续"]);
    assert_eq!(code(&line), ("raced", "new_op"), "{line}");
    assert_eq!(line["sent"], false, "{line}");
    assert_eq!(office.read("stub/typed"), "", "nothing was typed");
}

/// A command whose end was never written would otherwise block its session
/// for good. An old one cannot be hurt by a wake either, but a subagent can
/// start over, so only that has to be agreed to.
#[test]
fn an_old_command_does_not_block_a_reply_and_an_old_subagent_does() {
    let background = [
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"b1",
            "name":"Bash","input":{"command":"make","run_in_background":true}}]}}),
        json!({"type":"user","toolUseResult":{"backgroundTaskId":"x1"},"message":{"content":
            [{"type":"tool_result","tool_use_id":"b1","content":"started"}]}}),
        says("已启动"),
        over(),
    ];
    let office = Office::new("shell");
    office.append(SID, &background);
    assert_eq!(office.say(&["--", "继续"])["ok"], true);

    let office = Office::new("shell-down");
    office.append(SID, &background);
    office.down("stopped");
    office.job_state("stopped", Value::Null);
    let line = office.say(&["--", "继续"]);
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(office.calls(), ["wake"], "there was nothing to stop");
    let note = line["final"]["note"].as_str().unwrap();
    assert!(note.contains("不能确认没有残留命令"), "{note}");
    assert_eq!(office.ops()[0]["before"], Value::Null);

    let office = Office::new("agent-down");
    office.append(SID, &[launched("a1"), says("已派出"), over()]);
    office.down("stopped");
    office.job_state("stopped", Value::Null);
    let line = office.say(&["--", "继续"]);
    assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    assert_eq!(line["final"]["run"], "stopped");
    office.untouched("woken without being asked");
}

/// A subagent that failed is not at work, so waiting for it would never end:
/// a queued message would stay there for good, and nobody would be asked. It
/// may still come back with a wake, which only a person can agree to. That is
/// no leave to cut off one that is at work: beside that, a reply is typed in.
#[test]
fn a_failed_subagent_asks_for_consent_and_a_running_one_is_typed_beside() {
    let ended = |status: &str| {
        let note = format!(
            "<task-notification>\n<task-id>a1</task-id>\n<status>{status}</status>\n</task-notification>"
        );
        [
            launched("a1"),
            json!({"type":"queue-operation","operation":"enqueue","content":note}),
            json!({"type":"queue-operation","operation":"remove","content":note}),
            says("好"),
            over(),
        ]
    };
    let flight = |kinds: &[&str]| json!({"tasks":kinds.len(),"kinds":kinds});
    let sends = [
        &["say", "--task", "17"][..],
        &["say", "--task", "17", "--allow-resume"],
    ];
    for status in ["failed", "stopped"] {
        let office = Office::new(&format!("sub-{status}"));
        let pid = office.live("idle", "done");
        office.append(SID, &ended(status));
        // At work, or not known not to be: typed in, agreed to or not.
        office.job(flight(&["local_agent"]));
        for args in sends {
            office.ask_typed(&[args, &["--", "继续"]].concat(), "at work");
        }
        for unknown in [Value::Null, flight(&["new"])] {
            office.job(unknown);
            for args in sends {
                office.ask_typed(&[args, &["--", "继续"]].concat(), "not known");
            }
        }
        // Queued while it waited for a click on the Mac.
        office.live_as(pid, "waiting", "blocked");
        let queued = office.queue("排着的");
        office.live_as(pid, "idle", "done");
        office.untouched("a running subagent was cut off");

        office.job(flight(&[]));
        let line = office.ask(&["say", "--deliver", "--op-id", &queued]);
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
        assert_eq!(line["queued"], false);
        assert_eq!(office.state(&queued), "done");
        let again = office.ask(&["say", "--deliver", "--op-id", &queued]);
        assert_eq!(again["state"], "done", "it ended once");
        for more in [&["--"][..], &["--queue", "--"]] {
            let line = office.say(&[more, &["继续"]].concat());
            assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
            assert!(line.get("blocked_by").is_none(), "{line}");
            assert_eq!(line["final"]["run"], "idle");
        }
        assert_eq!(office.do_it("redirect")["code"], "resumes_agents");
        office.untouched("woken without being asked");
        assert!(alive(pid));
        let tasks = office.ask(&["tasks", "--json"]);
        assert_eq!(tasks["tasks"][0]["queued"], Value::Null, "{tasks}");

        let line = office.say(&["--allow-resume", "--", "继续"]);
        assert_eq!(
            (&line["ok"], &line["session_id"], &line["copy"]),
            (&true.into(), &SID.into(), &false.into()),
            "{line}"
        );
        assert_eq!(office.calls(), [&format!("stop {SHORT}"), "wake"]);
        assert!(office.wakes()[0][4].contains("（已知的子代理：a1）"));
    }
}

/// The end of some subagents is never written. Without a way round, that
/// session could never be replied to again and a queued message never sent.
/// It takes a job file that lists none and a conversation gone quiet.
#[test]
fn a_subagent_with_no_end_on_record_is_typed_beside_while_it_may_be_running() {
    let office = Office::new("sub-lost");
    let pid = office.live("idle", "done");
    office.append(SID, &[launched("a1"), says("已派出"), over()]);
    let written = |seconds: i64| {
        let path = office.transcript_path(SID);
        let file = std::fs::File::options().append(true).open(path).unwrap();
        let now = std::time::SystemTime::now();
        let ago = Duration::from_secs(seconds.unsigned_abs());
        let at = if seconds < 0 { now + ago } else { now - ago };
        file.set_modified(at).unwrap();
    };
    // Typed into the running process, it neither waits nor wakes anything.
    let waits = |why: &str| {
        for more in [&["--"][..], &["--allow-resume", "--"]] {
            office.ask_typed(&[&["say", "--task", "17"], more, &["继续"]].concat(), why);
        }
    };
    let none = || office.job(json!({"tasks":0,"kinds":[]}));
    // Below the 30 seconds by more than these commands take.
    for seconds in [0, 15, -60] {
        written(seconds);
        waits(&format!("written {seconds} seconds ago"));
    }
    written(60);
    for (job, why) in [
        (json!({"tasks":1,"kinds":["local_agent"]}), "one is listed"),
        (json!({"tasks":1,"kinds":["new"]}), "who knows what"),
        (json!({"tasks":1,"kinds":[]}), "it contradicts itself"),
        (Value::Null, "nothing to go by"),
    ] {
        office.job(job);
        waits(why);
    }
    std::fs::remove_file(office.path("claude/jobs").join(SHORT).join("state.json")).unwrap();
    waits("no job file");
    none();
    // Queued while it waited for a click on the Mac.
    office.live_as(pid, "waiting", "blocked");
    let queued = office.queue("排着的");
    office.live_as(pid, "idle", "done");
    office.untouched("it may have been running");
    // Gone quiet, nothing runs: the wake that delivers it is asked about.
    written(60);

    let line = office.ask(&["say", "--deliver", "--op-id", &queued]);
    assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    assert_eq!(office.state(&queued), "done");
    for more in [&["--"][..], &["--queue", "--"]] {
        let line = office.say(&[more, &["继续"]].concat());
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    }
    office.untouched("woken without being asked");
    assert!(alive(pid));
    let line = office.say(&["--allow-resume", "--", "继续"]);
    assert_eq!(
        (&line["ok"], &line["session_id"], &line["copy"]),
        (&true.into(), &SID.into(), &false.into()),
        "{line}"
    );
    assert_eq!(office.calls(), [&format!("stop {SHORT}"), "wake"]);
}

/// A new Claude can drop the job file or change its form for good, and then
/// nothing can ever show that a subagent has ended. Nothing is sent on its
/// own, but the person has a way through: stop it, then agree to the risk.
#[test]
fn without_a_usable_job_file_a_person_can_still_stop_and_go_on() {
    let usable = json!({"sessionId":SID,"state":"done","inFlight":{"tasks":0,"kinds":[]}});
    let mut theirs = usable.clone();
    theirs["sessionId"] = COPY.into();
    for (name, job) in [
        ("job-none", None),
        ("job-form", Some(r#"{"version":9,"tasks":[]}"#.to_owned())),
        (
            "job-kind",
            Some(usable.to_string().replace("[]", "[\"new\"]")),
        ),
        ("job-theirs", Some(theirs.to_string())),
        ("job-torn", Some("{\"sessionId\"".to_owned())),
    ] {
        let office = Office::new(name);
        let pid = office.live("idle", "done");
        office.append(SID, &[launched("a1"), says("已派出"), over()]);
        // As quiet as it gets: only the job file stands in the way.
        let log = std::fs::File::options()
            .append(true)
            .open(office.transcript_path(SID))
            .unwrap();
        let hour = Duration::from_secs(3600);
        log.set_modified(std::time::SystemTime::now() - hour)
            .unwrap();
        let path = office.path("claude/jobs").join(SHORT).join("state.json");
        match job {
            Some(job) => std::fs::write(&path, job).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        // Running, it is typed into: nothing comes back that way.
        for more in [&["--"][..], &["--allow-resume", "--"]] {
            office.ask_typed(&[&["say", "--task", "17"], more, &["继续"]].concat(), name);
        }
        office.untouched(name);
        assert!(alive(pid));

        let line = office.do_it("stop");
        assert_eq!(
            (&line["ok"], &line["final"]["run"]),
            (&true.into(), &"stopped".into()),
            "{name}: {line}"
        );
        let note = line["final"]["note"].as_str().unwrap();
        assert!(note.contains("子代理会恢复，可能重复执行命令"), "{note}");
        assert!(!alive(pid));
        for more in [&["--"][..], &["--queue", "--"]] {
            let line = office.say(&[more, &["继续"]].concat());
            assert_eq!(code(&line), ("resumes_agents", "new_op"), "{name}: {line}");
        }
        assert_eq!(office.wakes().len(), 0, "{name}");
        let line = office.say(&["--allow-resume", "--", "继续"]);
        assert_eq!(
            (&line["ok"], &line["session_id"], &line["copy"]),
            (&true.into(), &SID.into(), &false.into()),
            "{name}: {line}"
        );
        let calls = [&format!("stop {SHORT}"), "wake"];
        assert_eq!(office.calls(), calls, "{name}");
    }
}

/// Both looks happen before the stop, and a subagent can start in between
/// with nothing to show for it in the list.
#[test]
fn a_subagent_that_starts_before_the_stop_is_not_cut_off() {
    let job = r#"{\"sessionId\":\"$STUB_SID\",\"state\":\"done\",\"inFlight\":{\"tasks\":1,\"kinds\":[\"local_agent\"]}}"#;
    for (name, more) in [("sub-late", &[][..]), ("sub-late-ok", &["--allow-resume"])] {
        let office = Office::new(name);
        office.stub(
            "on_agents",
            &format!(
                "[ $(wc -l < \"$STUB/agents\") -eq 2 ] && echo \"{job}\" > \"$CLAUDE_CONFIG_DIR/jobs/$STUB_SHORT/state.json\""
            ),
        );
        // Seen at the second look, which then neither stops nor types.
        let line = office.say(&[more, &["--", "继续"]].concat());
        assert_eq!(code(&line), ("busy", "new_op"), "{line}");
        office.untouched("it was cut off");
    }
}

/// Two sessions with one conversation behind them change the same files. The
/// person has to be shown the one that is working.
#[test]
fn a_busy_sibling_is_named_and_neither_session_is_touched() {
    let office = Office::new("sibling");
    let mut copy = office.task(COPY, 3, "改页面");
    copy["lineage"] = json!([ROOT, SID]);
    copy["copy_of"] = SID.into();
    office.ledger(&[office.task(SID, 17, "写接口"), copy]);
    let busy = |sid: &str, more: Value| {
        let mut row = json!({"sessionId":sid,"status":"busy","state":"working","pid":1});
        for (key, value) in more.as_object().unwrap() {
            row[key] = value.clone();
        }
        office.row(COPY_SHORT, row);
    };
    busy(COPY, json!({}));
    for args in [
        &["say", "--task", "17", "--", "x"][..],
        &["redirect", "--task", "17", "--", "x"],
        &["say", "--task", "17", "--queue", "--", "x"],
    ] {
        let line = office.ask(args);
        let other = json!({"task":3,"session_id":COPY,"title":"改页面"});
        assert_eq!(line["other"], other, "{line}");
        if line["ok"] == true {
            assert_eq!(line["blocked_by"], "sibling_busy");
            let id = line["op_id"].as_str().unwrap();
            let still = office.ask(&["say", "--deliver", "--op-id", id]);
            assert_eq!(
                (&still["blocked_by"], &still["other"]),
                (&"sibling_busy".into(), &other)
            );
            office.ask(&["cancel", "--task", "17", "--target", id]);
        } else {
            assert_eq!(code(&line), ("sibling_busy", "new_op"));
        }
    }
    // Started on the Mac, so only its transcript says where it came from.
    let found = "d0d0d0d0-5e6f-4a1b-8c2d-0123456789ab";
    office.transcript(
        found,
        &[json!({"type":"derived-from","sessionId":found,
            "sessions":[{"id":SID,"via":"fork"}]})],
    );
    busy(found, json!({}));
    let line = office.do_it("say");
    assert_eq!(code(&line), ("sibling_busy", "new_op"), "{line}");
    assert_eq!(line["other"]["task"], Value::Null);
    // One that cannot be read may be at work.
    busy(COPY, json!({"status":1}));
    assert_eq!(office.do_it("say")["code"], "sibling_busy");
    busy(COPY, json!({"status":null}));
    assert_eq!(office.do_it("say")["code"], "sibling_busy", "restarting");
    office.untouched("a session beside a busy one was touched");

    // Idle, or nobody's relative, it is no reason to refuse.
    busy(COPY, json!({"status":"idle","state":"done"}));
    assert_eq!(office.say(&["--", "继续"])["ok"], true);
    busy("e0e0e0e0-5e6f-4a1b-8c2d-0123456789ab", json!({}));
    assert_eq!(office.say(&["--", "继续"])["ok"], true);
    // A stop changes no files, so it never waits for one.
    busy(COPY, json!({}));
    assert_eq!(office.do_it("stop")["ok"], true);
}

/// It looks again right before it stops, and a session that changed between
/// the two looks is somebody's.
#[test]
fn a_change_between_the_look_and_the_stop_is_seen() {
    let second = |name: &str, then: &str, cmd: &str, want: &str| {
        let office = Office::new(name);
        office.stub(
            "on_agents",
            &format!("n=$(wc -l < \"$STUB/agents\"); [ $n -eq 2 ] && {{ {then}; }}"),
        );
        let line = office.do_it(cmd);
        assert_eq!(line["code"], want, "{name}: {line}");
        office.untouched(name);
    };
    let pid = "$(cat \"$STUB/pid.$STUB_SHORT\")";
    let row = |rest: &str| format!("row $STUB_SHORT $STUB_SID {rest}");
    second(
        "c-busy",
        &row(&format!("busy working {pid}")),
        "say",
        "busy",
    );
    let opened = row(&format!("idle done {pid} interactive"));
    for cmd in ["say", "redirect", "stop", "finish"] {
        second(&format!("c-open-{cmd}"), &opened, cmd, "interactive");
    }
    second("c-pid", &row("busy working 1"), "stop", "busy");
    second("c-gone", "rm \"$STUB/rows/$STUB_SHORT\"", "stop", "busy");
    second("c-list", "exit 1", "stop", "locked");
}

/// `claude stop` can fail, hang, or leave the process there. None of these is
/// a stopped session, and nothing may be sent or archived on it.
#[test]
fn a_stop_that_is_not_proven_is_never_called_stopped() {
    let failed = |name: &str, cmd: &str, on_stop: &str, want: (&str, &str)| {
        let office = Office::new(name);
        office.stub("on_stop", on_stop);
        let line = office.do_it(cmd);
        assert_eq!(code(&line), want, "{name}: {line}");
        // Whether it stopped is not known. That nothing was sent is, also
        // where the stop itself is `unknown`.
        let says = cmd == "say" || cmd == "redirect";
        assert_eq!(line.get("sent"), says.then_some(&false.into()), "{name}");
        assert_ne!(line["final"]["run"], "stopped", "{name}: {line}");
        assert_eq!(office.wakes().len(), 0, "{name}");
        let list = office.ask(&["tasks", "--json"]);
        assert_eq!(list["tasks"][0]["archived"], false, "{name}");
    };
    let stuck = "row \"$2\" \"$STUB_SID\" '' done ''; exit 0";
    let (timeout, unknown) = (("stop_timeout", "check"), ("unknown", "check"));
    std::thread::scope(|s| {
        s.spawn(|| failed("s-fail", "finish", "echo no >&2; exit 1", timeout));
        s.spawn(|| failed("s-say", "say", "exit 1", timeout));
        s.spawn(|| failed("s-hang", "finish", HUNG, unknown));
        s.spawn(|| failed("s-hang-say", "say", HUNG, unknown));
        s.spawn(|| failed("s-stuck", "finish", stuck, timeout));
        s.spawn(|| failed("s-stuck-say", "redirect", stuck, timeout));
        let odd = "down \"$2\" \"$STUB_SID\" working; exit 0";
        s.spawn(|| failed("s-odd", "finish", odd, timeout));
        let lost = "down \"$2\" \"$STUB_SID\" done; echo 'exit 1' > \"$STUB/on_agents\"; exit 0";
        s.spawn(|| failed("s-lost", "finish", lost, timeout));
    });

    // Right after a stop the list can still say working for a moment.
    let office = Office::new("s-lag");
    office.stub(
        "on_stop",
        "down \"$2\" \"$STUB_SID\" working
         (sleep 1; row \"$2\" \"$STUB_SID\" '' stopped '') < /dev/null > /dev/null 2>&1 &
         exit 0",
    );
    let line = office.do_it("stop");
    assert_eq!(
        (&line["ok"], &line["final"]["run"]),
        (&true.into(), &"stopped".into()),
        "{line}"
    );
}

/// A session without a process comes back by itself after a crash. Called
/// stopped too soon, it goes on working under a task shown as stopped.
#[test]
fn a_session_without_a_process_is_watched_until_it_cannot_come_back() {
    let run = |name: &str, state: &str, cmd: &str, on_stop: &str| {
        let office = Office::new(name);
        office.down(state);
        office.stub("on_stop", on_stop);
        let start = Instant::now();
        let line = office.do_it(cmd);
        let calls = office.calls();
        (line, start.elapsed(), calls)
    };
    let back = "row \"$2\" \"$STUB_SID\" '' stopped ''
        (sleep 12; row \"$2\" \"$STUB_SID\" busy working 1) < /dev/null > /dev/null 2>&1 &
        exit 0";
    let stays = "row \"$2\" \"$STUB_SID\" '' stopped ''; exit 0";
    std::thread::scope(|s| {
        for (state, cmd) in [("working", "finish"), ("blocked", "redirect")] {
            let name = format!("n-back-{state}");
            let run = &run;
            s.spawn(move || {
                let (line, took, calls) = run(&name, state, cmd, back);
                assert_eq!(code(&line), ("raced", "check"), "{line}");
                assert!(took > Duration::from_secs(10), "{took:?}");
                assert_eq!(line["final"]["run"], "running");
                assert_eq!(calls, [format!("stop {SHORT}")]);
            });
            let name = format!("n-stay-{state}");
            s.spawn(move || {
                let (line, took, _) = run(&name, state, "stop", stays);
                assert_eq!(
                    (&line["ok"], &line["final"]["run"]),
                    (&true.into(), &"stopped".into()),
                    "{line}"
                );
                assert!(took >= Duration::from_secs(15), "{took:?}");
                let note = line["final"]["note"].as_str().unwrap();
                assert!(note.contains("不能确认没有残留命令"), "{note}");
            });
        }
        // Done or stopped and without a process: there is nothing to stop.
        for state in ["done", "stopped"] {
            let name = format!("n-down-{state}");
            let run = &run;
            s.spawn(move || {
                let (line, took, calls) = run(&name, state, "stop", "exit 9");
                assert_eq!(
                    (&line["ok"], &line["interrupted"]),
                    (&true.into(), &false.into()),
                    "{line}"
                );
                assert!(took < Duration::from_secs(10), "{took:?}: {calls:?}");
                assert!(calls.is_empty(), "{took:?}: {calls:?}");
            });
        }
    });
}

/// What a session writes last when it ends by itself.
fn farewell() -> [Value; 3] {
    [
        json!({"type":"last-prompt","lastPrompt":"做","leafUuid":"x"}),
        json!({"type":"data-flow-records","records":[],"v":1}),
        json!({"type":"cost-state","totalCostUSD":1.5}),
    ]
}

impl Office {
    /// Nobody answered for eight hours, and it ended by itself: no process,
    /// still `blocked`, its file's time hours past the last message.
    fn leaves(&self) {
        let life = self.read(&format!("stub/life.{SHORT}"));
        let life = Path::new(life.trim());
        let pid: i32 = self
            .read(&format!("stub/pid.{SHORT}"))
            .trim()
            .parse()
            .unwrap();
        assert!(life.starts_with(self.path("stub/lives")) && life.is_file());
        std::fs::remove_file(life).unwrap();
        assert!(gone(pid));
        self.down("blocked");
        self.append(SID, &farewell());
        let path = self.transcript_path(SID);
        let file = std::fs::File::options().append(true).open(path).unwrap();
        let day = Duration::from_secs(24 * 3600);
        file.set_modified(std::time::SystemTime::now() - day)
            .unwrap();
    }

    /// A question at the end of a turn, and then nobody there.
    fn left_asking(name: &str) -> Self {
        let office = Self::new(name);
        office.live("idle", "blocked");
        office.append(
            SID,
            &[human(60, "做"), says("好。\n\n问：红还是蓝？"), over()],
        );
        office.leaves();
        office.stub(
            "on_stop",
            "row \"$2\" \"$STUB_SID\" '' stopped ''; echo stopped; exit 0",
        );
        office
    }
}

/// What `claude stop` does for as long as no daemon runs (seen on 2.1.332):
/// the daemon exits with its last session, and only other commands start it.
const NEEDS_DAEMON: &str = r#"if [ ! -f "$STUB/daemon" ]; then
    echo "couldn't confirm $2 was stopped — the background service may be restarting. Try again in a moment." >&2
    exit 1
fi
row "$2" "$STUB_SID" '' stopped ''
echo "stopped $2"
exit 0"#;
const START_DAEMON: &str = "daemon run --origin transient";

impl Office {
    /// Its sessions are gone, and so is the daemon. `workers` are the ones it
    /// would bring back.
    fn without_daemon(&self, workers: &str) {
        self.stub("on_stop", NEEDS_DAEMON);
        self.stub("on_daemon", "touch \"$STUB/daemon\"; exit 0");
        let roster = format!(r#"{{"proto":1,"supervisorPid":1,"workers":{workers}}}"#);
        std::fs::create_dir_all(self.path("claude/daemon")).unwrap();
        std::fs::write(self.path("claude/daemon/roster.json"), roster).unwrap();
    }
}

/// When the last session leaves, so does the daemon, and that is how most
/// sessions are found in the morning. Without it they could be neither
/// archived nor answered, however often it was tried.
#[test]
fn a_session_that_left_with_the_daemon_can_still_be_stopped_and_answered() {
    let check = |office: &Office, line: &Value, name: &str, wakes: usize| {
        assert_eq!(line["ok"], true, "{name}: {line}");
        let calls = office.calls();
        let stop = format!("stop {SHORT}");
        assert_eq!(calls[0], stop, "{name}: {calls:?}");
        let started = calls.iter().filter(|c| *c == START_DAEMON).count();
        assert_eq!(started, 1, "{name}: {calls:?}");
        let last_stop = calls.iter().rposition(|c| *c == stop).unwrap();
        let start = calls.iter().position(|c| c == START_DAEMON).unwrap();
        assert!(last_stop > start, "{name}: {calls:?}");
        // Only once it was down, and not one more time.
        let woken = calls.iter().filter(|c| c.starts_with("wake")).count();
        assert_eq!(woken, wakes, "{name}: {calls:?}");
        assert!(wakes == 0 || calls.last().unwrap() == "wake", "{calls:?}");
        assert_eq!(office.wakes().len(), wakes, "{name}");
    };
    std::thread::scope(|s| {
        for (cmd, wakes) in [("stop", 0), ("finish", 0), ("redirect", 1), ("say", 1)] {
            let check = &check;
            s.spawn(move || {
                let office = Office::left_asking(&format!("nd-{cmd}"));
                office.without_daemon("{}");
                office.stub("on_daemon", "sleep 0.5; touch \"$STUB/daemon\"; exit 0");
                let line = office.do_it(cmd);
                check(&office, &line, cmd, wakes);
                if cmd == "finish" {
                    assert_eq!(line["final"]["archived"], true, "{line}");
                }
            });
        }
        s.spawn(|| {
            let office = Office::left_asking("nd-queued");
            office.without_daemon("{}");
            office.live("busy", "working");
            let id = office.queue("蓝");
            office.down("blocked");
            let line = office.ask(&["say", "--deliver", "--op-id", &id]);
            check(&office, &line, "queued", 1);
        });
        // While it starts, a stop can fail in other words, and a look can fail.
        s.spawn(|| {
            let office = Office::left_asking("nd-slow");
            office.without_daemon("{}");
            office.stub(
                "on_stop",
                &format!(
                    "if [ -f \"$STUB/daemon\" ] && [ ! -f \"$STUB/adopted\" ]; then
                        touch \"$STUB/adopted\" \"$STUB/blind\"
                        echo 'starting (adoption in progress)' >&2
                        exit 1
                    fi
                    {NEEDS_DAEMON}"
                ),
            );
            office.stub(
                "on_agents",
                "if [ -f \"$STUB/blind\" ]; then rm \"$STUB/blind\"; exit 1; fi",
            );
            let line = office.do_it("finish");
            check(&office, &line, "slow", 0);
            assert!(office.path("stub/adopted").exists());
            assert!(!office.path("stub/blind").exists());
        });
        // Run from a session, as an agent does. What is that session's own must
        // not reach the sessions the daemon serves, nor may its directory.
        s.spawn(|| {
            let office = Office::left_asking("nd-env");
            office.without_daemon("{}");
            office.stub(
                "on_daemon",
                "{ pwd -P; /usr/bin/env; } > \"$STUB/daemon.env\"; touch \"$STUB/daemon\"; exit 0",
            );
            let mut command = office.command(&["finish", "--task", "17"]);
            command
                .env("CLAUDECODE", "1")
                .env("CLAUDE_CODE_SESSION_ID", "someone")
                .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9");
            let line = answer(office.start(&mut command), &["finish"]);
            check(&office, &line, "env", 0);
            let seen = office.read("stub/daemon.env");
            let home = office.path("home").canonicalize().unwrap();
            assert_eq!(seen.lines().next(), home.to_str(), "{seen}");
            for gone in ["CLAUDECODE=", "CLAUDE_CODE_SESSION_ID=", "ANTHROPIC_"] {
                assert!(!seen.contains(gone), "{gone}: {seen}");
            }
            assert!(seen.contains("CLAUDE_CONFIG_DIR="), "{seen}");
        });
    });
}

/// Starting the daemon is for a session that waited until it ended. It brings
/// a crashed one back, and that one may be at work by the time of a second
/// stop, which would cut it off with nothing known of what it had started.
#[test]
fn a_daemon_is_started_only_for_a_session_that_stays_away() {
    let stop = format!("stop {SHORT}");
    let stop = &stop;
    std::thread::scope(|s| {
        // It crashed at work.
        s.spawn(move || {
            let office = Office::new("nd-crashed");
            office.down("working");
            office.without_daemon("{}");
            let line = office.do_it("finish");
            assert_eq!(code(&line), ("stop_timeout", "check"), "{line}");
            assert_eq!(line["final"]["archived"], false, "{line}");
            assert_eq!(office.calls(), [stop.as_str()]);
        });
        // The stop failed for another reason, which a daemon does not help.
        s.spawn(move || {
            let office = Office::left_asking("nd-other");
            office.without_daemon("{}");
            office.stub("on_stop", "echo 'no such job' >&2; exit 1");
            let line = office.do_it("finish");
            assert_eq!(code(&line), ("stop_timeout", "check"), "{line}");
            assert_eq!(office.calls(), [stop.as_str()]);
        });
        // It would bring back a session, this one or any other, or that
        // cannot be ruled out. Archiving one task must not set off another.
        for (name, workers) in [
            ("other", Some(r#"{"99999999":{"pid":1}}"#)),
            ("odd", Some("[]")),
            ("torn", Some("{")),
            ("none", None),
        ] {
            s.spawn(move || {
                let office = Office::left_asking(&format!("nd-roster-{name}"));
                office.without_daemon(workers.unwrap_or("{}"));
                if workers.is_none() {
                    std::fs::remove_file(office.path("claude/daemon/roster.json")).unwrap();
                }
                let line = office.do_it("finish");
                assert_eq!(code(&line), ("stop_timeout", "check"), "{name}: {line}");
                let error = line["error"].as_str().unwrap();
                assert!(error.contains("所以没有启动"), "{name}: {error}");
                assert_eq!(office.calls(), [stop.as_str()], "{name}");
            });
        }
        // It came back with the daemon: never a second stop, and no message.
        for cmd in ["finish", "redirect", "say"] {
            s.spawn(move || {
                let office = Office::left_asking(&format!("nd-back-{cmd}"));
                office.without_daemon("{}");
                // Before the daemon can be reached, as no stop may find it.
                office.stub(
                    "on_daemon",
                    "row \"$STUB_SHORT\" \"$STUB_SID\" busy working 1; touch \"$STUB/daemon\"; exit 0",
                );
                let line = office.do_it(cmd);
                assert_eq!(code(&line), ("raced", "check"), "{cmd}: {line}");
                let calls = office.calls();
                let started = calls.iter().position(|c| c == START_DAEMON).unwrap();
                assert_eq!(started + 1, calls.len(), "{cmd}: {calls:?}");
                assert_eq!(office.wakes().len(), 0, "{cmd}");
            });
        }
        // The daemon never comes up. It is told in time, with nothing done.
        for cmd in ["finish", "say"] {
            s.spawn(move || {
                let office = Office::left_asking(&format!("nd-never-{cmd}"));
                office.without_daemon("{}");
                office.unstub("on_daemon");
                let start = Instant::now();
                let line = office.do_it(cmd);
                let took = start.elapsed();
                assert_eq!(code(&line), ("stop_timeout", "check"), "{cmd}: {line}");
                assert!(took < Duration::from_secs(45), "{cmd}: {took:?}");
                let error = line["error"].as_str().unwrap();
                assert!(error.contains("已经试过启动后台服务"), "{error}");
                let calls = office.calls();
                let started = calls.iter().filter(|c| *c == START_DAEMON).count();
                assert_eq!(started, 1, "{cmd}: {calls:?}");
                assert_eq!(office.wakes().len(), 0, "{cmd}");
            });
        }
    });
}

/// The reason for all of this: a task asks, its owner sleeps, and the answer
/// is typed the next morning. It has to reach the same session, exactly once,
/// whether it is typed then or was queued before the session left.
#[test]
fn an_answer_the_next_morning_reaches_the_session_that_asked() {
    let dispatched = |name: &str| {
        let office = Office::new(name);
        std::fs::remove_file(office.path("stub/rows").join(SHORT)).unwrap();
        std::fs::remove_file(office.path("state/dispatched.jsonl")).unwrap();
        let connected = output(&mut office.command(&["connect"]));
        assert!(connected.status.success());
        // It sends out a subagent, asks, and ends its turn.
        office.stub(
            "on_wake",
            "start $STUB_SHORT; row $STUB_SHORT $STUB_SID busy blocked $pid; woken $STUB_SHORT; exit 0",
        );
        let dir = office.path("repo").display().to_string();
        #[rustfmt::skip]
        let args = [
            "dispatch", "--submit", "--op-id", &op_id(), "--role", "backend",
            "--agent", "claude", "--dir", &dir, "--", "写接口",
        ];
        let out = output(&mut office.command(&args));
        let line: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            (&line["ok"], &line["session_id"], &line["task"]),
            (&true.into(), &SID.into(), &1.into()),
            "{line}"
        );
        let question = "子代理还在跑。\n\n问：红还是蓝？";
        office.transcript(
            SID,
            &[human(0, "写接口"), launched("a1"), says(question), over()],
        );
        office.job(json!({"tasks":1,"kinds":["local_agent"]}));
        office.unstub("on_wake");
        let done = "<task-notification><task-id>a1</task-id><status>completed</status></task-notification>";
        let finished = json!({"type":"user","origin":{"kind":"task-notification"},
            "message":{"content":done}});
        (office, [finished, says(question), over()])
    };
    for queued in [false, true] {
        let (office, finished) = dispatched(if queued { "night-queue" } else { "night" });
        let id = op_id();
        let args = ["say", "--task", "1", "--op-id", &id, "--queue", "--", "蓝"];
        let pid = office.read(&format!("stub/pid.{SHORT}")).trim().parse().unwrap();
        if queued {
            // Beside its subagent it would be typed in; waiting for a click
            // on the Mac, it is queued.
            office.live_as(pid, "waiting", "blocked");
            let line = office.ask(&args);
            assert_eq!(line["blocked_by"], "waiting", "{line}");
        }
        office.append(SID, &finished);
        office.job(json!({"tasks":0,"kinds":[]}));
        office.live_as(pid, "idle", "blocked");
        office.leaves();
        office.stub("on_stop", "row \"$2\" \"$STUB_SID\" '' stopped ''; exit 0");
        let dispatch = office.calls().len();
        let start = Instant::now();
        let line = if queued {
            office.ask(&["say", "--deliver", "--op-id", &id])
        } else {
            office.ask(&args)
        };
        let took = start.elapsed();
        assert_eq!(
            (&line["ok"], &line["op"], &line["session_id"], &line["copy"]),
            (&true.into(), &"say".into(), &SID.into(), &false.into()),
            "{line}"
        );
        assert_eq!(line["interrupted"], false, "it was doing nothing: {line}");
        let note = line["final"]["note"].as_str().unwrap();
        assert!(note.contains("不能确认没有残留命令"), "{note}");
        assert!(took >= Duration::from_secs(15), "not watched: {took:?}");
        assert!(took < Duration::from_secs(45), "the page gave up: {took:?}");
        let calls = [&format!("stop {SHORT}"), "wake"];
        assert_eq!(office.calls()[dispatch..], calls);
        assert_eq!(
            *office.wakes().last().unwrap(),
            ["--bg", "--resume", SID, "--", "蓝"]
        );
        let rows = std::fs::read_dir(office.path("stub/rows")).unwrap();
        assert_eq!(rows.count(), 1, "another session was started");
        let before = office
            .ops()
            .into_iter()
            .rev()
            .find(|r| r["before"].is_object());
        assert_eq!(before.unwrap()["before"]["unfinished_agents"], false);

        // Asked again, it has been sent.
        let again = if queued {
            office.ask(&["say", "--deliver", "--op-id", &id])
        } else {
            office.ask(&args)
        };
        assert!(
            again["replayed"] == true || again["state"] == "done",
            "{again}"
        );
        assert_eq!(office.calls()[dispatch..], calls);
    }
}

/// The job file need not outlive its session, or lists nothing any more. With
/// every subagent's end on record there is nothing to ask the owner about.
#[test]
fn a_session_that_left_needs_no_job_file_to_take_its_answer() {
    std::thread::scope(|s| {
        for (name, job) in [
            ("left-null", Some(("blocked", Value::Null))),
            ("left-stopped", Some(("stopped", Value::Null))),
            ("left-form", Some(("blocked", json!({"version":9})))),
            ("left-none", None),
        ] {
            s.spawn(move || {
                let office = Office::left_asking(name);
                match job {
                    Some((state, flight)) => office.job_state(state, flight),
                    None => std::fs::remove_dir_all(office.path("claude/jobs")).unwrap(),
                }
                let line = office.say(&["--", "蓝"]);
                assert_eq!(
                    (&line["ok"], &line["session_id"]),
                    (&true.into(), &SID.into()),
                    "{name}: {line}"
                );
                assert_eq!(office.calls(), [&format!("stop {SHORT}"), "wake"]);
                // Had the wake failed, this is what the next one would go by.
                let before = &office.ops()[0]["before"];
                assert_eq!(before["unfinished_agents"], false, "{name}");
            });
        }
    });
}

/// It looks the same as one that crashed a second ago. Whatever comes back,
/// or is said, while it is watched has the turn, and what a stop did not
/// change is not down.
#[test]
fn a_session_that_left_is_not_sent_to_unless_it_stays_down() {
    let down = "row \"$2\" \"$STUB_SID\" '' stopped ''";
    let later = |what: &str| format!("{down}\n({what}) < /dev/null > /dev/null 2>&1 &\nexit 0");
    let back = later("sleep 12; row \"$2\" \"$STUB_SID\" busy working 1");
    let spoke = later("sleep 5; say \"$STUB_SID\" 新消息");
    let spoke_done = spoke.replace("stopped ''", "done ''");
    assert_ne!(spoke_done, spoke);
    let opened = later("sleep 5; row \"$2\" \"$STUB_SID\" idle '' '' interactive");
    let (raced, stuck) = (("raced", "check"), ("stop_timeout", "check"));
    let failed_down = format!("{down}; exit 1");
    std::thread::scope(|s| {
        for (name, on_stop, want, run) in [
            ("st-back", back.as_str(), raced, "running"),
            ("st-spoke", &spoke, raced, "stopped"),
            // `done` shows no turn cut off: only what was written tells.
            ("st-sdone", &spoke_done, raced, "stopped"),
            ("st-open", &opened, raced, "unknown"),
            // It may turn out that a stop leaves one that ended long ago as
            // it was, or fails on it. Until that has been seen, neither is a
            // stop: one line in `judge_stop` decides it.
            ("st-blocked", "exit 0", stuck, "unknown"),
            (
                "st-failed",
                "echo 'session is not running' >&2; exit 1",
                stuck,
                "unknown",
            ),
            ("st-fdown", failed_down.as_str(), stuck, "stopped"),
            ("st-hung", HUNG, ("unknown", "check"), "unknown"),
        ] {
            s.spawn(move || {
                let office = Office::left_asking(name);
                office.stub("on_stop", on_stop);
                let id = op_id();
                let typed = ["say", "--task", "17", "--op-id", &id, "--", "蓝"];
                let line = office.ask(&typed);
                let check = |line: &Value| {
                    assert_eq!(code(line), want, "{name}: {line}");
                    assert_eq!(line["sent"], false, "{name}: {line}");
                    assert_eq!(line["final"]["run"], run, "{name}: {line}");
                };
                check(&line);
                assert_eq!(office.calls(), [format!("stop {SHORT}")], "{name}");
                assert_eq!(office.ask(&typed)["replayed"], true);
                assert_eq!(office.calls().len(), 1, "{name} ran again");
                if want.0 != "stop_timeout" {
                    return;
                }
                let error = line["error"].as_str().unwrap();
                assert!(error.ends_with("消息没有发送"), "{error}");
                assert_eq!(
                    error.contains("session is not running"),
                    name == "st-failed"
                );

                // Queued, it ends the same way, with all that the window needs
                // to tell its sender, and is never tried again by itself.
                let office = Office::left_asking(&format!("{name}-q"));
                office.stub("on_stop", on_stop);
                office.live("busy", "working");
                let id = office.queue("蓝");
                office.down("blocked");
                let deliver = ["say", "--deliver", "--op-id", &id];
                let line = office.ask(&deliver);
                check(&line);
                assert_eq!(
                    (&line["op"], &line["queued"]),
                    (&"say".into(), &false.into())
                );
                let end = office.ops().pop().unwrap();
                assert_eq!((&end["phase"], &end["receipt"]), (&"end".into(), &line));
                let error = line["error"].as_str().unwrap();
                assert!(error.ends_with("消息没有发送"), "{error}");
                assert_eq!(office.ask(&deliver)["state"], "done");
                assert_eq!(office.calls(), [format!("stop {SHORT}")], "{name}");
            });
        }
    });

    // Back before anything had begun: it is still queued, with nothing done.
    let office = Office::left_asking("st-early");
    office.live("busy", "working");
    let id = office.queue("蓝");
    office.down("blocked");
    office.unstub("agents");
    office.stub(
        "on_agents",
        "[ $(wc -l < \"$STUB/agents\") -eq 2 ] && row $STUB_SHORT $STUB_SID busy working 1",
    );
    let line = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!(
        (&line["queued"], &line["blocked_by"]),
        (&true.into(), &"busy".into()),
        "{line}"
    );
    assert_eq!(office.state(&id), "queued");
    office.untouched("it was back already");
}

/// What was decided is about the session as it was then. Any change since,
/// also one without a process, is somebody else's doing.
#[test]
fn a_row_that_changed_before_the_wake_is_not_woken() {
    for (name, state, then) in [
        ("row-done", "done", "blocked"),
        ("row-stopped", "stopped", "done"),
        ("row-work", "done", "working"),
    ] {
        let office = Office::new(name);
        office.down(state);
        // The first look decides, the second is the last one before the wake.
        office.stub(
            "on_agents",
            &format!(
                "[ $(wc -l < \"$STUB/agents\") -eq 2 ] && row $STUB_SHORT $STUB_SID '' {then} ''"
            ),
        );
        let line = office.say(&["--", "继续"]);
        assert_eq!(code(&line), ("raced", "check"), "{name}: {line}");
        office.untouched(name);
    }
}

/// Having left changes nothing about what only a person may decide, nor about
/// a sibling at work in the same files.
#[test]
fn a_session_that_left_still_asks_for_what_it_always_did() {
    // Subagents that may come back: said before anything is stopped.
    for (name, more) in [
        ("ask-running", vec![launched("a1")]),
        (
            "ask-failed",
            vec![
                launched("a1"),
                json!({"type":"queue-operation","operation":"enqueue","content":
                    "<task-notification><task-id>a1</task-id><status>failed</status></task-notification>"}),
                json!({"type":"queue-operation","operation":"dequeue"}),
            ],
        ),
    ] {
        let office = Office::left_asking(name);
        let question = says("好。\n\n问：红还是蓝？");
        office.live("busy", "working");
        let id = office.queue("蓝");
        office.down("blocked");
        office.append(SID, &[&more[..], &[question, over()]].concat());
        office.append(SID, &farewell());
        let line = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{name}: {line}");
        assert_eq!(office.state(&id), "done", "{name}");
        for args in [&["--"][..], &["--queue", "--"]] {
            let line = office.say(&[args, &["蓝"]].concat());
            assert_eq!(code(&line), ("resumes_agents", "new_op"), "{name}: {line}");
        }
        office.untouched(name);
        let line = office.say(&["--allow-resume", "--", "蓝"]);
        assert_eq!(
            (&line["ok"], &line["session_id"]),
            (&true.into(), &SID.into()),
            "{name}: {line}"
        );
    }

    // A native question can only be answered on the Mac, or given up.
    let office = Office::left_asking("ask-native");
    office.append(
        SID,
        &[
            human(120, "问我"),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"q1",
                "name":"AskUserQuestion","input":{"questions":[{"question":"颜色？",
                "header":"h","options":[{"label":"红","description":""}]}]}}]}}),
        ],
    );
    office.append(SID, &farewell());
    assert_eq!(code(&office.do_it("say")), ("waiting", "new_op"));
    let queued = office.say(&["--queue", "--", "蓝"]);
    assert_eq!(queued["blocked_by"], "waiting", "{queued}");
    let id = queued["op_id"].as_str().unwrap();
    let still = office.ask(&["say", "--deliver", "--op-id", id]);
    assert_eq!(still["blocked_by"], "waiting", "{still}");
    office.untouched("a native question was given up unasked");
    let line = office.do_it("redirect");
    assert_eq!(
        (&line["ok"], &line["session_id"], &line["queue_cancelled"]),
        (&true.into(), &SID.into(), &true.into()),
        "{line}"
    );

    let office = Office::left_asking("ask-sibling");
    let mut copy = office.task(COPY, 3, "改页面");
    copy["lineage"] = json!([SID]);
    office.ledger(&[office.task(SID, 17, "写接口"), copy]);
    office.row(
        COPY_SHORT,
        json!({"sessionId":COPY,"status":"busy","state":"working","pid":1}),
    );
    assert_eq!(office.do_it("say")["code"], "sibling_busy");
    office.untouched("it was sent to beside a busy sibling");
}

/// An answer to last night's question, when that is no longer what was asked,
/// is as wrong the next morning. And a command still running from before is
/// no reason to keep it: a wake leaves it alone, so it is only mentioned.
#[test]
fn a_session_that_left_goes_by_its_question_and_not_by_old_commands() {
    for (name, then) in [
        ("old-question", vec![says("问：要不要删库？"), over()]),
        ("old-turn", vec![human(200, "先别动"), says("好"), over()]),
    ] {
        let office = Office::left_asking(name);
        office.live("busy", "working");
        let id = office.queue("蓝");
        office.append(SID, &then);
        office.append(SID, &farewell());
        office.down("blocked");
        let line = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(code(&line), ("stale", "new_op"), "{name}: {line}");
        office.untouched(name);
    }

    let office = Office::left_asking("old-command");
    let child = office.orphan("\"$STUB/still\" \"$LIFE\"", "left");
    let start = pixtuoid_core::source::pid_start_marker(child).unwrap();
    let stop = json!({"v":1,"at":9,"op_id":op_id(),"kind":"stop","phase":"begin",
        "session_id":SID,"fp":"x","before":{"descendants":[{"pid":child,"start":start}],
        "unfinished_agents":false}});
    std::fs::write(office.path("state/ops.jsonl"), format!("{stop}\n")).unwrap();
    office.job(json!({"tasks":1,"kinds":["local_bash"]}));
    let line = office.do_it("redirect");
    assert_eq!(line["code"], "leftover", "{line}");
    office.untouched("a redirect over a command still running");
    let line = office.say(&["--", "蓝"]);
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(line["final"]["leftover"][0]["pid"], child, "{line}");
    let note = line["final"]["note"].as_str().unwrap();
    assert!(note.contains(&child.to_string()), "{note}");
    assert!(alive(child));
}

/// Once something is stopped the operation has to run to its end. Started
/// too late, the page has given up before there is an answer.
#[test]
fn nothing_is_stopped_when_too_little_time_is_left() {
    let office = Office::new("budget");
    office.stub("on_auth", "sleep 9");
    office.stub("on_agents", "sleep 4.5");
    // Holds the session for a while first.
    let locks = office.path("state/locks");
    std::fs::create_dir_all(&locks).unwrap();
    let held = std::fs::File::create(locks.join(format!("session-{SID}.lock"))).unwrap();
    held.lock().unwrap();
    let args = ["redirect", "--task", "17", "--", "改"];
    let child = office.spawn(&args);
    std::thread::sleep(Duration::from_millis(3500));
    held.unlock().unwrap();
    let line = answer(child, &args);
    assert_eq!(code(&line), ("locked", "new_op"), "{line}");
    office.untouched("stopped with too little time left");
}

// ── Claude: what is left running, and what comes back ────────────────────

/// A background command outlives the stop and goes on changing files. What
/// was running is known only from before, and nothing is guessed by name.
#[test]
fn a_command_left_running_is_listed_and_a_redirect_waits() {
    let office = |name: &str| {
        let office = Office::new(name);
        std::fs::write(office.path("stub/lives/child"), "").unwrap();
        let pid = office.orphan(
            "{ \"$STUB/still\" \"$STUB/lives/child\" & echo $! > \"$STUB/child\"; \"$STUB/still\" \"$LIFE\"; }",
            "main",
        );
        office.wait_for("stub/child");
        std::thread::sleep(Duration::from_millis(50));
        let child: i32 = office.read("stub/child").trim().parse().unwrap();
        office.note_pid(child);
        office.give(pid, "main", "busy", "working");
        office.append(SID, &[human(60, "做")]);
        office.stub("on_stop", "down \"$2\" \"$STUB_SID\" stopped; exit 0");
        (office, child)
    };
    for cmd in ["stop", "finish", "redirect"] {
        let (office, child) = office(&format!("left-{cmd}"));
        let line = office.do_it(cmd);
        let want = json!([{"pid":child,"command":ps(child, "ucomm=")}]);
        assert_eq!(line["final"]["leftover"], want, "{cmd}: {line}");
        assert_eq!(line["interrupted"], true, "{cmd}");
        assert_eq!(line["final"]["run"], "stopped", "{cmd}");
        assert!(alive(child), "{cmd} must not touch it");
        assert_eq!(office.wakes().len(), 0);
        let archived = &office.ask(&["tasks", "--json", "--all"])["tasks"][0]["archived"];
        assert_eq!(archived, false, "{cmd}");
        if cmd == "stop" {
            assert_eq!(line["ok"], true);
            // Still there: a redirect sends nothing, a reply says so.
            let again = office.do_it("redirect");
            assert_eq!(code(&again), ("leftover", "check"), "{again}");
            assert_eq!(again["final"]["leftover"], want);
            let sent = office.do_it("say");
            assert_eq!(sent["ok"], true, "{sent}");
            let note = sent["final"]["note"].as_str().unwrap();
            assert!(note.contains(&child.to_string()), "{note}");
        } else {
            assert_eq!(code(&line), ("leftover", "check"), "{line}");
        }
    }
}

/// Right after an archive the window has not written its snapshot again. The
/// list would still show the task, or still hide one that was brought back.
#[test]
fn the_list_does_not_wait_for_the_window_to_see_what_was_archived() {
    let office = Office::new("archive-list");
    let mut task = office.ask(&["tasks", "--json"])["tasks"][0].clone();
    let mut list = |seen: bool| {
        task["archived"] = seen.into();
        let snapshot = json!({"agents":[],"tasks":[task]}).to_string();
        std::fs::write(office.path("state/remote-state.json"), snapshot).unwrap();
        let shown = office.ask(&["tasks", "--json"])["tasks"].clone();
        let all = office.ask(&["tasks", "--json", "--all"])["tasks"][0]["archived"].clone();
        let hidden = shown.as_array().unwrap().is_empty();
        assert_eq!(all, hidden, "{shown}");
        hidden
    };
    assert!(!list(true), "it never was");
    assert_eq!(office.do_it("finish")["ok"], true);
    assert!(list(false), "the snapshot is from before the finish");
    assert!(list(true));
    assert_eq!(office.do_it("unarchive")["ok"], true);
    assert!(!list(true), "the snapshot is from before it came back");
    // Spoken to on the Mac, which the journal does not know.
    assert_eq!(office.do_it("finish")["ok"], true);
    std::thread::sleep(Duration::from_millis(1100));
    office.append(SID, &[human_now()]);
    assert!(!list(false), "somebody is working in it");
}

/// It can never be sent, so waiting longer only keeps its owner from hearing
/// of it. What may pass by itself still has to be waited for.
#[test]
fn a_queued_message_ends_only_for_what_will_never_pass() {
    let queued = |name: &str| {
        let office = Office::new(name);
        let work = office.path("work");
        std::fs::create_dir(&work).unwrap();
        let mut task = office.task(SID, 17, "写接口");
        task["dir"] = work.display().to_string().into();
        office.ledger(&[task]);
        let pid = office.live("busy", "working");
        let id = office.queue("改一下");
        office.live_as(pid, "idle", "done");
        (office, id)
    };
    let deliver = |office: &Office, id: &str| office.ask(&["say", "--deliver", "--op-id", id]);
    let ends = |office: &Office, id: &str, want: &str| {
        let line = deliver(office, id);
        assert_eq!(line["code"], want, "{line}");
        assert_eq!(
            (&line["op"], &line["queued"], &line["sent"]),
            (&"say".into(), &false.into(), &false.into()),
            "{line}"
        );
        assert_eq!(office.state(id), "done", "{want}");
        office.untouched(want);
        assert_eq!(deliver(office, id)["state"], "done", "{want}");
    };
    let waits = |office: &Office, id: &str, why: &str| {
        let line = deliver(office, id);
        assert_eq!(line["queued"], true, "{why}: {line}");
        assert_eq!(office.state(id), "queued", "{why}");
        office.untouched(why);
    };
    let (office, id) = queued("never-dir");
    std::fs::remove_dir(office.path("work")).unwrap();
    ends(&office, &id, "bad_request");

    let (office, id) = queued("never-talk");
    std::fs::remove_file(office.path("stub/rows").join(SHORT)).unwrap();
    let talk = office.transcript_path(SID);
    let text = std::fs::read(&talk).unwrap();
    // It is there and cannot be told, so it may be told later.
    let other = office.path("claude/projects/q");
    std::fs::create_dir(&other).unwrap();
    let copy = other.join(format!("{SID}.jsonl"));
    std::fs::write(&copy, &text).unwrap();
    waits(&office, &id, "two conversations");
    std::fs::remove_file(&copy).unwrap();
    std::fs::remove_file(&talk).unwrap();
    // Listed, it may still write one.
    office.down("done");
    waits(&office, &id, "listed");
    std::fs::remove_file(office.path("stub/rows").join(SHORT)).unwrap();
    ends(&office, &id, "no_such_task");

    let (office, id) = queued("never-role");
    let mut task: Value = serde_json::from_str(&office.read("state/dispatched.jsonl")).unwrap();
    task["role"] = "nobody".into();
    office.ledger(&[task]);
    std::fs::remove_file(office.path("stub/rows").join(SHORT)).unwrap();
    ends(&office, &id, "unsupported");

    // Gone and back again between the two looks.
    let (office, id) = queued("back-again");
    let work = office.path("work");
    std::fs::remove_dir(&work).unwrap();
    let child = office.spawn(&["say", "--deliver", "--op-id", &id]);
    std::thread::sleep(Duration::from_millis(400));
    std::fs::create_dir(&work).unwrap();
    let line = answer(child, &["deliver"]);
    assert_eq!(line["queued"], true, "{line}");
    assert_eq!(deliver(&office, &id)["ok"], true);

    // All of these can pass: signing in, a slow or broken list, no window.
    let (mut office, id) = queued("later");
    for (hook, does) in [
        ("on_auth", "echo '{\"loggedIn\": false}'; exit 1"),
        ("on_agents", "exit 1"),
        ("on_agents", "echo nonsense; exit 0"),
        ("on_agents", HUNG),
    ] {
        office.stub(hook, does);
        waits(&office, &id, does);
        office.unstub(hook);
    }
    let claude = office.path("bin/claude");
    write_exe(&claude, "#!/no/such/interpreter\n");
    waits(&office, &id, "claude cannot be run");
    write_exe(&claude, CLAUDE);
    drop(office.listener.take());
    waits(&office, &id, "no window");
}

/// How a subagent is reported, as an enqueued notification.
fn reported(id: &str, status: &str, summary: &str) -> Value {
    json!({"type":"queue-operation","operation":"enqueue","content":format!(
        "<task-notification>\n<task-id>{id}</task-id>\n<status>{status}</status>\n\
         <summary>{summary}</summary>\n</task-notification>")})
}

fn dequeued() -> Value {
    json!({"type":"queue-operation","operation":"dequeue"})
}

/// A session whose own turn is over, with one background command running.
/// The stop ends that and reports it, which is all it writes.
fn beside_a_command(name: &str, wrote: &[Value]) -> Office {
    let office = Office::new(name);
    office.live("busy", "working");
    office.append(SID, &[human(60, "做")]);
    office.append(SID, wrote);
    office.append(SID, &[says("好"), over()]);
    office.job(json!({"tasks":1,"kinds":["local_bash"],"drainableMonitors":0}));
    let killed = reported("b1", "killed", "x").to_string();
    office.stub("killed", &format!("{killed}\n"));
    office.stub(
        "on_stop",
        "cat \"$STUB/killed\" >> \"$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl\"
        down \"$2\" \"$STUB_SID\" stopped; exit 0",
    );
    office
}

/// As it was with a real one: it starts a command in the background and is
/// reported `completed`, though it goes on when the command is over. Nothing
/// listed but the command, a redirect stopped it without asking, and a stop
/// recorded that there was none.
#[test]
fn a_subagent_waiting_for_its_own_command_comes_back_only_if_agreed_to() {
    let waits = "Agent \"x\" is waiting on its own background work";
    for (name, summary, unfinished) in [
        ("waits", waits, json!(true)),
        // Put in words not known here, its running command still shows.
        ("waits-new", "Agent \"x\" 在等命令", Value::Null),
    ] {
        let first = reported("a1", "completed", summary);
        let office = beside_a_command(name, &[launched("a1"), first.clone(), dequeued()]);
        let line = office.do_it("redirect");
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
        // The CLI still calls it working, so nothing is typed in either.
        for more in [&["--", "改"][..], &["--allow-resume", "--", "改"]] {
            let line = office.say(more);
            assert_eq!(code(&line), ("background", "new_op"), "{line}");
        }
        office.untouched(name);

        let line = office.do_it("stop");
        assert_eq!(
            (&line["ok"], &line["interrupted"]),
            (&true.into(), &false.into()),
            "its own turn was over: {line}"
        );
        let note = line["final"]["note"].as_str().unwrap();
        assert!(note.contains("可能重复执行命令"), "{note}");
        let ops = office.ops();
        let before = ops.iter().rev().find(|r| r["before"].is_object());
        let before = &before.unwrap()["before"];
        assert_eq!(before["unfinished_agents"], unfinished, "{before}");
        office.job_state("stopped", Value::Null);
        let line = office.do_it("say");
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
        assert_eq!(office.wakes().len(), 0);

        // It went on and was reported again, so now it is over.
        let last = reported("a1", "completed", "Agent \"x\" finished");
        let office = Office::new(&format!("{name}-over"));
        let wrote = [human(60, "做"), launched("a1"), first, dequeued()];
        office.append(SID, &wrote);
        office.append(SID, &[last, dequeued(), says("好"), over()]);
        assert_eq!(office.do_it("say")["ok"], true);
    }

    // With no subagent ever, a command of its own asks for no such consent.
    let office = beside_a_command("no-agents", &[]);
    let line = office.do_it("redirect");
    assert_eq!(
        (&line["ok"], &line["interrupted"]),
        (&true.into(), &false.into()),
        "{line}"
    );
}

/// `interrupted` tells the owner that an answer was lost. Ending only what
/// ran beside a finished turn loses none, and a turn that was still waiting
/// for its subagent does.
#[test]
fn only_the_sessions_own_turn_counts_as_interrupted() {
    let call = |name: &str| {
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1",
            "name":name,"input":{}}]}})
    };
    let mut pending = over();
    pending["pendingBackgroundAgentCount"] = 1.into();
    let agent = json!({"tasks":1,"kinds":["local_agent"],"drainableMonitors":0});
    let asked = human(60, "做");
    let spoke = says("新的一轮");
    let behind = vec![
        asked.clone(),
        call("Agent"),
        launched("a1"),
        says("好"),
        pending.clone(),
    ];
    let finished = reported("a1", "completed", "Agent \"x\" finished");
    for (name, wrote, stop_wrote, want) in [
        // It ended by itself, which may have begun a turn right then.
        ("told", behind, finished, true),
        // Launched in the background, and the turn ended without it.
        (
            "behind",
            vec![
                asked.clone(),
                call("Agent"),
                launched("a1"),
                says("好"),
                pending.clone(),
            ],
            reported("a1", "killed", "x"),
            false,
        ),
        // In the foreground: its call has no result, so the turn goes on.
        (
            "ahead",
            vec![asked.clone(), call("Agent")],
            reported("a1", "killed", "x"),
            true,
        ),
        // The session itself had begun to go on.
        (
            "began",
            vec![
                asked.clone(),
                call("Agent"),
                launched("a1"),
                says("好"),
                pending,
            ],
            spoke,
            true,
        ),
    ] {
        let office = Office::new(&format!("cut-{name}"));
        office.live("busy", "working");
        office.append(SID, &wrote);
        office.job(agent.clone());
        office.stub("wrote", &format!("{stop_wrote}\n"));
        office.stub(
            "on_stop",
            "cat \"$STUB/wrote\" >> \"$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl\"
            down \"$2\" \"$STUB_SID\" stopped; exit 0",
        );
        let line = office.do_it("stop");
        assert_eq!(
            (&line["ok"], &line["interrupted"]),
            (&true.into(), &want.into()),
            "{name}: {line}"
        );
    }
}

/// One session can have a second file in another project, with nothing but the
/// records written at its end. Read in place of the conversation, it says
/// that there never was a subagent, and an agreed-to risk becomes a silent one.
#[test]
fn a_file_without_the_conversation_is_never_read_in_its_place() {
    let office = Office::new("two-files");
    let beside = |name: String, text: &str| {
        let dir = office.path("claude/projects").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{SID}.jsonl")), text).unwrap();
    };
    // Enough of them that one comes first, in whatever order they are listed.
    let end = "{\"type\":\"last-prompt\"}\n\n{\"type\":\"cost-state\"}\n";
    for n in 0..20 {
        beside(format!("w{n}"), if n % 2 == 0 { end } else { "" });
    }
    let failed = reported("a1", "failed", "x");
    office.append(SID, &[human(60, "做"), launched("a1"), says("好")]);
    office.append(SID, &[failed, dequeued(), over()]);
    for cmd in ["say", "redirect"] {
        let line = office.do_it(cmd);
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    }
    let line = office.say(&["--allow-resume", "--", "改"]);
    assert_eq!(line["ok"], true, "{line}");
    let sent = &office.wakes()[0][4];
    assert!(sent.contains("a1"), "{sent}");

    // Two conversations, or one that may be: nothing says which is right.
    let calls = office.calls().len();
    let own = format!("{}\n", says("另一份"));
    for other in [
        &*own,
        "{\"type\":\"last-prompt\"}\nnot json\n",
        "{\"type\":",
    ] {
        beside("w0".into(), other);
        for cmd in ["say", "redirect"] {
            let args = [cmd, "--task", "17", "--allow-resume", "--", "改"];
            let line = office.ask(&args);
            assert_eq!(line["ok"], false, "{other}: {line}");
            assert_ne!(line["code"], "no_such_task", "it is there: {line}");
            assert_eq!(line["retry"], "new_op", "{other}: {line}");
        }
        // Off the list, the files are all there is to know it by.
        let row = office.path("stub/rows").join(SHORT);
        let kept = std::fs::read(&row).unwrap();
        std::fs::remove_file(&row).unwrap();
        let line = office.say(&["--allow-resume", "--", "改"]);
        assert_eq!(code(&line), ("locked", "new_op"), "{other}: {line}");
        std::fs::write(&row, kept).unwrap();
    }
    assert_eq!(office.calls().len(), calls, "nothing was stopped or woken");
    beside("w0".into(), end);
    let line = office.say(&["--allow-resume", "--", "改"]);
    assert_eq!(line["ok"], true, "{line}");
}

/// The message before it is on its way. Queued for the turn that one is about
/// to replace, this one could only ever be dropped as out of date.
#[test]
fn a_message_queued_while_another_is_sent_waits_for_the_turn_that_starts() {
    let sending = |name: &str, seconds: u32| {
        let office = Office::new(name);
        office.stub(
            "on_wake",
            &format!(
                "touch \"$STUB/here\"; sleep {seconds}
                start \"$STUB_SHORT\"; say \"$STUB_SID\" wake
                row \"$STUB_SHORT\" \"$STUB_SID\" busy working \"$pid\"
                woken \"$STUB_SHORT\"; exit 0"
            ),
        );
        let first = ["say", "--task", "17", "--", "第一条"];
        let child = office.spawn(&first);
        office.wait_for("stub/here");
        let second = ["say", "--task", "17", "--queue", "--", "第二条"];
        let line = answer(office.spawn(&second), &second);
        (office, child, line)
    };
    let (office, child, line) = sending("queue-next", 7);
    let first = answer(child, &[]);
    assert_eq!(first["sent"], true, "{first}");
    assert_eq!(
        (&line["queued"], &line["sent"]),
        (&true.into(), &false.into()),
        "{line}"
    );
    let pid = office.read(&format!("stub/pid.{SHORT}"));
    office.live_as(pid.trim().parse().unwrap(), "idle", "done");
    office.unstub("on_wake");
    let id = line["op_id"].as_str().unwrap();
    let line = office.ask(&["say", "--deliver", "--op-id", id]);
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(office.wakes()[1][4], "第二条");

    // It takes too long: told at once, its sender can try again.
    let (office, child, line) = sending("queue-long", 22);
    assert_eq!(code(&line), ("locked", "new_op"), "{line}");
    assert_eq!(line["sent"], false, "{line}");
    let first = answer(child, &[]);
    assert_eq!(first["sent"], true, "{first}");
    let id = line["op_id"].as_str().unwrap();
    assert_eq!(office.state(id), "none", "it can never be out of date");
    assert_eq!(office.wakes().len(), 1);

    // Another kind of operation starts no turn, so there it waits as before.
    let office = Office::new("queue-stop");
    office.live("busy", "working");
    office.append(SID, &[human(60, "做")]);
    // The process outlives it, so the stop holds the session all that time.
    office.stub("on_stop", "touch \"$STUB/here\"; sleep 8; exit 0");
    let child = office.spawn(&["stop", "--task", "17"]);
    office.wait_for("stub/here");
    let line = office.say(&["--queue", "--", "第二条"]);
    assert_eq!(
        (&line["queued"], &line["blocked_by"]),
        (&true.into(), &"locked".into()),
        "{line}"
    );
    answer(child, &["stop"]);
}

/// An answer typed hours after its question, when the session has gone on to
/// something else. Whatever it asks by now, this is no answer to it.
#[test]
fn an_answer_to_an_earlier_turn_is_refused_before_anything_is_stopped() {
    let office = Office::new("expect");
    let task = office.ask(&["tasks", "--json"])["tasks"][0].clone();
    let path = office.path("state/remote-state.json");
    let seen = |turn: u64, age: u64| {
        let mut task = task.clone();
        task["turn"] = turn.into();
        std::fs::write(&path, json!({"agents":[],"tasks":[task]}).to_string()).unwrap();
        let at = std::time::SystemTime::now() - Duration::from_secs(age);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(at).unwrap();
    };
    let repo = office.path("repo").display().to_string();
    let old_form = ["say", "--host", "claude", "--session", SID, "--dir", &repo];
    let typed: [&[&str]; 5] = [
        &["say", "--task", "17"],
        &["say", "--task", "17", "--queue"],
        &["say", "--task", "17", "--allow-resume"],
        &["redirect", "--task", "17"],
        &old_form,
    ];
    fn with<'a>(args: &[&'a str]) -> Vec<&'a str> {
        [args, &["--expect-turn", "3", "--", "蓝"]].concat()
    }
    let refused = |why: &str| {
        for args in typed {
            let line = office.ask(&with(args));
            assert_eq!(code(&line), ("stale", "new_op"), "{why} {args:?}: {line}");
            assert_eq!(line["sent"], false, "{why} {args:?}: {line}");
        }
    };
    refused("no snapshot");
    for (turn, age) in [(4, 0), (2, 0), (0, 0), (3, 100)] {
        seen(turn, age);
        refused(&format!("turn {turn}, {age} s ago"));
    }
    std::fs::write(&path, r#"{"agents":[],"tasks":[]}"#).unwrap();
    refused("no such task in it");
    // Busy, it would be queued, and stay for a turn it was not meant for.
    let pid = office.live("busy", "working");
    seen(4, 0);
    refused("busy");
    office.untouched("it was meant for another turn");
    assert_eq!(office.ops(), [Value::Null; 0], "nothing may have begun");

    seen(3, 0);
    let id = op_id();
    let queued = with(&["say", "--task", "17", "--queue", "--op-id", &id]);
    assert_eq!(office.ask(&queued)["queued"], true);
    office.live_as(pid, "idle", "done");
    let line = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!(line["ok"], true, "{line}");
    // From here on a retry is told what became of it, whatever turn it is.
    seen(9, 0);
    let again = office.ask(&queued);
    assert_eq!(
        (&again["ok"], &again["replayed"]),
        (&true.into(), &true.into())
    );
    assert_eq!(office.wakes().len(), 1);
    // The turn it was meant for is a part of what was asked.
    let mut other = queued.clone();
    other[7] = "9";
    assert_eq!(code(&office.ask(&other)), ("op_conflict", "never"));

    seen(3, 0);
    for args in typed.into_iter().filter(|args| !args.contains(&"--queue")) {
        let before = office.wakes().len();
        let line = office.ask(&with(args));
        assert_eq!(line["ok"], true, "{args:?}: {line}");
        assert_eq!(office.wakes().len(), before + 1);
    }
    // Without one, nothing changes.
    seen(9, 0);
    assert_eq!(office.do_it("say")["ok"], true);
    for bad in ["0", "-1", "+3", "1.5", "x", "", "99999999999999999999"] {
        let args = ["say", "--task", "17", "--expect-turn", bad, "--", "蓝"];
        assert_eq!(code(&office.ask(&args)), ("bad_request", "never"), "{bad}");
    }
    for cmd in ["stop", "finish", "unarchive"] {
        let args = [cmd, "--task", "17", "--expect-turn", "3"];
        assert_eq!(code(&office.ask(&args)), ("bad_request", "never"), "{cmd}");
    }
    let twice = ["--expect-turn", "3", "--expect-turn", "3", "--", "蓝"];
    assert_eq!(code(&office.say(&twice)), ("bad_request", "never"));
    let text = office.say(&["--", "--expect-turn", "0"]);
    assert_eq!(text["ok"], true, "after -- it is text: {text}");
}

/// The window tells the owner of a reply before it has the next message sent.
/// One written after that, and before the CLI has the session, would be
/// followed by a message its reader had never seen.
#[test]
fn a_queued_message_waits_until_the_last_reply_has_been_told() {
    let ask = "问：红还是蓝？";
    let office = |name: &str| {
        let office = Office::new(name);
        let pid = office.live("busy", "blocked");
        office.append(SID, &[says(ask), over()]);
        let id = office.queue("蓝");
        office.live_as(pid, "idle", "blocked");
        // The whole reply is the question, so both have the same key.
        let body = office.read(&format!("state/queue/{id}.json"));
        let body: Value = serde_json::from_str(&body).unwrap();
        let key = body["question_key"].as_str().unwrap().to_owned();
        (office, id, key)
    };
    let deliver = |office: &Office, id: &str, told: Option<&str>| {
        let args = ["say", "--deliver", "--op-id", id];
        let mut command = office.command(&args);
        if let Some(told) = told {
            command.env("AGENT_OFFICE_TOLD", told);
        }
        answer(office.start(&mut command), &args)
    };
    let waits = |office: &Office, id: &str, told: &str, why: &str| {
        let line = deliver(office, id, Some(told));
        assert_eq!(
            (&line["queued"], &line["blocked_by"]),
            (&true.into(), &"locked".into()),
            "{why}: {line}"
        );
        office.untouched(why);
        assert_eq!(office.state(id), "queued", "{why}");
    };
    let (told, id, key) = office("told");
    waits(&told, &id, "", "told of none");
    waits(&told, &id, "x", "told of another");
    // What it starts is not to take it for its own. The check itself starts
    // `claude` too, to look at the sessions.
    let saw = "echo \"${AGENT_OFFICE_TOLD-none}\" >> \"$STUB/saw\"";
    for hook in ["on_auth", "on_agents", "on_stop", "on_wake"] {
        told.stub(hook, saw);
    }
    let line = deliver(&told, &id, Some(&key));
    assert_eq!(line["ok"], true, "{line}");
    let saw = told.read("stub/saw");
    assert!(saw.lines().count() >= 4, "{saw}");
    assert!(saw.lines().all(|l| l == "none"), "{saw}");

    // The same turn and no new question, so nothing else holds it back.
    let (late, id, key) = office("told-late");
    late.append(SID, &[says("后台任务有结果了"), over()]);
    waits(&late, &id, &key, "a reply since");
    let line = deliver(&late, &id, None);
    assert_eq!(line["ok"], true, "by hand it is not asked: {line}");

    // It comes while the CLI waits for the session.
    let (raced, id, key) = office("told-raced");
    let reply = format!("{}\n{}\n", says("后台任务有结果了"), over());
    raced.stub("reply", &reply);
    raced.stub(
        "on_auth",
        "cat \"$STUB/reply\" >> \"$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl\"; rm \"$STUB/on_auth\"",
    );
    waits(&raced, &id, &key, "a reply during the checks");

    let (gone, id, key) = office("told-gone");
    let dir = gone.path("claude/projects/q");
    std::fs::create_dir(&dir).unwrap();
    let copy = dir.join(format!("{SID}.jsonl"));
    std::fs::copy(gone.transcript_path(SID), &copy).unwrap();
    waits(&gone, &id, &key, "which reply cannot be told");
    std::fs::remove_file(copy).unwrap();
    let line = deliver(&gone, &id, Some(&key));
    assert_eq!(line["ok"], true, "{line}");

    // With no reply at all, that is what it was told of.
    let none = Office::new("told-none");
    none.transcript(SID, &[human(0, "写接口")]);
    let pid = none.live("busy", "working");
    let id = none.queue("继续");
    none.append(SID, &[over()]);
    none.live_as(pid, "idle", "done");
    waits(&none, &id, "x", "there is none");
    let line = deliver(&none, &id, Some(""));
    assert_eq!(line["ok"], true, "{line}");

    // DSH has its reply in a log of the office's own.
    let host = dsh("told-dsh");
    let queue = ["say", "--task", "17", "--queue", "--", "继续"];
    let busy = json!({"state":dsh_is(true, json!({}))});
    let (line, _) = with_host(&host, busy, || host.ask(&queue));
    let id = line["op_id"].as_str().unwrap();
    let answers = || {
        json!({"state":dsh_is(false, json!({})),
            "say":dsh_is(true, json!({"accepted":true}))})
    };
    let (line, asked) = with_host(&host, answers(), || deliver(&host, id, Some("x")));
    assert_eq!(line["blocked_by"], "locked", "{line}");
    assert!(asked.iter().all(|a| a["op"] != "say"), "{asked:?}");
    let (line, _) = with_host(&host, answers(), || deliver(&host, id, Some("")));
    assert_eq!(line["ok"], true, "{line}");
}

/// A long task elsewhere writes all day, and its file can have a torn line or
/// talk about such records. None of that makes it a relative, so it must never
/// hold up everything else.
#[test]
fn a_busy_stranger_never_holds_a_reply_back() {
    use std::sync::atomic::AtomicBool;
    let office = Office::new("stranger");
    let file = office.lines_in(
        "a",
        FOUND,
        &[
            says("derived-from"),
            from(COPY, &[SID]),
            from(FOUND, &[FOUND]),
            says(&"长".repeat(500_000)),
        ],
    );
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str("not json\n{\"type\":\"user\",\n");
    std::fs::write(&file, text).unwrap();
    office.other("busy");
    let over = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut options = std::fs::File::options();
            let mut out = options.append(true).open(&file).unwrap();
            let line = format!("{}\n", says("还在写"));
            let (head, rest) = line.split_at(line.len() / 2);
            while !over.load(Ordering::Relaxed) {
                out.write_all(head.as_bytes()).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                out.write_all(rest.as_bytes()).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let sent: Vec<Value> = (0..5).map(|_| office.do_it("say")).collect();
        over.store(true, Ordering::Relaxed);
        for line in sent {
            assert_eq!(line["ok"], true, "{line}");
        }
    });
}

/// A stop takes seconds, and a relative can start work in them. Only the look
/// right before the wake can see that, and without it two sessions change the
/// same files.
#[test]
fn a_relative_that_starts_work_during_the_stop_is_seen_before_the_wake() {
    for cmd in ["say", "redirect"] {
        let office = Office::new(&format!("sib-late-{cmd}"));
        let mut copy = office.task(COPY, 3, "改页面");
        copy["lineage"] = json!([SID]);
        copy["copy_of"] = SID.into();
        office.ledger(&[office.task(SID, 17, "写接口"), copy]);
        let idle = json!({"sessionId":COPY,"status":"idle","state":"done","pid":1});
        office.row(COPY_SHORT, idle);
        office.stub(
            "on_stop",
            &format!("row {COPY_SHORT} {COPY} busy working 1"),
        );
        let line = office.do_it(cmd);
        assert_eq!(code(&line), ("sibling_busy", "new_op"), "{cmd}: {line}");
        assert_eq!(line["sent"], false, "{cmd}: {line}");
        let other = json!({"task":3,"session_id":COPY,"title":"改页面"});
        assert_eq!(line["other"], other, "{cmd}: {line}");
        // Its own stop, and nothing asked of the other one.
        assert_eq!(office.calls(), [format!("stop {SHORT}")], "{cmd}");
        assert_eq!(office.wakes().len(), 0, "{cmd}");
        let row: Value =
            serde_json::from_str(&office.read(&format!("stub/rows/{COPY_SHORT}"))).unwrap();
        let busy = json!({"id":COPY_SHORT,"sessionId":COPY,"kind":"background",
            "status":"busy","state":"working","pid":1});
        assert_eq!(row, busy, "{cmd}");
    }
}

/// The sessions one was copied from, as one of its own files says it.
fn from(sid: &str, sources: &[&str]) -> Value {
    let forks: Vec<_> = sources.iter().map(|id| ("fork", *id)).collect();
    came(sid, &forks)
}

/// The same with how it came from each.
fn came(sid: &str, sources: &[(&str, &str)]) -> Value {
    let sources: Vec<Value> = sources
        .iter()
        .map(|(via, id)| json!({"type":"claude_code_session","id":id,"via":via}))
        .collect();
    json!({"type":"derived-from","v":1,"sessionId":sid,"sessions":sources})
}

/// The owner dispatches from a Claude session, which is busy then, and often
/// several tasks at once. Taken for copies, none could be answered until all
/// the others were idle. Neither is what a session was before a `/clear`.
#[test]
fn who_launched_a_session_never_holds_its_reply_back() {
    let launch = |id| ("launch", id);
    for (name, mine, theirs) in [
        ("parent", vec![launch(FOUND)], vec![]),
        ("child", vec![], vec![launch(SID)]),
        ("siblings", vec![launch(ROOT)], vec![launch(ROOT)]),
        ("cleared", vec![("clear", FOUND)], vec![("clear", SID)]),
        ("kept", vec![("compact", SID)], vec![("resume", FOUND)]),
        // Each is a copy, of other sessions, from the same launcher.
        (
            "copies",
            vec![launch(ROOT), ("fork", "a"), launch(ROOT)],
            vec![launch(ROOT), ("fork", "b"), launch(ROOT)],
        ),
    ] {
        let office = Office::new(&format!("via-{name}"));
        if !mine.is_empty() {
            office.append(SID, &[came(SID, &mine)]);
        }
        let mut lines = vec![says("在做")];
        if !theirs.is_empty() {
            lines.push(came(FOUND, &theirs));
        }
        office.lines_in("a", FOUND, &lines);
        office.other("busy");
        let line = office.do_it("say");
        assert_eq!(
            (&line["ok"], &line["sent"]),
            (&true.into(), &true.into()),
            "{name}: {line}"
        );
        assert_eq!(office.wakes().len(), 1, "{name}");
        assert_eq!(office.do_it("redirect")["ok"], true, "{name}");
        assert_eq!(office.wakes().len(), 2, "{name}");
        // Nothing was asked of the other one.
        let stops = office.calls();
        let other = stops.iter().any(|call| call.contains(COPY_SHORT));
        assert!(!other, "{name}: {stops:?}");
    }
}

/// A session of its own, busy on the Mac and in no ledger, so its files are
/// all that tells where it came from.
const FOUND: &str = "d0d0d0d0-5e6f-4a1b-8c2d-0123456789ab";

impl Office {
    /// Task 17, a message waiting for it, and [`FOUND`] idle beside it.
    fn beside(name: &str) -> (Self, String) {
        let office = Self::new(name);
        let pid = office.live("busy", "working");
        let id = office.queue("排着");
        office.live_as(pid, "idle", "done");
        office.other("idle");
        (office, id)
    }

    fn other(&self, status: &str) {
        let state = if status == "busy" { "working" } else { "done" };
        let row = json!({"sessionId":FOUND,"status":status,"state":state,"pid":1});
        self.row(COPY_SHORT, row);
    }

    fn lines_in(&self, project: &str, sid: &str, lines: &[Value]) -> PathBuf {
        let dir = self.path("claude/projects").join(project);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{sid}.jsonl"));
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Every way to send refuses for `want`, with nothing stopped or woken.
    fn held_back(&self, id: &str, want: &str, other: &Value, why: &str) {
        let check = |line: &Value| {
            assert_eq!(code(line), (want, "new_op"), "{why}: {line}");
            assert_eq!(line["sent"], false, "{why}: {line}");
            assert_eq!(&line["other"], other, "{why}: {line}");
        };
        let redirect = ["redirect", "--task", "17", "--allow-resume", "--", "改"];
        check(&self.ask(&redirect));
        let line = self.ask(&["say", "--deliver", "--op-id", id]);
        assert_eq!(
            (&line["queued"], &line["blocked_by"], &line["other"]),
            (&true.into(), &want.into(), other),
            "{why}: {line}"
        );
        // While that one waits, any other is refused for it alone.
        self.ask(&["cancel", "--task", "17", "--target", id]);
        check(&self.say(&["--allow-resume", "--", "改"]));
        let line = self.say(&["--queue", "--", "再排"]);
        assert_eq!(
            (&line["queued"], &line["blocked_by"], &line["other"]),
            (&true.into(), &want.into(), other),
            "{why}: {line}"
        );
        self.untouched(why);
    }
}

/// A relative at work changes the same files. Its record can be in a file
/// with no conversation, after a conversation, or megabytes into one, and it
/// may have been written more than once.
#[test]
fn a_relative_is_found_wherever_its_record_is() {
    let other = json!({"task":null,"session_id":FOUND,"title":""});
    let big = says(&"长".repeat(500_000));
    let launched = ("launch", ROOT);
    let mixed = [launched, ("fork", SID), launched];
    let layouts: [(&str, Vec<(&str, Vec<Value>)>); 9] = [
        ("alone", vec![("a", vec![from(FOUND, &[SID])])]),
        (
            "apart",
            vec![
                ("a", vec![human(1, "x"), says("好")]),
                (
                    "b",
                    vec![from(FOUND, &[ROOT, SID]), json!({"type":"cost-state"})],
                ),
            ],
        ),
        (
            "two-talks",
            vec![
                ("a", vec![from(FOUND, &[ROOT]), says("一")]),
                ("b", vec![from(FOUND, &[SID]), says("二")]),
            ],
        ),
        (
            "late",
            vec![("a", vec![human(1, "x"), from(FOUND, &[SID])])],
        ),
        (
            "far",
            vec![("a", vec![human(1, "x"), big.clone(), from(FOUND, &[SID])])],
        ),
        (
            "grown",
            vec![("a", vec![from(FOUND, &[ROOT]), from(FOUND, &[ROOT, SID])])],
        ),
        // Launched by one session, as a copy of another.
        ("mixed", vec![("a", vec![came(FOUND, &mixed)])]),
        // Naming itself too does not hide whose relative it is.
        ("self", vec![("a", vec![from(FOUND, &[SID, FOUND])])]),
        // The far one, only in a file without a conversation.
        (
            "far-apart",
            vec![
                ("a", vec![says("好")]),
                (
                    "b",
                    vec![
                        json!({"type":"x","text":"长".repeat(500_000)}),
                        from(FOUND, &[SID]),
                    ],
                ),
            ],
        ),
    ];
    for (name, files) in layouts {
        let (office, id) = Office::beside(&format!("rel-{name}"));
        for (project, lines) in &files {
            office.lines_in(project, FOUND, lines);
        }
        office.other("busy");
        office.held_back(&id, "sibling_busy", &other, name);
        office.other("idle");
        assert_eq!(office.do_it("stop")["ok"], true, "a stop changes no files");
    }
    // Its own record counts as much as the other's.
    let (office, id) = Office::beside("rel-own");
    office.append(SID, &[big, from(SID, &[FOUND])]);
    office.other("busy");
    office.held_back(&id, "sibling_busy", &other, "its own");
    // Another session's record, copied along, says nothing of this one.
    let (office, id) = Office::beside("rel-copied");
    office.lines_in("a", FOUND, &[from(COPY, &[SID]), says("好")]);
    office.other("busy");
    let line = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!(line["ok"], true, "{line}");
}

/// Where one came from cannot be told, so it may be a relative. No relative is
/// named, as there is none to show, and nothing is done.
#[test]
fn a_session_that_may_be_a_relative_is_waited_for_but_never_named() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let put = |path: &Path, text: &str| {
        let mut all = std::fs::read_to_string(path).unwrap();
        all.push_str(text);
        std::fs::write(path, all).unwrap();
    };
    // It names this very session, and not in a word known for a copy, so it
    // is no proof of one and no proof of none.
    let mut no_via = from(FOUND, &[SID]);
    let entry = no_via["sessions"][0].as_object_mut().unwrap();
    assert_eq!(entry.remove("via"), Some("fork".into()));
    let no_via = format!("{no_via}\n");
    let new_via = format!("{}\n", came(FOUND, &[("branch", SID)]));
    for (name, broken) in [
        ("half", "{\"type\":\"deri"),
        ("bad", "{\"type\":\"derived-from\",{\"type\":\"user\"}\n"),
        ("form", "{\"type\":\"derived-from\",\"sessionId\":1}\n"),
        ("no-via", &*no_via),
        ("new-via", &*new_via),
        ("unread", ""),
    ] {
        let (office, id) = Office::beside(&format!("may-{name}"));
        let file = office.lines_in("a", FOUND, &[says("好")]);
        // All that can be read says it is nobody's relative.
        let closing = office.lines_in("b", FOUND, &[json!({"type":"cost-state"})]);
        put(&closing, broken);
        if broken.is_empty() {
            mode(&closing, 0o000);
        }
        office.other("busy");
        office.held_back(&id, "locked", &Value::Null, name);
        // What is proven goes before what is in doubt, whichever is listed
        // first.
        for (first, short) in [("00000000", COPY_SHORT), (COPY_SHORT, "ffffffff")] {
            let _ = std::fs::remove_file(office.path("stub/rows").join(COPY_SHORT));
            let row =
                |sid: &str| json!({"sessionId":sid,"status":"busy","state":"working","pid":1});
            office.row(first, row(FOUND));
            office.row(short, row(COPY));
            office.lines_in("a", COPY, &[from(COPY, &[SID])]);
            for (doubt, proven) in [(first, short), (short, first)] {
                office.row(doubt, row(FOUND));
                office.row(proven, row(COPY));
                let line = office.do_it("redirect");
                assert_eq!(code(&line), ("sibling_busy", "new_op"), "{name}: {line}");
                assert_eq!(line["other"]["session_id"], COPY, "{name}: {line}");
            }
            for short in [first, short] {
                std::fs::remove_file(office.path("stub/rows").join(short)).unwrap();
            }
        }
        // Idle, it changes no files, whoever it is.
        office.other("idle");
        assert_eq!(office.do_it("redirect")["ok"], true, "{name}");
        mode(&closing, 0o600);
        drop(file);
    }

    // Its own source is in doubt: anyone at work may be a relative.
    let office = Office::new("may-own");
    put(
        &office.transcript_path(SID),
        "{\"type\":\"derived-from\",\"sessi\n",
    );
    // What turn it is in is clear again after that, or nothing could wait.
    office.append(SID, &[human(60, "做"), says("好"), over()]);
    let pid = office.live("busy", "working");
    let id = office.queue("排着");
    office.live_as(pid, "idle", "done");
    office.lines_in("a", FOUND, &[says("好")]);
    office.other("busy");
    office.held_back(&id, "locked", &Value::Null, "its own");
    office.other("idle");
    let args = ["redirect", "--task", "17", "--allow-resume", "--", "改"];
    let line = office.ask(&args);
    assert_eq!(line["ok"], true, "nobody is at work: {line}");

    // With no file at all it is new, and nobody's copy.
    let (office, id) = Office::beside("may-new");
    office.other("busy");
    let line = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!(line["ok"], true, "{line}");
}

/// A message sent just now.
fn human_now() -> Value {
    let out = output(Command::new("/bin/date").args(["-u", "+%Y-%m-%dT%H:%M:%S.000Z"]));
    let mut line = human(60, "做");
    line["timestamp"] = String::from_utf8(out.stdout).unwrap().trim().into();
    line
}

/// Stopped within seconds of a message, nothing can be said of subagents yet.
/// With none ever started, that doubt must not turn into a warning that stays
/// until the owner agrees to a risk there never was.
#[test]
fn a_session_stopped_at_once_warns_only_if_it_ever_had_subagents() {
    let none = json!({"tasks":0,"kinds":[]});
    let stopped = |name: &str, wrote: &[Value], job: &Value| {
        let office = Office::new(name);
        office.job(job.clone());
        office.live("busy", "working");
        office.append(SID, wrote);
        office.append(SID, &[human_now(), says("在做")]);
        office.stub("on_stop", "down \"$2\" \"$STUB_SID\" stopped; exit 0");
        let line = office.do_it("stop");
        assert_eq!(line["ok"], true, "{line}");
        let begun = &office.ops()[0];
        assert_eq!(begun["before"].get("unfinished_agents"), Some(&Value::Null));
        office.job_state("stopped", Value::Null);
        (office, line["final"]["note"].clone())
    };
    let (office, note) = stopped("fresh", &[], &none);
    assert_eq!(note, Value::Null);
    let whole = std::fs::read(office.transcript_path(SID)).unwrap();
    let refused = |why: &str| {
        let line = office.do_it("say");
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{why}: {line}");
        std::fs::write(office.transcript_path(SID), &whole).unwrap();
    };
    // It is over by its own account, and was not there when it was stopped.
    let done = reported("a1", "completed", "Agent \"x\" finished");
    office.append(SID, &[launched("a1"), done.clone()]);
    refused("a trace since");
    let half = [&whole[..], b"{\"type\":\"assistant\""].concat();
    std::fs::write(office.transcript_path(SID), half).unwrap();
    refused("half a line");
    let line = office.do_it("say");
    assert_eq!(line["ok"], true, "{line}");

    // The time is not all that was in doubt, and the rest never clears up.
    let odd = json!({"tasks":1,"kinds":["new"]});
    let had = [launched("a1"), done];
    for (name, wrote, job) in [
        ("fresh-had", &had[..], &none),
        ("fresh-unread", &[], &Value::Null),
        ("fresh-odd", &[], &odd),
    ] {
        let (office, note) = stopped(name, wrote, job);
        let note = note.as_str().unwrap();
        assert!(
            note.contains("不能确认之前的子代理都已结束"),
            "{name}: {note}"
        );
        let line = office.do_it("say");
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{name}: {line}");
    }

    // A record from before the reason was kept says nothing of it.
    let (office, _) = stopped("fresh-old", &[], &none);
    let ops = office.ops().into_iter().map(|mut row| {
        if let Some(before) = row["before"].as_object_mut() {
            before.remove("settling");
        }
        format!("{row}\n")
    });
    let ops: String = ops.collect();
    std::fs::write(office.path("state/ops.jsonl"), ops).unwrap();
    let line = office.do_it("say");
    assert_eq!(code(&line), ("resumes_agents", "new_op"), "old: {line}");
}

/// Just woken, it has nothing running that anyone has seen yet, which is no
/// reason to hold a reply: typed in, it cuts nothing off and claims nothing.
#[test]
fn a_session_that_only_just_began_takes_a_reply_typed_in() {
    let office = Office::new("just");
    let none = || json!({"tasks":0,"kinds":[]});
    let now = [human_now(), says("好"), over()];
    let command = json!({"tasks":1,"kinds":["local_bash"]});
    let agent = [human_now(), launched("a1"), says("好"), over()];
    let old = [human(60, "做"), says("好"), over()];
    for (wrote, job) in [
        (&now[..], none()),
        (&now[..], command),
        (&agent, none()),
        (&old, json!({"tasks":1,"kinds":["new"]})),
    ] {
        office.transcript(SID, wrote);
        office.job(job.clone());
        office.ask_typed(&["say", "--task", "17", "--", "改一下"], &job.to_string());
    }
}

/// Woken, the session starts its old subagents again, and they run their
/// commands a second time. Only the person can agree to that.
#[test]
fn old_subagents_come_back_only_if_that_was_agreed_to() {
    let office = Office::new("resume");
    let pid = office.live("busy", "working");
    let bad = "x；rm -rf";
    office.append(SID, &[human(60, "做"), launched("a1b2"), launched(bad)]);
    let line = office.do_it("redirect");
    assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    office.untouched("redirect");
    assert!(alive(pid));
    // Not knowing is no different from knowing they are there.
    let sure = std::fs::read(office.transcript_path(SID)).unwrap();
    office.transcript(SID, &[human(0, "写"), says("在做")]);
    office.job(Value::Null);
    assert_eq!(office.do_it("redirect")["code"], "resumes_agents");
    office.untouched("redirect, unsure");
    std::fs::write(office.transcript_path(SID), sure).unwrap();

    // A stop may go ahead, and says what the next message will do.
    office.stub("on_stop", "down \"$2\" \"$STUB_SID\" stopped; exit 0");
    let line = office.do_it("stop");
    assert_eq!(line["ok"], true, "{line}");
    let note = line["final"]["note"].as_str().unwrap();
    assert!(
        note.contains("之前的子代理会恢复，可能重复执行命令"),
        "{note}"
    );
    let task = &office.ask(&["tasks", "--json"])["tasks"][0];
    assert_eq!(task["resumes_agents"], true);
    office.job_state("stopped", Value::Null);
    for cmd in ["say", "redirect"] {
        let line = office.do_it(cmd);
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{cmd}: {line}");
        assert_eq!(line["final"]["run"], "stopped");
    }
    assert_eq!(office.calls().len(), 1, "only the stop");

    let line = office.say(&["--allow-resume", "--", "改成这样"]);
    assert_eq!(line["ok"], true, "{line}");
    let note = line["final"]["note"].as_str().unwrap();
    assert!(note.contains("这里不能确认它们是否已停下"), "{note}");
    // An id is put in front of the model, so it can only be an id.
    let prefix = "只处理本会话自己启动的子代理和后台任务，不要查看、联系或停止其他会话。（已知的子代理：a1b2）先用 TaskStop 逐个停掉本会话恢复的子代理和后台任务；如果 TaskStop 说找不到，它可能还没恢复，再试两次；仍找不到就继续做下面的要求，之后一收到它恢复的通知就马上停掉它。TaskList 返回空不代表已经停下。按下面的要求做：\n";
    let sent = &office.wakes()[0];
    assert_eq!(sent.len(), 5);
    assert_eq!(sent[4], format!("{prefix}改成这样"));

    // One sent out between the look and the stop was not agreed to either.
    let late = Office::new("resume-late");
    late.live("busy", "working");
    late.append(SID, &[human(60, "做")]);
    let launch = launched("a9").to_string().replace('"', "\\\"");
    late.stub(
        "on_stop",
        &format!("echo \"{launch}\" >> \"$CLAUDE_CONFIG_DIR/projects/p/$STUB_SID.jsonl\"; down \"$2\" \"$STUB_SID\" stopped; exit 0"),
    );
    let line = late.do_it("redirect");
    assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    assert_eq!(
        (&line["final"]["run"], late.wakes().len()),
        (&"stopped".into(), 0)
    );
    let line = late.do_it("say");
    assert_eq!(line["code"], "resumes_agents", "{line}");

    // Agreed to once. They never ended, so the next stop starts over.
    let line = office.do_it("redirect");
    assert_eq!(line["code"], "resumes_agents", "{line}");
    let args = ["redirect", "--task", "17", "--allow-resume", "--", "改"];
    let line = office.ask(&args);
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(office.wakes().len(), 2);
}

/// Off the list, a session has kept none of its options. Woken without them
/// it would quietly run with other permissions, or as nobody in particular.
#[test]
fn a_session_off_the_list_gets_every_option_back_or_is_refused() {
    let gone = |name: &str, change: &dyn Fn(&Office)| {
        let office = Office::new(name);
        std::fs::remove_file(office.path("stub/rows").join(SHORT)).unwrap();
        office.unstub(&format!("pid.{SHORT}"));
        change(&office);
        let line = office.do_it("say");
        (office, line)
    };
    let full = [
        "--bg",
        "--resume",
        SID,
        "--permission-mode",
        "bypassPermissions",
        "--disallowedTools=AskUserQuestion",
        "--agent",
        "office-backend",
        "--",
        "改一下",
    ];
    let (office, line) = gone("off", &|_| {});
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(office.wakes(), [full]);

    let copy = |office: &Office, source: &str| {
        let mut row = office.task(SID, 17, "写接口");
        row["role"] = "".into();
        row["copy_of"] = source.into();
        office.ledger(&[office.task(ROOT, 3, "来源"), row]);
    };
    let (office, line) = gone("off-copy", &|office| copy(office, ROOT));
    assert_eq!(line["ok"], true, "{line}");
    assert_eq!(office.wakes(), [full]);

    let (office, line) = gone("off-who", &|office| copy(office, "unknown"));
    assert_eq!(code(&line), ("unsupported", "never"), "{line}");
    office.untouched("a session with no known role");

    let (office, line) = gone("off-gone", &|office| {
        std::fs::remove_file(office.transcript_path(SID)).unwrap();
    });
    assert_eq!(code(&line), ("no_such_task", "never"), "{line}");
    office.untouched("a session with no transcript");
    let line = office.do_it("stop");
    assert_eq!(
        (&line["ok"], &line["final"]["run"]),
        (&true.into(), &"exited".into())
    );
}

// ── Claude: copies ───────────────────────────────────────────────────────

/// What this wake itself started, and only that, is stopped again. The owner
/// can start sessions of the same task at the same moment.
#[test]
fn only_a_copy_this_command_started_is_stopped() {
    let derived = format!(
        r#"printf '{{"type":"derived-from","sessionId":"{COPY}","sessions":[{{"id":"{ROOT}","via":"fork"}},{{"id":"%s","via":"fork"}}]}}\n' "$STUB_SID" > "$CLAUDE_CONFIG_DIR/projects/p/{COPY}.jsonl""#
    );
    let copied = |text: &str| {
        format!(
            "start {COPY_SHORT}; {derived}; say {COPY} \"{text}\"; row {COPY_SHORT} {COPY} busy working $pid"
        )
    };
    let woken = "start $STUB_SHORT; row $STUB_SHORT $STUB_SID idle done $pid";
    let stop =
        "[ \"$2\" = $STUB_SHORT ] || { down \"$2\" COPY stopped; exit 0; }".replace("COPY", COPY);
    let run = |name: &str, on_wake: String, on_stop: &str| {
        let office = Office::new(name);
        office.stub("on_wake", &on_wake);
        office.stub("on_stop", on_stop);
        let line = office.say(&["--", "改一下"]);
        let stops: Vec<String> = office
            .calls()
            .into_iter()
            .filter(|c| c.contains("stop"))
            .collect();
        let copies = office.ops().last().unwrap()["copies"].clone();
        (line, stops, copies, office)
    };
    let both = [format!("stop {SHORT}"), format!("stop {COPY_SHORT}")];
    let stopped = |name: &str, on_wake: String| {
        let (line, stops, copies, office) = run(name, on_wake, &stop);
        assert_eq!(code(&line), ("copy_stopped", "check"), "{name}: {line}");
        // Something got it, and that is not the session it was for.
        assert_eq!(line["sent"], Value::Null, "{name}: {line}");
        assert_eq!(stops, both, "{name}");
        assert_eq!(copies, json!([COPY]), "{name}");
        let pid = office.read(&format!("stub/pid.{COPY_SHORT}"));
        assert!(gone(pid.trim().parse().unwrap()), "{name}");
        let ledger = office.read("state/dispatched.jsonl");
        assert_eq!(ledger.lines().count(), 1, "a copy is no task");
    };
    std::thread::scope(|s| {
        // Its own answer names another session.
        s.spawn(|| {
            stopped(
                "k-short",
                format!("{}; woken {COPY_SHORT}; exit 0", copied("别的")),
            );
        });
        // Only the remark names it.
        s.spawn(|| {
            stopped(
                "k-note",
                format!(
                    "{}; echo 'already running, so this started a copy as {COPY_SHORT}.'; woken $STUB_SHORT; exit 0",
                    copied("别的")
                ),
            );
        });
        // Nothing names it, but it holds this very message.
        s.spawn(|| {
            stopped(
                "k-text",
                format!("{}; echo failed >&2; exit 1", copied("改一下")),
            );
        });
        // Its record ends with itself, after where it really came from.
        s.spawn(|| {
            let own = derived.replace(
                r#"{"id":"%s","via":"fork"}"#,
                &format!(r#"{{"id":"%s","via":"fork"}},{{"id":"{COPY}","via":"fork"}}"#),
            );
            assert_ne!(own, derived);
            stopped(
                "k-self",
                format!(
                    "{}; echo failed >&2; exit 1",
                    copied("改一下").replace(&derived, &own)
                ),
            );
        });
        // It holds this very message, and this session only launched it, or
        // nothing known says what it is. It may be anybody's.
        for (name, via) in [
            ("k-launch", r#","via":"launch""#),
            ("k-no-via", ""),
            ("k-new-via", r#","via":"branch""#),
        ] {
            let (run, stop) = (&run, &stop);
            let other = derived.replace(r#""%s","via":"fork""#, &format!("\"%s\"{via}"));
            assert_ne!(other, derived);
            let copied = copied("改一下").replace(&derived, &other);
            s.spawn(move || {
                let on_wake = format!("{copied}; echo failed >&2; exit 1");
                let (line, stops, copies, office) = run(name, on_wake, stop);
                assert_eq!(code(&line), ("wake_failed", "check"), "{name}: {line}");
                assert_eq!((stops.len(), copies), (1, json!([])), "{name}: {line}");
                let pid = office.read(&format!("stub/pid.{COPY_SHORT}"));
                assert!(alive(pid.trim().parse().unwrap()), "{name} was stopped");
            });
        }
        // The command hangs, and the copy shows up after it was given up on.
        s.spawn(|| {
            stopped(
                "k-late",
                format!(
                    "(sleep 32; {}) < /dev/null > /dev/null 2>&1 &\n{HUNG}",
                    copied("改一下")
                ),
            );
        });
        s.spawn(|| {
            let on_wake = format!("{}; woken {COPY_SHORT}; exit 0", copied("改一下"));
            let cannot = "[ \"$2\" = $STUB_SHORT ] || exit 1";
            let (line, stops, copies, _office) = run("k-cannot", on_wake, cannot);
            assert_eq!(code(&line), ("copy_running", "check"), "{line}");
            assert_eq!(line["sent"], Value::Null, "{line}");
            assert!(line["error"].as_str().unwrap().contains(COPY_SHORT));
            assert_eq!(stops, both);
            assert_eq!(copies, json!([COPY]));
        });
        // Of the same conversation, but with another message: the owner's.
        s.spawn(|| {
            let on_wake = format!(
                "{}; {woken}; woken $STUB_SHORT; exit 0",
                copied("站主自己发的")
            );
            let (line, stops, copies, office) = run("k-theirs", on_wake, &stop);
            assert_eq!(line["ok"], true, "{line}");
            assert_eq!(stops.len(), 1);
            assert_eq!(copies, json!([]));
            let pid = office.read(&format!("stub/pid.{COPY_SHORT}"));
            assert!(alive(pid.trim().parse().unwrap()));
        });
        s.spawn(|| {
            let on_wake = format!("{}; exit 1", copied("站主自己发的"));
            let (line, stops, _, _office) = run("k-unproven", on_wake, &stop);
            assert_eq!(code(&line), ("wake_failed", "check"), "{line}");
            let note = line["final"]["note"].as_str().unwrap();
            assert!(note.contains(COPY_SHORT), "{note}");
            assert_eq!(stops.len(), 1);
        });
        // It holds this very message, but not all of where it came from
        // could be read. It may be the owner's own.
        s.spawn(|| {
            let torn = format!(
                r#"printf '{{"type":"derived-from","v\n' >> "$CLAUDE_CONFIG_DIR/projects/p/{COPY}.jsonl""#
            );
            for (name, then, want) in [
                ("k-doubt", "echo failed >&2; exit 1".to_owned(), "wake_failed"),
                (
                    "k-doubt-ok",
                    format!("{woken}; woken $STUB_SHORT; exit 0"),
                    "unknown",
                ),
            ] {
                // With no record at all to read, and with one that says so.
                for known in [true, false] {
                    let copied = if known {
                        copied("改一下")
                    } else {
                        copied("改一下").replace(&derived, ":")
                    };
                    if known && want == "unknown" {
                        continue;
                    }
                    let on_wake = format!("{copied}; {torn}; {then}");
                    let (line, stops, copies, office) = run(name, on_wake, &stop);
                    assert_eq!(code(&line), (want, "check"), "{known}: {line}");
                    assert_eq!(line["sent"], Value::Null, "{line}");
                    let note = line["final"]["note"].as_str().unwrap();
                    assert!(note.contains(COPY_SHORT), "{note}");
                    assert_eq!((stops.len(), copies), (1, json!([])), "{line}");
                    let pid = office.read(&format!("stub/pid.{COPY_SHORT}"));
                    assert!(alive(pid.trim().parse().unwrap()), "it was stopped");
                }
            }
        });
        // It says there is a copy, and there is nothing to prove which.
        s.spawn(|| {
            let on_wake = format!("{woken}; echo 'this started a copy'; woken $STUB_SHORT; exit 0");
            let (line, stops, _, _office) = run("k-which", on_wake, &stop);
            assert_eq!(code(&line), ("copy_running", "check"), "{line}");
            assert_eq!(stops.len(), 1);
        });
        // The id it prints was somebody's session before this command ran.
        s.spawn(|| {
            let office = Office::new("k-known");
            let theirs = office.orphan("\"$STUB/session\" \"$LIFE\"", "theirs");
            office.row(
                COPY_SHORT,
                json!({"sessionId":COPY,"status":"idle","state":"done","pid":theirs}),
            );
            office.stub("on_wake", &format!("woken {COPY_SHORT}; exit 0"));
            let line = office.say(&["--", "改一下"]);
            assert_eq!(code(&line), ("copy_running", "check"), "{line}");
            assert_eq!(office.calls().len(), 2, "{:?}", office.calls());
            assert!(alive(theirs));
        });
    });
}

/// "Sent" is only what can be shown. Anything else must not be sent again,
/// unless it is certain that nothing was started at all.
#[test]
fn a_wake_that_cannot_be_confirmed_is_not_a_success() {
    let run = |name: &str, on_wake: &str, want: (&str, &str)| {
        let office = Office::new(name);
        office.stub("on_wake", on_wake);
        let line = office.do_it("say");
        assert_eq!(code(&line), want, "{name}: {line}");
        assert_eq!(line.get("sent"), Some(&Value::Null), "{name}: {line}");
        assert_eq!(office.ops().last().unwrap()["receipt"], line, "{name}");
        assert_eq!(office.wakes().len(), 1, "{name}");
        assert_ne!(line["final"]["run"], "running", "{name}");
    };
    std::thread::scope(|s| {
        s.spawn(|| run("w-fail", "echo no >&2; exit 1", ("wake_failed", "check")));
        s.spawn(|| run("w-none", "woken $STUB_SHORT; exit 0", ("unknown", "check")));
        s.spawn(|| run("w-mute", "exit 0", ("unknown", "check")));
        s.spawn(|| run("w-hang", HUNG, ("unknown", "check")));
        // Given up on, and then it did wake the session. That may be this
        // message arriving or not, so it is not sent again and not stopped.
        s.spawn(|| {
            let office = Office::new("w-late");
            office.stub(
                "on_wake",
                &format!("(sleep 32; start $STUB_SHORT; say $STUB_SID 改一下; row $STUB_SHORT $STUB_SID busy working $pid) < /dev/null > /dev/null 2>&1 &\n{HUNG}"),
            );
            let id = op_id();
            let args = ["--op-id", &id, "--", "改一下"];
            let line = office.say(&args);
            assert_eq!(code(&line), ("unknown", "check"), "{line}");
            assert_eq!(line["final"]["run"], "running", "{line}");
            let again = office.say(&args);
            assert_eq!(again["replayed"], true);
            assert_eq!(again.get("sent"), Some(&Value::Null), "{again}");
            let again = office.say(&["--", "改一下"]);
            assert_eq!(again["code"], "busy", "{again}");
            assert_eq!(office.calls(), [&format!("stop {SHORT}"), "wake"]);
            let pid = office.read(&format!("stub/pid.{SHORT}"));
            assert!(alive(pid.trim().parse().unwrap()));
            assert_eq!(office.ops().last().unwrap()["copies"], json!([]));
        });
    });
    let office = Office::new("w-missing");
    office.down("done");
    // Found, then nothing can run it. Never taken away: the next one found
    // would be the Mac's own. Moved into place, as a shell reads its script
    // while it runs.
    let broken = office.path("stub/broken");
    write_exe(&broken, "#!/nowhere/sh\n");
    office.stub(
        "on_agents",
        &format!(
            "[ $(wc -l < \"$STUB/agents\") -eq 2 ] && mv '{}' '{}'",
            broken.display(),
            office.path("bin/claude").display()
        ),
    );
    let line = office.do_it("say");
    assert_eq!(code(&line), ("wake_failed", "new_op"), "{line}");
    assert_eq!(line["sent"], false, "it never ran: {line}");

    // No list to check against right before the wake, so there is none.
    let office = Office::new("w-nolist");
    office.down("done");
    office.stub(
        "on_agents",
        "[ $(wc -l < \"$STUB/agents\") -eq 2 ] && exit 1",
    );
    let line = office.do_it("say");
    assert_eq!(code(&line), ("wake_failed", "new_op"), "{line}");
    assert_eq!(line["sent"], false, "{line}");
}

// ── one operation, once ──────────────────────────────────────────────────

/// The page and Telegram both retry, and so does a person. Whatever the
/// timing, one id is one message, and two messages never overlap.
#[test]
fn operations_at_once_run_one_after_the_other_and_each_only_once() {
    let office = Office::new("once");
    let id = op_id();
    let args = ["say", "--task", "17", "--op-id", &id, "--", "一次"];
    let children: Vec<Started> = (0..6).map(|_| office.spawn(&args)).collect();
    let lines: Vec<Value> = children.into_iter().map(|c| answer(c, &args)).collect();
    assert_eq!(office.wakes().len(), 1, "{lines:?}");
    for line in &lines {
        let running = code(line) == ("op_running", "same_op");
        assert!(line["ok"] == true || running, "{line}");
        // One that found it taken cannot say what the other is doing.
        let want = if running { Value::Null } else { true.into() };
        assert_eq!(line.get("sent"), Some(&want), "{line}");
    }
    assert!(lines.iter().any(|l| l["replayed"] == false));

    let office = Office::new("serial");
    let inside = |on: &str| {
        format!(
            "mkdir \"$STUB/inside\" || echo overlap >> \"$STUB/calls\"; sleep 0.3; rmdir \"$STUB/inside\"; {on}"
        )
    };
    office.stub("on_stop", &inside(""));
    office.stub("on_wake", &inside(""));
    let all = [
        &["say", "--task", "17", "--", "一"][..],
        &["redirect", "--task", "17", "--", "二"],
        &["stop", "--task", "17"],
        &["say", "--task", SID, "--", "三"],
    ];
    let children: Vec<Started> = all.iter().map(|args| office.spawn(args)).collect();
    let mut sent = 0;
    for (child, args) in children.into_iter().zip(all) {
        let line = answer(child, args);
        if line["ok"] != true {
            assert_eq!(code(&line), ("locked", "new_op"), "{line}");
        } else if args[0] != "stop" {
            sent += 1;
        }
    }
    let calls = office.calls();
    assert!(
        !calls.iter().any(|c| c == "overlap" || c.contains("early")),
        "{calls:?}"
    );
    assert_eq!(office.wakes().len(), sent);
}

/// A process can die anywhere. Before it began, nothing happened and the id
/// still works. After that nobody knows, and it must never run again.
#[test]
fn a_crash_at_any_step_never_repeats_a_stop_or_a_message() {
    let hang = HANG;
    for (step, begun) in [
        ("on_auth", false),
        ("on_agents", false),
        ("on_stop", true),
        ("after_stop", true),
        ("on_wake", true),
        ("after_wake", true),
    ] {
        let office = Office::new(&format!("x-{}", step.replace('_', "")));
        match step {
            "after_stop" => {
                let then = format!("[ -f \"$STUB/calls\" ] && {{ {hang}; }}");
                office.stub("on_agents", &then);
            }
            "after_wake" => {
                let then = format!("[ -f \"$STUB/args\" ] && {{ {hang}; }}");
                office.stub("on_agents", &then);
            }
            step => office.stub(step, hang),
        }
        let id = op_id();
        let args = ["say", "--task", "17", "--op-id", &id, "--", "一次"];
        let mut child = office.spawn(&args);
        office.wait_for("stub/here");
        child.kill().unwrap();
        child.wait().unwrap();
        for hook in ["on_auth", "on_agents", "on_stop", "on_wake"] {
            office.unstub(hook);
        }
        let before = office.calls();
        let line = office.ask(&args);
        if begun {
            assert_eq!(office.state(&id), "unknown", "{step}");
            assert_eq!(code(&line), ("unknown", "check"), "{step}: {line}");
            // Before the wake, during it or after: the journal cannot tell.
            assert_eq!(line.get("sent"), Some(&Value::Null), "{step}: {line}");
            // Nor for something else: what the first one did is not known, so
            // it is no clean reuse of an id either.
            let journal = office.read("state/ops.jsonl");
            for other in [
                &["say", "--task", "17", "--op-id", &id, "--", "别的"][..],
                &["stop", "--task", "17", "--op-id", &id],
            ] {
                let line = office.ask(other);
                assert_eq!(code(&line), ("unknown", "check"), "{step}: {line}");
            }
            assert_eq!(office.read("state/ops.jsonl"), journal, "{step}");
            assert_eq!(office.calls(), before, "{step} ran again");
            assert!(office.wakes().len() <= 1, "{step}");
        } else {
            assert_eq!(before, [""; 0], "{step}");
            assert_eq!(line["ok"], true, "{step}: {line}");
            assert_eq!(office.wakes().len(), 1, "{step}");
            assert_eq!(office.state(&id), "done", "{step}");
        }
    }
}

/// A retry can be refused before it ever gets to its id: the ledger cannot be
/// read just then, or the folder moved. "Not sent" would be about this one
/// try, and its sender reads it as about the message that did arrive.
#[test]
fn a_refused_retry_never_denies_what_an_earlier_one_sent() {
    let office = Office::new("retry");
    let id = op_id();
    let repo = office.path("repo").display().to_string();
    #[rustfmt::skip]
    let named = |host, dir| [
        "say", "--host", host, "--session", SID, "--dir", dir, "--op-id", &*id, "--", "一次",
    ];
    let refused = |want: &str, sent: Value| {
        let ledger = office.path("state/dispatched.jsonl");
        let rows = std::fs::read(&ledger).unwrap();
        let typed = ["redirect", "--task", "18", "--op-id", &id, "--", "一次"];
        let other = ["say", "--task", "18", "--op-id", &id, "--", "一次"];
        let empty = ["say", "--task", "17", "--op-id", &id, "--", " "];
        for (args, code) in [
            (&named("cursor", &*repo)[..], "wrong_host"),
            (&named("claude", "/"), "bad_request"),
            (&typed, "no_such_task"),
            (&other, "no_such_task"),
            (&empty, "bad_request"),
        ] {
            let line = office.ask(args);
            assert_eq!(line["code"], code, "{want}: {line}");
            assert_eq!(line.get("sent"), Some(&sent), "{want}: {line}");
        }
        let malformed = ["say", "--deliver", "--op-id", &id, "--queue"];
        let line = office.ask(&malformed);
        assert_eq!(line.get("sent"), Some(&sent), "{want}: {line}");
        std::fs::remove_file(&ledger).unwrap();
        std::fs::create_dir(&ledger).unwrap();
        let line = office.ask(&named("claude", &*repo));
        assert_eq!((&line["code"], &line["sent"]), (&"locked".into(), &sent));
        // It may have arrived, so it is not one to send again.
        let retry = if sent.is_null() { "check" } else { "new_op" };
        assert_eq!(line["retry"], retry, "{want}: {line}");
        std::fs::remove_dir(&ledger).unwrap();
        std::fs::write(&ledger, &rows).unwrap();
    };
    refused("new", false.into());
    // No id at all, so there was no earlier one.
    for args in [&["say", "--task"][..], &["say", "--deliver"], &["redirect"]] {
        let line = office.ask(args);
        assert_eq!(
            (&line["op_id"], &line["sent"]),
            (&Value::Null, &false.into())
        );
    }
    let pid = office.live("busy", "working");
    let queue = [
        "say", "--task", "17", "--queue", "--op-id", &id, "--", "一次",
    ];
    let queued = office.ask(&queue);
    assert_eq!(
        (&queued["queued"], &queued["sent"]),
        (&true.into(), &false.into())
    );
    office.state(&id);
    refused("queued", false.into());
    office.live_as(pid, "idle", "done");
    let sent = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!((&sent["ok"], &sent["sent"]), (&true.into(), &true.into()));
    office.state(&id);
    refused("sent", Value::Null);
    let mut other = queue;
    other[7] = "别的";
    let line = office.ask(&other);
    assert_eq!(code(&line), ("op_conflict", "never"), "{line}");
    assert_eq!(line.get("sent"), Some(&Value::Null), "{line}");

    // With no journal to look in, an earlier one cannot be ruled out.
    let journal = office.path("state/ops.jsonl");
    std::fs::rename(&journal, office.path("state/kept")).unwrap();
    std::fs::create_dir(&journal).unwrap();
    for args in [&named("cursor", &*repo)[..], &named("claude", &*repo)] {
        let line = answer(office.spawn(args), args);
        assert_eq!(line["ok"], false, "{line}");
        assert_eq!(line.get("sent"), Some(&Value::Null), "{line}");
    }
    std::fs::remove_dir(&journal).unwrap();

    // A receipt from before there was this field is repeated as it is. Any
    // value put in now would be a guess.
    let mut rows: Vec<Value> = std::fs::read_to_string(office.path("state/kept"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let end = rows.last_mut().unwrap()["receipt"].as_object_mut().unwrap();
    assert_eq!(end.remove("sent"), Some(true.into()));
    let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
    std::fs::write(&journal, text).unwrap();
    let line = office.ask(&queue);
    assert_eq!(line["replayed"], true, "{line}");
    assert!(line.get("sent").is_none(), "{line}");
    assert_eq!(office.wakes().len(), 1);
}

/// Without this record a retry would run it a second time, so an outcome
/// that cannot be written down is not reported as known either.
#[test]
fn an_outcome_that_cannot_be_recorded_is_unknown() {
    let lock = |office: &Office, hook: &str| {
        // Append-only from here on fails: the journal is now a directory.
        office.stub(
            hook,
            &format!(
                "mv '{0}' '{0}.old'; mkdir '{0}'",
                office.path("state/ops.jsonl").display()
            ),
        );
    };
    let office = Office::new("norecord");
    lock(&office, "on_wake");
    let id = op_id();
    let args = ["say", "--task", "17", "--op-id", &id, "--", "改一下"];
    let line = answer(office.spawn(&args), &args);
    assert_eq!(code(&line), ("unknown", "check"), "{line}");
    assert_eq!(line["final"]["run"], "idle", "what was found still counts");
    assert_eq!(line["sent"], true, "and so does what was done: {line}");
    assert_eq!(office.wakes().len(), 1);
    // All a later one has to go by is what was written down.
    let journal = office.path("state/ops.jsonl");
    let again = answer(office.spawn(&args), &args);
    assert_eq!(again["ok"], false, "{again}");
    assert_eq!(again.get("sent"), Some(&Value::Null), "{again}");
    std::fs::remove_dir(&journal).unwrap();
    std::fs::rename(office.path("state/ops.jsonl.old"), &journal).unwrap();
    let again = office.ask(&args);
    assert_eq!(code(&again), ("unknown", "check"), "{again}");
    assert_eq!(again.get("sent"), Some(&Value::Null), "{again}");
    assert_eq!(office.wakes().len(), 1);

    // Stopped, and what it stopped for was never sent.
    let office = Office::new("norecord-stop");
    lock(&office, "on_stop");
    let args = ["redirect", "--task", "17", "--", "改"];
    let line = answer(office.spawn(&args), &args);
    assert_eq!(code(&line), ("unknown", "check"), "{line}");
    assert_eq!((&line["sent"], office.wakes().len()), (&false.into(), 0));

    let office = Office::new("nobegin");
    std::fs::create_dir(office.path("state/ops.jsonl")).unwrap();
    let line = office.do_it("stop");
    assert_eq!(line["ok"], false, "{line}");
    office.untouched("acted with no record of it");
}

// ── finishing ────────────────────────────────────────────────────────────

/// A task still running must not disappear from the list, and one that is
/// replied to again has to be back on it, in the same session.
#[test]
fn a_task_is_archived_only_once_it_is_stopped_and_a_reply_brings_it_back() {
    let office = Office::new("finish");
    let pid = office.live("idle", "done");
    let archived = || office.ask(&["tasks", "--json", "--all"])["tasks"][0]["archived"].clone();
    let line = office.do_it("finish");
    assert_eq!(
        (
            &line["ok"],
            &line["final"]["archived"],
            &line["final"]["run"]
        ),
        (&true.into(), &true.into(), &"stopped".into()),
        "{line}"
    );
    assert!(!alive(pid));
    assert_eq!(archived(), true);
    // Refused before anything was done, it is where it was too.
    let before = std::fs::read(office.transcript_path(SID)).unwrap();
    office.append(SID, &[launched("a1")]);
    for cmd in ["say", "redirect"] {
        let line = office.do_it(cmd);
        assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
        assert_eq!(line["final"]["archived"], true, "{cmd}: {line}");
    }
    std::fs::write(office.transcript_path(SID), before).unwrap();
    office.stub("on_wake", "exit 1");
    let line = office.do_it("say");
    assert_eq!(line["code"], "wake_failed", "{line}");
    assert_eq!(
        (&line["final"]["archived"], archived()),
        (&true.into(), true.into()),
        "a message that failed changes nothing"
    );
    office.unstub("on_wake");
    let line = office.do_it("say");
    assert_eq!(
        (&line["ok"], &line["session_id"], archived()),
        (&true.into(), &SID.into(), false.into()),
        "{line}"
    );

    assert_eq!(office.do_it("finish")["ok"], true);
    assert_eq!(archived(), true);
    let line = office.do_it("unarchive");
    assert_eq!(
        (&line["ok"], &line["final"]["verified_by"]),
        (&true.into(), &"ledger".into())
    );
    assert_eq!(archived(), false);
}

// ── the queue ────────────────────────────────────────────────────────────

/// "Queued" is a promise: not now, once, and without stopping anything for
/// it. The sender is told only what is true at each point.
#[test]
fn a_queued_message_waits_its_turn_and_arrives_once() {
    let office = Office::new("queue");
    let pid = office.live("waiting", "blocked");
    let flight = |kinds: &[&str]| office.job(json!({"tasks":kinds.len(),"kinds":kinds}));
    let id = op_id();
    let args = ["--queue", "--op-id", &id, "--", "跑完再说"];
    let queued = office.say(&args);
    assert_eq!(
        (&queued["ok"], &queued["queued"], &queued["blocked_by"]),
        (&true.into(), &true.into(), &"waiting".into()),
        "{queued}"
    );
    assert_eq!(queued.get("other"), Some(&Value::Null));
    assert_eq!(queued["final"]["run"], "waiting");
    assert_eq!(office.say(&args)["replayed"], true);
    let body = office.path(&format!("state/queue/{id}.json"));
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&body), mode(body.parent().unwrap())), (0o600, 0o700));
    // Nothing gets past it, agreed to or not.
    for more in [&["--"][..], &["--queue", "--"], &["--allow-resume", "--"]] {
        let line = office.say(&[more, &["插队"]].concat());
        assert_eq!(code(&line), ("queue_full", "new_op"), "{line}");
    }
    let deliver = || office.ask(&["say", "--deliver", "--op-id", &id]);
    let still = json!({"ok":true,"op":"deliver","op_id":id,"queued":true,
        "blocked_by":"waiting","other":null});
    assert_eq!(deliver(), still);
    for hook in [
        ("on_agents", "exit 1"),
        ("on_auth", "echo '{\"loggedIn\":false}'; exit 0"),
    ] {
        office.stub(hook.0, hook.1);
        assert_eq!(deliver()["blocked_by"], "locked");
        office.unstub(hook.0);
    }
    assert_eq!(office.state(&id), "queued");
    office.untouched("stopped for a queued message");
    assert!(alive(pid) && body.exists());

    // Its turn over with a command still running: typed in beside it.
    flight(&["local_bash"]);
    office.live_as(pid, "busy", "done");
    let line = deliver();
    assert_eq!(
        (&line["ok"], &line["op"], &line["queued"]),
        (&true.into(), &"say".into(), &false.into()),
        "{line}"
    );
    assert_eq!(line["session_id"], SID);
    assert_eq!(office.calls(), [format!("attach {SHORT}")]);
    assert_eq!(office.read("stub/typed"), "跑完再说\n");
    assert!(alive(pid), "nothing was stopped for it");
    let done = json!({"ok":true,"op":"deliver","op_id":id,"queued":false,"state":"done"});
    assert_eq!(deliver(), done);
    assert_eq!(office.calls().len(), 1, "it arrived once");
    assert!(!body.exists(), "its text is kept only while it waits");
    assert_eq!(office.say(&args)["queued"], false, "the final answer");
    let late = office.ask(&["cancel", "--task", "17", "--target", &id]);
    assert_eq!(code(&late), ("already_sent", "never"), "{late}");
}

/// It is sent by whatever program is installed at that moment, which can be
/// an older one. `d7e4d4c` and everything since `02c4732` routes `say` to a
/// `parse_say` that ends with its usage at the first argument it does not
/// know, before it reads or writes anything. A `deliver` would open that
/// version's window, which clears the events. So the flag has to come first,
/// and nothing may stand beside it that would mean a message in either one.
#[test]
fn sending_a_queued_message_is_a_say_that_takes_nothing_else() {
    let office = Office::new("deliver");
    let pid = office.live("busy", "working");
    let id = office.queue("等一下");
    office.live_as(pid, "idle", "done");
    let ready = ["say", "--deliver", "--op-id", &id];
    for more in [
        &["--task", "17"][..],
        &["--queue"],
        &["--allow-resume"],
        &["--target", &id],
        &["--host", "claude"],
        &["--deliver"],
        &["--op-id", &id],
        &["--", "正文"],
        &["--"],
    ] {
        let line = office.ask(&[&ready[..], more].concat());
        assert_eq!(code(&line), ("bad_request", "never"), "{more:?}: {line}");
        assert_eq!(line["op"], "deliver", "{more:?}");
    }
    for args in [
        &["say", "--deliver"][..],
        &["say", "--deliver", "--op-id", "1"],
        &["say", "--op-id", &id, "--deliver"],
        &["say", "--task", "17", "--deliver", "--", "x"],
        &["stop", "--deliver", "--op-id", &id],
    ] {
        let line = office.ask(args);
        assert_eq!(code(&line), ("bad_request", "never"), "{args:?}: {line}");
    }
    // As a command it is unknown, and an unknown one opens nothing.
    let out = output(&mut office.command(&["deliver", "--op-id", &id]));
    assert_eq!((out.status.code(), out.stdout.len()), (Some(2), 0));
    office.untouched("sent by a malformed request");
    assert_eq!(office.state(&id), "queued");
    assert_eq!(office.ask(&ready)["ok"], true);
    assert_eq!(office.wakes().len(), 1);
}

/// What may wait, and what a person has to settle first. Kept waiting, a
/// message nobody can ever deliver looks like one on its way.
#[test]
fn only_a_passing_obstacle_queues_a_message() {
    let office = Office::new("may-queue");
    let pid = office.live("busy", "working");
    let ask = || {
        let line = office.say(&["--queue", "--", "继续"]);
        if line["ok"] == true {
            let id = line["op_id"].as_str().unwrap();
            let gone = office.ask(&["cancel", "--task", "17", "--target", id]);
            assert_eq!(gone["ok"], true, "{gone}");
            return line["blocked_by"].as_str().unwrap().to_owned();
        }
        format!("no: {}", code(&line).0)
    };
    assert_eq!(ask(), "busy");
    office.live_as(pid, "waiting", "blocked");
    assert_eq!(ask(), "waiting");
    office.row(
        SHORT,
        json!({"kind":"interactive","status":"idle","pid":pid}),
    );
    assert_eq!(ask(), "interactive");
    office.row(SHORT, json!({"state":"working"}));
    assert_eq!(ask(), "busy", "it may restart by itself");
    office.live_as(pid, "idle", "done");
    office.stub("on_agents", "exit 1");
    assert_eq!(ask(), "locked");
    office.unstub("on_agents");
    let locks = office.path("state/locks");
    let held = std::fs::File::create(locks.join(format!("session-{SID}.lock"))).unwrap();
    held.lock().unwrap();
    assert_eq!(ask(), "locked");
    held.unlock().unwrap();

    office.stub("on_auth", "echo '{\"loggedIn\":false}'; exit 0");
    assert_eq!(ask(), "no: host_down");
    office.unstub("on_auth");
    office.down("stopped");
    office.append(SID, &[launched("a1")]);
    assert_eq!(ask(), "no: resumes_agents");
    // With no turn to compare with later, it could never be sent.
    office.live_as(pid, "busy", "working");
    office.transcript(SID, &[says("没有真人消息")]);
    assert_eq!(ask(), "no: busy");
    std::fs::rename(office.path("repo"), office.path("moved")).unwrap();
    let args = ["say", "--task", "17", "--queue", "--", "x"];
    let mut command = office.command(&args);
    let child = office.start(command.current_dir(&office.root));
    assert_eq!(answer(child, &args)["code"], "bad_request");
    office.untouched("queueing touched a session");
}

/// An answer to a question that is no longer the question can do anything.
/// It goes back to its sender, and is never sent on its own.
#[test]
fn an_old_answer_is_never_given_to_a_new_question() {
    let asked = |question: &str| [says(&format!("好。\n\n{question}")), over()];
    let office = |name: &str| {
        let office = Office::new(name);
        // Queued while it waited for a click on the Mac.
        office.live("waiting", "blocked");
        office.append(SID, &asked("问：红还是蓝？"));
        let id = office.queue("蓝");
        office.job(json!({"tasks":0,"kinds":[]}));
        office.live_as(
            office.read(&format!("stub/pid.{SHORT}")).parse().unwrap(),
            "idle",
            "blocked",
        );
        (office, id)
    };
    let mid_turn = json!({"type":"attachment","timestamp":"2026-01-01T00:05:00.000Z",
        "attachment":{"type":"queued_command","commandMode":"prompt","prompt":"新消息",
        "source_uuid":"x","origin":{"kind":"human"}}});
    for (name, then) in [
        ("stale-q", asked("问：要不要删库？").to_vec()),
        ("stale-h", vec![human(300, "先别动"), says("好"), over()]),
        // The same words again are another message.
        ("stale-same", vec![human(300, "写接口"), says("好"), over()]),
        ("stale-mid", vec![mid_turn.clone(), says("好"), over()]),
    ] {
        let (office, id) = office(name);
        office.append(SID, &then);
        let line = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(code(&line), ("stale", "new_op"), "{name}: {line}");
        assert_eq!(
            (&line["op"], &line["queued"]),
            (&"say".into(), &false.into()),
            "{name}"
        );
        assert_eq!(office.state(&id), "done", "{name}");
        office.untouched(name);
        let again = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(again["state"], "done", "{name}");
    }
    // The same question again, or none any more, can still be answered.
    for (name, then) in [
        ("fresh-same", asked("问：红还是蓝？")),
        ("fresh-none", [says("收到子代理通知"), over()]),
    ] {
        let (office, id) = office(name);
        office.append(SID, &then);
        let line = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(line["ok"], true, "{name}: {line}");
        assert_eq!(office.wakes()[0][4], "蓝", "{name}");
    }
    // Not knowing whether someone wrote is no reason to send, or to give up.
    let (office, id) = office("fresh-unsure");
    let mut unknown = mid_turn;
    unknown["attachment"]["prompt"] = "长".repeat(400_000).into();
    unknown["attachment"]
        .as_object_mut()
        .unwrap()
        .remove("origin");
    office.append(SID, &[unknown, says("好"), over()]);
    let line = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!(
        (&line["queued"], &line["blocked_by"]),
        (&true.into(), &"locked".into()),
        "{line}"
    );
    office.untouched("sent without knowing");
}

/// Nobody is there to agree when its turn comes. Its sender hears why it was
/// not sent, and decides again.
#[test]
fn a_queued_message_never_brings_old_subagents_back() {
    let office = Office::new("queue-resume");
    office.live("busy", "working");
    let id = office.queue("继续");
    office.append(SID, &[launched("a1")]);
    office.down("stopped");
    office.job_state("stopped", Value::Null);
    let line = office.ask(&["say", "--deliver", "--op-id", &id]);
    assert_eq!(code(&line), ("resumes_agents", "new_op"), "{line}");
    assert_eq!(
        line["error"],
        "没有送到：再次续聊会恢复之前的子代理，需要你确认"
    );
    assert_eq!(
        (&line["op"], &line["queued"]),
        (&"say".into(), &false.into())
    );
    assert_eq!(office.state(&id), "done");
    office.untouched("woken by a queued message");
}

/// A stop that then starts again by itself is not a stop. One that failed
/// leaves everything, the waiting message too, as it was.
#[test]
fn a_stop_takes_the_waiting_message_with_it_only_if_it_worked() {
    for cmd in ["stop", "finish", "redirect"] {
        let office = Office::new(&format!("drop-{cmd}"));
        office.live("busy", "working");
        let id = office.queue("等一下");
        let line = office.do_it(cmd);
        assert_eq!(
            (&line["ok"], &line["queue_cancelled"]),
            (&true.into(), &true.into()),
            "{cmd}: {line}"
        );
        let end = office.ask(&["op", "--op-id", &id])["receipt"].clone();
        assert_eq!(code(&end), ("cancelled", "new_op"), "{cmd}");
        assert_eq!(end["sent"], false, "{cmd}: {end}");
        let wakes = office.wakes().len();
        let late = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(late["state"], "done", "{cmd}");
        assert_eq!(office.wakes().len(), wakes, "{cmd} was started again");
    }
    let office = Office::new("drop-fail");
    office.live("busy", "working");
    let id = office.queue("等一下");
    office.stub("on_stop", "exit 1");
    let line = office.do_it("stop");
    assert_eq!(line["code"], "stop_timeout", "{line}");
    assert!(line.get("queue_cancelled").is_none(), "{line}");
    assert_eq!(office.state(&id), "queued");

    let office = Office::new("drop-cancel");
    office.live("busy", "working");
    let id = office.queue("等一下");
    let own = op_id();
    let args = ["cancel", "--task", "17", "--target", &id, "--op-id", &own];
    let line = office.ask(&args);
    assert_eq!(
        (&line["ok"], &line["op"], &line["op_id"]),
        (&true.into(), &"cancel".into(), &own.as_str().into()),
        "{line}"
    );
    assert_eq!(office.ask(&args)["replayed"], true);
    let other = office.ask(&["cancel", "--task", "17", "--target", &op_id()]);
    assert_eq!(code(&other), ("bad_request", "never"), "{other}");
}

/// Told it was cancelled, or stopped, its sender must be able to rely on it.
/// Whatever the timing, one side wins, and only that side says it did.
#[test]
fn sending_cancelling_and_stopping_at_once_have_one_outcome() {
    for round in 0..6 {
        let office = Office::new(&format!("win-{round}"));
        let pid = office.live("busy", "working");
        let id = office.queue("等一下");
        office.live_as(pid, "idle", "done");
        // Wide enough for the others to come in between.
        office.stub("on_auth", "sleep 0.1");
        let deliver = ["say", "--deliver", "--op-id", &id];
        let cancel = ["cancel", "--task", "17", "--target", &id];
        let stop = ["stop", "--task", "17"];
        let spawn = |args: &[&str]| {
            let child = office.spawn(args);
            std::thread::sleep(Duration::from_millis(20 * round));
            child
        };
        let children = [
            (spawn(&deliver), &deliver[..]),
            (spawn(&deliver), &deliver[..]),
            (spawn(if round % 2 == 0 { &cancel } else { &stop }), {
                if round % 2 == 0 {
                    &cancel[..]
                } else {
                    &stop[..]
                }
            }),
        ];
        let lines: Vec<Value> = children
            .into_iter()
            .map(|(child, args)| answer(child, args))
            .collect();
        let sent = office.wakes().len();
        assert!(sent <= 1, "{lines:?}");
        let end = office.ask(&["op", "--op-id", &id])["receipt"].clone();
        let cancelled = end["code"] == "cancelled";
        assert_ne!(cancelled, end["ok"] == true, "{end}");
        assert_eq!(sent == 1, end["ok"] == true, "{end} {lines:?}");
        let other = &lines[2];
        let says =
            other["queue_cancelled"] == true || (other["op"] == "cancel" && other["ok"] == true);
        assert_eq!(says, cancelled, "{other}");
        if other["op"] == "stop" && other["ok"] == true {
            // Last of all, or it dropped the message: either way it is down.
            let list = office.read(&format!("stub/rows/{SHORT}"));
            assert!(!list.contains("pid"), "{list}");
        }
        let again = office.ask(&deliver);
        assert_eq!(again["queued"], false);
        assert_eq!(office.wakes().len(), sent);
    }
}

/// The window dies and restarts mid-delivery. Nothing confirmed may be lost,
/// and nothing that may have been sent may go out again.
#[test]
fn a_crashed_delivery_is_sent_later_or_never_but_not_twice() {
    let hang = HANG;
    for (hook, begun) in [("on_auth", false), ("on_stop", true), ("on_wake", true)] {
        let office = Office::new(&format!("xq-{}", hook.replace('_', "")));
        let pid = office.live("busy", "working");
        let id = office.queue("等一下");
        office.live_as(pid, "idle", "done");
        office.stub(hook, hang);
        let mut child = office.spawn(&["say", "--deliver", "--op-id", &id]);
        office.wait_for("stub/here");
        // Meanwhile another attempt changes nothing.
        let busy = office.ask(&["say", "--deliver", "--op-id", &id]);
        assert_eq!(
            (&busy["queued"], &busy["blocked_by"]),
            (&true.into(), &"locked".into()),
            "{hook}"
        );
        child.kill().unwrap();
        child.wait().unwrap();
        office.unstub(hook);
        let before = office.calls();
        if begun {
            assert_eq!(office.state(&id), "unknown", "{hook}");
            let late = office.ask(&["say", "--deliver", "--op-id", &id]);
            assert_eq!(
                (&late["queued"], &late["state"]),
                (&false.into(), &"unknown".into()),
                "{hook}"
            );
            assert_eq!(office.calls(), before, "{hook} ran again");
            let cancel = office.ask(&["cancel", "--task", "17", "--target", &id]);
            assert_eq!(code(&cancel), ("already_sent", "never"), "{hook}");
        } else {
            assert_eq!(office.state(&id), "queued", "{hook}");
            let line = office.ask(&["say", "--deliver", "--op-id", &id]);
            assert_eq!(line["ok"], true, "{hook}: {line}");
            assert_eq!(office.wakes().len(), 1, "{hook}");
        }
    }
}

// ── the form an older bridge sends ───────────────────────────────────────

/// It names a session, not a task, and used to be taken at its word: any
/// session on the Mac, in any folder.
#[test]
fn the_old_form_of_say_gets_the_same_checks() {
    let office = Office::new("legacy");
    let repo = office.path("repo").display().to_string();
    let id = op_id();
    let form = |host: &str, sid: &str, dir: &str, rest: &[&str]| {
        let named = ["say", "--host", host, "--session", sid, "--dir", dir];
        office.ask(&[&named, rest, &["--", "继续"]].concat())
    };
    let pid = office.live("busy", "working");
    assert_eq!(form("claude", SID, &repo, &[])["code"], "busy");
    office.live_as(pid, "idle", "done");
    let wrong = |line: Value, want: &str| {
        assert_eq!(line["code"], want, "{line}");
        assert_eq!(line["retry"], "never");
    };
    wrong(form("cursor", SID, &repo, &[]), "wrong_host");
    wrong(form("claude", SID, "/", &[]), "bad_request");
    wrong(form("claude", COPY, &repo, &[]), "not_dispatched");
    wrong(form("codex", SID, &repo, &[]), "bad_request");
    for bad in ["../x", "--", SHORT] {
        wrong(form("claude", bad, &repo, &[]), "bad_request");
    }
    wrong(form("dsh", "../x", &repo, &[]), "bad_request");
    let both = ["say", "--task", "17", "--host", "claude", "--", "x"];
    wrong(office.ask(&both), "bad_request");
    wrong(
        office.ask(&["stop", "--host", "claude", "--session", SID, "--dir", &repo]),
        "bad_request",
    );
    office.untouched("a request that does not match the ledger");

    let there = office.path("repo/../repo").display().to_string();
    let line = form("claude-code", SID, &there, &["--op-id", &id]);
    assert_eq!(
        (&line["ok"], &line["session_id"], &line["copy"]),
        (&true.into(), &SID.into(), &false.into()),
        "{line}"
    );
    assert_eq!(line["op_id"], id.as_str());
    let again = form("claude-code", SID, &there, &["--op-id", &id]);
    assert_eq!(again["replayed"], true);
    assert_eq!(office.wakes().len(), 1);
}

/// A message goes nowhere without the window, which reports what comes of
/// it. A stop is needed most when the window is what went wrong.
#[test]
fn without_the_window_nothing_is_sent_and_a_stop_still_works() {
    let mut office = Office::new("down");
    office.listener = None;
    for cmd in ["say", "redirect"] {
        assert_eq!(code(&office.do_it(cmd)), ("office_down", "new_op"));
    }
    let queued = office.say(&["--queue", "--", "x"]);
    assert_eq!(queued["code"], "office_down", "{queued}");
    office.untouched("sent with no window");
    assert_eq!(office.do_it("stop")["ok"], true);
}

// ── Cursor ───────────────────────────────────────────────────────────────

/// Stays in the foreground under its own name, as the launcher does.
const CURSOR: &str = r#"#!/bin/sh
PATH=/bin:/usr/bin
echo "$$" >> "$STUB/cursor.pids"
echo "$$" >> "$STUB/pids"
echo run >> "$STUB/calls"
printf '%s\0' "$@" >> "$STUB/args"
printf '\n' >> "$STUB/args"
[ -f "$STUB/on_run" ] && . "$STUB/on_run"
n=0
while [ -d "$STUB/rows" ] && [ $n -lt 1500 ]; do
    n=$((n + 1))
    sleep 0.2
done
"#;

struct Cursor {
    office: Office,
    sid: String,
}

impl Cursor {
    /// Dispatched with an operation id, so its process is on record.
    fn new(name: &str, on_run: &str) -> Self {
        let office = Office::new(name);
        write_exe(&office.path("bin/cursor-agent"), CURSOR);
        office.stub("on_run", on_run);
        std::fs::remove_file(office.path("state/dispatched.jsonl")).unwrap();
        let connected = output(&mut office.command(&["connect", "cursor"]));
        assert!(connected.status.success());
        let dir = office.path("repo").display().to_string();
        #[rustfmt::skip]
        let args = [
            "dispatch", "--submit", "--op-id", &op_id(), "--role", "backend",
            "--agent", "cursor", "--dir", &dir, "--", "写接口",
        ];
        let out = output(&mut office.command(&args));
        let line: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(line["ok"], true, "{line}");
        let sid = line["session_id"].as_str().unwrap().to_owned();
        Self { office, sid }
    }

    fn run(&self) -> Value {
        let ops = self.office.ops();
        ops.iter().rev().find(|r| r["run"].is_object()).unwrap()["run"].clone()
    }

    /// The recorded process, which has to be one of the stand-ins.
    fn pid(&self) -> i32 {
        let pid = self.run()["pid"].as_i64().unwrap();
        let ours = self.office.read("stub/cursor.pids");
        assert!(
            pid > 1 && ours.lines().any(|line| line == pid.to_string()),
            "{pid} is no stand-in: {ours}"
        );
        pid as i32
    }

    fn ask(&self, cmd: &str) -> Value {
        // What this may signal is what the journal names.
        if self.office.ops().iter().any(|row| row["run"].is_object()) {
            self.pid();
        }
        match cmd {
            "say" | "redirect" => self.office.ask(&[cmd, "--task", "1", "--", "--改"]),
            _ => self.office.ask(&[cmd, "--task", "1"]),
        }
    }

    /// Point the record at another process, as a reused number would.
    fn record(&self, change: &dyn Fn(&mut Value)) {
        let text: String = self
            .office
            .ops()
            .into_iter()
            .map(|mut row| {
                if row["run"].is_object() {
                    change(&mut row["run"]);
                }
                format!("{row}\n")
            })
            .collect();
        std::fs::write(self.office.path("state/ops.jsonl"), text).unwrap();
    }
}

/// The run is stopped with everything it started, also what left its group
/// and what ignores the first signal, and goes on in the same session.
#[test]
fn a_cursor_run_is_stopped_whole_and_goes_on_in_its_session() {
    let stubborn = "trap '' TERM; : > \"$STUB/lives/c\"; \"$STUB/session\" \"$STUB/lives/c\" stubborn & echo $! > \"$STUB/child\"; echo $! >> \"$STUB/pids\"";
    let cursor = Cursor::new("cur", stubborn);
    let (office, pid) = (&cursor.office, cursor.pid());
    office.wait_for("stub/child");
    let child: i32 = office.read("stub/child").trim().parse().unwrap();
    assert!(alive(pid) && alive(child));
    let sid = cursor.sid.clone();
    let line = cursor.ask("say");
    assert_eq!(code(&line), ("busy", "new_op"), "{line}");
    assert!(alive(pid));
    // Queued for this very run, whose operation names its turn.
    let id = op_id();
    let args = ["say", "--task", "1", "--queue", "--op-id", &id, "--", "x"];
    assert_eq!(office.ask(&args)["blocked_by"], "busy");

    let line = cursor.ask("stop");
    assert_eq!(
        (&line["ok"], &line["interrupted"], &line["queue_cancelled"]),
        (&true.into(), &true.into(), &true.into()),
        "{line}"
    );
    assert_eq!(
        (&line["final"]["run"], &line["final"]["verified_by"]),
        (&"stopped".into(), &"process".into())
    );
    assert!(gone(pid) && gone(child), "something is still running");
    assert_eq!(cursor.ask("stop")["ok"], true, "nothing left to stop");

    office.unstub("on_run");
    let log = office.read(&format!("state/cursor-{sid}.log")).len();
    let line = cursor.ask("say");
    assert_eq!(
        (&line["ok"], &line["session_id"], &line["final"]["run"]),
        (&true.into(), &sid.as_str().into(), &"running".into()),
        "{line}"
    );
    let sent = office.wakes().pop().unwrap();
    #[rustfmt::skip]
    let want = [
        "--print", "--trust", "--force", "--output-format", "stream-json",
        "--resume", &sid, "--", "--改",
    ];
    assert_eq!(sent, want);
    assert_ne!(cursor.pid(), pid);
    assert_eq!(cursor.run()["log_from"], log);
    let second = cursor.pid();
    let line = cursor.ask("redirect");
    assert_eq!(
        (&line["ok"], &line["interrupted"], &line["session_id"]),
        (&true.into(), &true.into(), &sid.as_str().into()),
        "{line}"
    );
    assert!(gone(second) && alive(cursor.pid()));
    let line = cursor.ask("finish");
    assert_eq!(line["final"]["archived"], true, "{line}");
    assert!(gone(cursor.pid()));
}

/// A process number is reused within minutes on a busy Mac. Each of the four
/// things it is known by has to hold, or a signal hits a stranger.
#[test]
fn a_cursor_process_that_is_not_proven_gets_no_signal() {
    let cursor = Cursor::new("cur-id", "");
    let (office, pid, run) = (&cursor.office, cursor.pid(), cursor.run());
    let refused = |why: &str, bystander: i32| {
        for cmd in ["stop", "redirect", "finish"] {
            let line = cursor.ask(cmd);
            assert_eq!(code(&line), ("identity", "never"), "{why}: {line}");
        }
        assert!(alive(bystander) && alive(pid), "{why}");
    };
    cursor.record(&|run| run["start"] = (run["start"].as_u64().unwrap() - 1).into());
    refused("another process's start", pid);

    // A stranger under the recorded number, leader of its own group.
    use std::os::unix::process::CommandExt;
    let mut strangers: Vec<Child> = Vec::new();
    let mut stranger = |grouped: bool, args: &[&str]| {
        let mut command = Command::new(office.path("bin").join(args[0]));
        command.args(&args[1..]).env("STUB", office.path("stub"));
        if grouped {
            command.process_group(0);
        }
        strangers.push(command.spawn().unwrap());
        let pid = strangers.last().unwrap().id() as i32;
        let start = Instant::now();
        while !office
            .read("stub/cursor.pids")
            .lines()
            .any(|l| l == pid.to_string())
        {
            let took = start.elapsed();
            assert!(took < Duration::from_secs(10), "{took:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        pid
    };
    let as_if = |pid: i32| {
        cursor.record(&|run| {
            run["pid"] = pid.into();
            run["start"] = pixtuoid_core::source::pid_start_marker(pid).unwrap().into();
        });
    };
    write_exe(&office.path("bin/other"), CURSOR);
    let sid = cursor.sid.as_str();
    let program = stranger(true, &["other", "--resume", sid]);
    as_if(program);
    refused("another program", program);
    // It only talks about the session.
    let other = "00000000-0000-4000-8000-000000000000";
    let text = format!("--resume {sid}");
    let session = stranger(true, &["cursor-agent", "--resume", other, "--", &text]);
    as_if(session);
    refused("another session", session);
    let group = stranger(false, &["cursor-agent", "--resume", sid]);
    as_if(group);
    refused("another group", group);

    // The right one, but somebody runs the session a second time.
    cursor.record(&|now| *now = run.clone());
    refused("a second process", group);
    // And a run nobody recorded is not ours to stop.
    let journal = office.read("state/ops.jsonl");
    std::fs::write(office.path("state/ops.jsonl"), "").unwrap();
    let line = cursor.ask("stop");
    assert_eq!(code(&line), ("unsupported", "never"), "{line}");
    assert_eq!(cursor.ask("say")["code"], "busy");
    let end = |mut stranger: Child| {
        assert!(alive(stranger.id() as i32));
        stranger.kill().unwrap();
        stranger.wait().unwrap();
    };
    let mut strangers = strangers.into_iter();
    let last = strangers.next().unwrap();
    strangers.for_each(end);
    std::fs::write(office.path("state/ops.jsonl"), &journal).unwrap();
    assert_eq!(cursor.ask("stop")["ok"], true);
    assert!(gone(pid));
    // Nothing runs the session any more, and its number is a stranger's. The
    // run is over then, and its task must not be stuck for good. The stranger
    // has no part in that: one signal would end it.
    as_if(program);
    cursor.record(&|run| run["start"] = (run["start"].as_u64().unwrap() - 1).into());
    for cmd in ["stop", "finish", "redirect"] {
        let line = cursor.ask(cmd);
        assert_eq!(
            (&line["ok"], &line["op"]),
            (&true.into(), &cmd.into()),
            "{line}"
        );
        assert_eq!(line["interrupted"], false, "{line}");
        assert!(alive(program), "{cmd}");
    }
    end(last);
}

/// "Stopped" has to cover what the run left behind, and a run that fails at
/// once is not a message that arrived.
#[test]
fn a_cursor_leftover_or_a_failed_start_is_not_a_success() {
    let cursor = Cursor::new("cur-fail", "");
    let office = &cursor.office;
    assert_eq!(cursor.ask("stop")["ok"], true);
    office.stub("on_run", "echo '没有登录' >&2; exit 3");
    let line = cursor.ask("say");
    assert_eq!(code(&line), ("wake_failed", "check"), "{line}");
    assert_eq!(line.get("sent"), Some(&Value::Null), "it did run: {line}");
    assert!(line["error"].as_str().unwrap().contains("没有登录"));
    // Still the first one found, but nothing can run it. Taken away, the
    // next one found would be the Mac's own.
    write_exe(&office.path("bin/cursor-agent"), "#!/nowhere/sh\n");
    let line = cursor.ask("say");
    assert_eq!(code(&line), ("wake_failed", "new_op"), "{line}");
    assert_eq!(line["sent"], false, "it never ran: {line}");
}

// ── DSH ──────────────────────────────────────────────────────────────────

/// A Host that answers each operation with what `answers` holds for it.
fn with_host<T>(office: &Office, answers: Value, ask: impl FnOnce() -> T) -> (T, Vec<Value>) {
    use std::sync::atomic::AtomicBool;
    let dir = office.path("dsh/agent-office/control");
    let stop = AtomicBool::new(false);
    let mut asked = Vec::new();
    let out = std::thread::scope(|s| {
        let host = s.spawn(|| {
            let mut asked: Vec<Value> = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !name.ends_with(".json") || name.ends_with(".result.json") {
                        continue;
                    }
                    let Ok(request) = std::fs::read(&path) else {
                        continue;
                    };
                    let request: Value = serde_json::from_slice(&request).unwrap();
                    let op = request["op"].as_str().unwrap();
                    let mut result = json!({"id":request["id"],"op":op,
                        "sessionId":request["sessionId"]});
                    for (key, value) in answers[op].as_object().unwrap() {
                        result[key] = value.clone();
                    }
                    let stem = name.strip_suffix(".json").unwrap();
                    let tmp = dir.join(format!("{stem}.host.tmp"));
                    std::fs::write(&tmp, result.to_string()).unwrap();
                    std::fs::remove_file(&path).unwrap();
                    std::fs::rename(&tmp, dir.join(format!("{stem}.result.json"))).unwrap();
                    asked.push(request);
                }
            }
            asked
        });
        let out = ask();
        stop.store(true, Ordering::Relaxed);
        asked = host.join().unwrap();
        out
    });
    (out, asked)
}

const DSH: &str = "session-dsh-1";

fn dsh(name: &str) -> Office {
    let office = Office::new(name);
    let mut row = office.task(DSH, 17, "写接口");
    row["host"] = "dsh".into();
    office.ledger(&[row]);
    let logs = office.path("dsh/agent-office/transcripts");
    std::fs::create_dir_all(&logs).unwrap();
    let mut said = human(0, "写接口");
    said.as_object_mut().unwrap().remove("origin");
    std::fs::write(logs.join(format!("{DSH}.jsonl")), format!("{said}\n")).unwrap();
    office
}

fn dsh_is(running: bool, more: Value) -> Value {
    let mut all = json!({"ok":true,"active":true,"running":running,"pendingInput":[],
        "queueRemaining":0,"activity":[]});
    for (key, value) in more.as_object().unwrap() {
        all[key] = value.clone();
    }
    all
}

/// Everything goes to the same DSH session, and "stopped" is only said when
/// the Host saw it. A background job it cannot see is not one that ended.
#[test]
fn a_dsh_session_is_told_stopped_and_finished_through_its_host() {
    let office = dsh("dsh");
    let idle = || dsh_is(false, json!({}));
    let sent = dsh_is(true, json!({"accepted":true}));
    let id = op_id();
    let args = ["say", "--task", "17", "--op-id", &id, "--", "继续"];
    let answers = json!({"state":idle(),"say":sent});
    let (line, asked) = with_host(&office, answers, || office.ask(&args));
    assert_eq!(
        (&line["ok"], &line["session_id"], &line["final"]["run"]),
        (&true.into(), &DSH.into(), &"running".into()),
        "{line}"
    );
    assert_eq!(line["final"]["verified_by"], "dsh-host");
    assert_eq!(line["sent"], true, "its Host took it: {line}");
    let ops: Vec<&Value> = asked.iter().map(|r| &r["op"]).collect();
    assert_eq!(ops, ["state", "say"]);
    assert_eq!(
        (&asked[1]["id"], &asked[1]["text"]),
        (&id.as_str().into(), &"继续".into())
    );
    assert_eq!(office.ask(&args)["replayed"], true, "with no Host to ask");

    let busy = || dsh_is(true, json!({}));
    let cut = |more: Value| {
        let mut all = dsh_is(false, json!({"interrupted":true}));
        for (key, value) in more.as_object().unwrap() {
            all[key] = value.clone();
        }
        all
    };
    for (cmd, activity, want) in [
        ("stop", json!([{"kind":"job","count":2}]), "后台任务 2 个"),
        ("stop", Value::Null, "不能确认"),
        ("stop", json!([{"kind":"schedule","count":1}]), ""),
        ("finish", Value::Null, "不能确认"),
    ] {
        let answers = json!({"state":busy(),"stop":cut(json!({"activity":activity}))});
        let (line, _) = with_host(&office, answers, || office.do_it(cmd));
        assert_eq!(
            (&line["ok"], &line["interrupted"], &line["final"]["run"]),
            (&true.into(), &true.into(), &"stopped".into()),
            "{line}"
        );
        let note = line["final"]["note"].as_str().unwrap_or("");
        assert!(
            note.contains(want) && note.is_empty() == want.is_empty(),
            "{note}"
        );
        assert_eq!(line["final"]["archived"], cmd == "finish");
    }
    let jobs = cut(json!({"activity":[{"kind":"job","count":1}]}));
    let answers = json!({"state":busy(),"stop":jobs});
    let (line, _) = with_host(&office, answers, || office.do_it("finish"));
    assert_eq!(code(&line), ("leftover", "check"), "{line}");
    let sent = cut(json!({"running":true,"accepted":true}));
    let answers = json!({"state":busy(),"redirect":sent});
    let (line, asked) = with_host(&office, answers, || office.do_it("redirect"));
    assert_eq!(
        (&line["ok"], &line["interrupted"], &asked[1]["text"]),
        (&true.into(), &true.into(), &"改一下".into()),
        "{line}"
    );
    assert_eq!(line["sent"], true, "{line}");
    // Nothing in DSH starts again by itself.
    let task = &office.ask(&["tasks", "--json", "--all"])["tasks"][0];
    assert_eq!(task["resumes_agents"], false);
}

/// A message waits while DSH is busy, but only if that is known before
/// anything has begun. Not being able to see background work is a wait too.
#[test]
fn a_dsh_message_is_queued_before_anything_begins() {
    let office = dsh("dsh-queue");
    let ask = |state: Value| {
        let answers = json!({"state":state});
        let args = ["say", "--task", "17", "--queue", "--", "继续"];
        let (line, asked) = with_host(&office, answers, || office.ask(&args));
        assert_eq!(asked.len(), 1, "asked for more than its state");
        line
    };
    for (state, want) in [
        (dsh_is(true, json!({})), "busy"),
        (
            dsh_is(false, json!({"pendingInput":["question"]})),
            "waiting",
        ),
        (dsh_is(false, json!({"queueRemaining":1})), "background"),
        (dsh_is(false, json!({"activity":null})), "background"),
        (
            dsh_is(false, json!({"activity":[{"kind":"job","count":1}]})),
            "background",
        ),
    ] {
        let line = ask(state);
        assert_eq!(line["blocked_by"], want, "{line}");
        let id = line["op_id"].as_str().unwrap();
        office.ask(&["cancel", "--task", "17", "--target", id]);
    }
    let line = ask(json!({"ok":false,"code":"unsupported","error":"旧版 DSH"}));
    assert_eq!(code(&line), ("unsupported", "never"), "{line}");

    let line = ask(dsh_is(true, json!({})));
    let id = line["op_id"].as_str().unwrap();
    let answers = json!({"state":dsh_is(false, json!({})),
        "say":dsh_is(true, json!({"accepted":true}))});
    let deliver = || office.ask(&["say", "--deliver", "--op-id", id]);
    let (line, _) = with_host(&office, answers, deliver);
    assert_eq!(
        (&line["ok"], &line["queued"]),
        (&true.into(), &false.into()),
        "{line}"
    );
    assert_eq!(line["sent"], true, "{line}");
}

/// A turn that was cut off is not a session that stopped: the next may have
/// begun. Only a code that allows it, and a Host that saw it, say so.
#[test]
fn a_dsh_failure_says_what_is_known_and_no_more() {
    let failed = |want: &str, more: Value| {
        let mut all = dsh_is(false, json!({"ok":false,"code":want,"error":"没成"}));
        for (key, value) in more.as_object().unwrap() {
            all[key] = value.clone();
        }
        all
    };
    let cut = json!({"interrupted":true});
    let on = json!({"interrupted":true,"running":true});
    // Each with whether its Host says that it did not call `prompt`.
    let unknown = |want: &str| want == "unknown";
    for (cmd, want, more, retry, run) in [
        ("finish", "stop_timeout", &cut, "check", "unknown"),
        ("finish", "stop_timeout", &on, "check", "running"),
        ("redirect", "stop_timeout", &on, "new_op", "running"),
        ("redirect", "unknown", &cut, "check", "unknown"),
        ("redirect", "raced", &on, "new_op", "running"),
        ("redirect", "leftover", &cut, "new_op", "stopped"),
        ("redirect", "wake_failed", &cut, "new_op", "stopped"),
        ("redirect", "unsupported", &cut, "never", "stopped"),
        ("redirect", "wake_failed", &json!({}), "new_op", "idle"),
        (
            "stop",
            "queue_pending",
            &json!({"running":true}),
            "new_op",
            "running",
        ),
    ] {
        let office = dsh("dsh-fail");
        let busy = dsh_is(true, json!({}));
        let queue = ["say", "--task", "17", "--queue", "--", "等一下"];
        let answers = json!({"state":busy});
        let (queued, _) = with_host(&office, answers, || office.ask(&queue));
        let op = if cmd == "finish" { "stop" } else { cmd };
        let mut answers = json!({"state":busy});
        answers[op] = failed(want, more.clone());
        let (line, _) = with_host(&office, answers, || office.do_it(cmd));
        assert_eq!(code(&line), (want, retry), "{line}");
        assert_eq!(line["final"]["run"], run, "{cmd}: {line}");
        let sent = if unknown(want) {
            Value::Null
        } else {
            false.into()
        };
        let sent = (cmd == "redirect").then_some(&sent);
        assert_eq!(line.get("sent"), sent, "{cmd}: {line}");
        assert_eq!(
            line.get("interrupted"),
            more.get("interrupted"),
            "{cmd}: {line}"
        );
        // Only a session that is really down takes its message with it.
        assert_eq!(line["queue_cancelled"] == true, run == "stopped", "{line}");
        let state = office.state(queued["op_id"].as_str().unwrap());
        assert_eq!(state == "done", run == "stopped");
        let task = &office.ask(&["tasks", "--json", "--all"])["tasks"][0];
        assert_eq!(task["archived"], false);
    }
    // A say it took, and then answered nothing about.
    for (want, sent) in [("unknown", Value::Null), ("busy", false.into())] {
        let office = dsh("dsh-say");
        let idle = dsh_is(false, json!({}));
        let answers = json!({"state":idle,"say":failed(want, json!({}))});
        let (line, asked) = with_host(&office, answers, || office.do_it("say"));
        assert_eq!((&line["code"], asked.len()), (&want.into(), 2), "{line}");
        assert_eq!(line.get("sent"), Some(&sent), "{line}");
    }
    let office = dsh("dsh-none");
    let line = office.do_it("say");
    assert_eq!((code(&line).0, &line["sent"]), ("host_down", &false.into()));
    let line = office.do_it("stop");
    assert_eq!(code(&line), ("host_down", "new_op"), "{line}");
    assert_eq!(office.ops(), [""; 0]);
}

/// The Host forgets a request after 30 days, and so does the journal. The
/// same id would then look new to both, and be carried out again.
#[test]
fn an_old_dsh_operation_is_never_asked_for_again() {
    let month = 31 * 24 * 60 * 60;
    let idle = dsh_is(false, json!({}));
    let answers = json!({"state":idle,"say":dsh_is(true, json!({"accepted":true})),
        "stop":dsh_is(false, json!({"interrupted":false})),
        "redirect":dsh_is(true, json!({"accepted":true,"interrupted":false}))});
    let ops = |office: &Office| office.path("state/ops.jsonl");
    for (cmd, text) in [
        ("say", &["--", "继续"][..]),
        ("stop", &[]),
        ("redirect", &["--", "改"]),
    ] {
        let office = dsh("dsh-old");
        let id = op_id();
        let args = [&[cmd, "--task", "17", "--op-id", &id][..], text].concat();
        let ask = || with_host(&office, answers.clone(), || office.ask(&args));
        let (line, asked) = ask();
        assert_eq!((&line["ok"], asked.len()), (&true.into(), 2), "{line}");
        // Everything that could answer for it has been cleared away.
        let control = office.path("dsh/agent-office/control");
        std::fs::remove_dir_all(&control).unwrap();
        let ended = office.read("state/ops.jsonl");
        std::fs::remove_file(ops(&office)).unwrap();
        for _ in 0..2 {
            let (line, asked) = ask();
            assert_eq!(code(&line), ("unknown", "check"), "{line}");
            let sent = (cmd != "stop").then_some(&Value::Null);
            assert_eq!(line.get("sent"), sent, "{line}");
            assert_eq!(asked, [json!(null); 0], "not even for its state");
        }
        // Begun and never ended: kept in the journal however old.
        let begun = ended.lines().next().unwrap();
        let mut begun: Value = serde_json::from_str(begun).unwrap();
        assert_eq!(begun["phase"], "begin");
        begun["at"] = (begun["at"].as_u64().unwrap() - month).into();
        std::fs::write(ops(&office), format!("{begun}\n")).unwrap();
        std::fs::remove_dir_all(office.path("state/dsh-used")).unwrap();
        let (line, asked) = ask();
        assert_eq!(code(&line), ("unknown", "check"), "{line}");
        assert_eq!(asked, [json!(null); 0]);
    }

    // Queued all that time, it was never sent. Its sender decides again.
    let office = dsh("dsh-old-queue");
    let queue = ["say", "--task", "17", "--queue", "--", "等一下"];
    let busy = json!({"state":dsh_is(true, json!({}))});
    let (line, _) = with_host(&office, busy, || office.ask(&queue));
    let id = line["op_id"].as_str().unwrap();
    let mut row = office.ops().remove(0);
    row["at"] = (row["at"].as_u64().unwrap() - month).into();
    std::fs::write(ops(&office), format!("{row}\n")).unwrap();
    let deliver = || office.ask(&["say", "--deliver", "--op-id", id]);
    let (line, asked) = with_host(&office, answers, deliver);
    assert_eq!(code(&line), ("stale", "new_op"), "{line}");
    assert_eq!(asked, [json!(null); 0]);
    assert_eq!(office.state(id), "done");
}
