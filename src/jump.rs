//! Back to where an agent runs: the Claude desktop app opens a session it
//! hosts from a `claude://code/continue?session=local_…` link. Which host id
//! a session has is only in CC's live registry (`sessions/<pid>.json`), which
//! pixtuoid reads for the pid alone.
//!
//! Any other session, in a terminal, is reached the way pixtuoid's
//! `focus` module does it (MIT, pixtuoid authors): from the CLI's pid up to the
//! first ancestor that is a GUI app, the terminal, which is brought to the
//! front. In iTerm2 and Terminal.app its tab is then picked by the session's
//! tty, over AppleScript; other terminals come forward as they were.
//!
//! A session inside tmux has no terminal above it: the tmux server is
//! daemonized, so the walk ends at launchd. Its pane is found among the
//! default server's panes instead, by the pane's shell being one of the
//! session's ancestors; tmux shows that pane, and the terminal raised is the
//! one a client attached to it runs in.
//!
//! A background session (`kind: bg` in the registry) runs under CC's daemon
//! with no terminal at all: the terminal already running `claude attach` on
//! it is raised, or a new terminal window is opened running that.

use std::path::Path;

use pixtuoid_core::source::claude_code::{live_cc_session_ids, registry_dir};
use pixtuoid_core::{AgentId, AgentSlot, SceneState};

/// The desktop app's list of sessions waiting on the user.
pub const NEEDS_INPUT: &str = "claude://code/needs-input";

/// The slot `open_agent` opens: a subagent's root session. Kept separate so
/// the next-waiting path can prove its selected child reaches this same root
/// without asking the OS to open anything.
pub(crate) fn root_agent(scene: &SceneState, id: AgentId) -> Result<&AgentSlot, String> {
    let mut slot = scene
        .agents
        .get(&id)
        .ok_or(crate::i18n::t("这个 agent 已经走了", "this agent has left"))?;
    // At most one step per agent, so a parent cycle cannot hang the window.
    for _ in 0..scene.agents.len() {
        match slot.parent_id.and_then(|p| scene.agents.get(&p)) {
            Some(parent) => slot = parent,
            None => break,
        }
    }
    Ok(slot)
}

/// Open the session `id` belongs to; a subagent opens its root's. `Ok` is the
/// footer's note on where it went, the error what to tell the user.
pub fn open_agent(scene: &SceneState, id: AgentId) -> Result<&'static str, String> {
    let slot = root_agent(scene, id)?;
    // The Session a dsh click left for its page, when there is one: the page
    // that takes it is the one showing the Session. `web` is a headless
    // `dsh web`: the browser is not an ancestor of that process.
    let mut asked = None;
    let mut web = false;
    let pid = match &*slot.source {
        crate::pipeline::CC_SOURCE => {
            let dir = crate::tasks::projects_root()
                .and_then(|root| registry_dir(&root))
                .ok_or(crate::i18n::t(
                    "找不到 ~/.claude/sessions",
                    "cannot find ~/.claude/sessions",
                ))?;
            let (pid, entry) = registry_entry(&dir, &slot.session_id)?;
            if let Some(url) = url_for(&entry).map_err(str::to_owned)? {
                return open_desktop(&url);
            }
            if entry["kind"] == "bg" {
                let job = bg_job(&entry).ok_or(crate::i18n::t(
                    "这是后台会话，但登记里没有可用的 jobId：用 claude agents 找到它再 claude attach",
                    "a background session with no usable jobId: find it with claude agents, then claude attach",
                ))?;
                return open_background(job);
            }
            pid
        }
        // Codex is read from its rollouts, so no hook carries its pid: the
        // process holding the rollout open is found at click time.
        crate::pipeline::CODEX_SOURCE => codex_pid(&slot.session_id).ok_or_else(gone)?,
        // dsh has no deep link to a Session. The page is left the id, and a
        // browser connected to this process is raised; with none, the
        // terminal above it, as before. Without the route, the click is that
        // raise alone.
        crate::dsh::SOURCE => {
            let pid = stamped_pid(slot, pixtuoid_core::source::pid_start_marker)?;
            asked = crate::dsh::request_jump(&slot.session_id, pid).ok();
            web = true;
            pid
        }
        // Cursor's hook stamps the CLI's pid on its events. A chat the app
        // runs is opened in its Agents window, which raising the app alone
        // would not pick.
        crate::pipeline::CURSOR_SOURCE => {
            let pid = stamped_pid(slot, pixtuoid_core::source::pid_start_marker)?;
            if exe_path(pid).is_some_and(|exe| crate::cursor::run_by_app(&exe)) {
                return open_url_checked(&crate::cursor::agent_link(&slot.session_id)).map(|()| {
                    crate::i18n::t("已在 Cursor 打开这个会话", "opened this chat in Cursor")
                });
            }
            pid
        }
        _ => stamped_pid(slot, pixtuoid_core::source::pid_start_marker)?,
    };
    if !cfg!(target_os = "macos") {
        return Err(crate::i18n::t(
            "只有 macOS 上能切到终端",
            "switching to a terminal works only on macOS",
        )
        .to_owned());
    }
    let (raised, via_browser) = if web {
        raise_dsh(
            &OsProcessTable,
            &OsTmux,
            pid,
            &tcp_endpoints(pid),
            activate_os,
            select_tab_os,
        )
    } else {
        (
            focus_terminal(&OsProcessTable, &OsTmux, pid, activate_os, select_tab_os),
            false,
        )
    };
    let Some(jump) = asked else {
        return raised;
    };
    // The page holds a request, so a file it took means the Session is in
    // view even when nothing was raised. One that nobody took leaves whatever
    // was raised in front, and the note does not claim more.
    let taken = jump.taken(TAKEN_FOR);
    match (raised, taken, via_browser) {
        (_, true, _) => Ok(crate::i18n::t(
            "已切到 DSH 的这个会话",
            "switched to this session in DSH",
        )),
        (Ok(_), false, true) => Ok(crate::i18n::t(
            "已切到浏览器里的 DSH，但没能定位会话",
            "raised the browser, but could not locate the session",
        )),
        (Ok(_), false, false) => Ok(crate::i18n::t(
            "已切到 DSH 窗口，但没能定位会话",
            "raised DSH, but could not locate the session",
        )),
        (Err(why), false, _) => Err(why),
    }
}

/// How long a click waits for the page that is holding a request for it. The
/// page is already waiting, so this only has to cover one look at the file
/// plus the browser being brought forward.
const TAKEN_FOR: std::time::Duration = std::time::Duration::from_millis(1500);

fn gone() -> &'static str {
    crate::i18n::t("这个会话的进程已经不在了", "this session's process is gone")
}

fn codex_pid(session_id: &str) -> Option<i32> {
    let source = crate::pipeline::CODEX_SOURCE;
    let probe = pixtuoid_core::source::registry::descriptor_for(source)?.focus_probe()?;
    (probe.paths)()
        .ok()?
        .iter()
        .find_map(|path| (probe.pid_for_session)(path, session_id))
}

/// The pid a hook stamped on `slot`, refused once that process is gone or its
/// pid was handed to another: the start marker read now must be the one read
/// when it was stamped, or the jump would raise some unrelated app.
fn stamped_pid(slot: &AgentSlot, marker: impl Fn(i32) -> Option<u64>) -> Result<i32, String> {
    if slot.exiting_at.is_some() {
        return Err(gone().to_owned());
    }
    let stamp = slot.pid.ok_or(crate::i18n::t(
        "这个会话还没报过进程号，等它下次调用工具再试",
        "this session has not reported its pid yet; try again after its next tool call",
    ))?;
    if stamp
        .started
        .is_some_and(|started| marker(stamp.pid) != Some(started))
    {
        return Err(gone().to_owned());
    }
    Ok(stamp.pid)
}

/// What the terminal walk reads, so the walk can be tested without processes.
pub trait ProcessTable {
    fn ppid(&self, pid: i32) -> Option<i32>;
    /// Whether `pid` is an app with a window of its own, a terminal.
    fn focusable(&self, pid: i32) -> bool;
    /// `pid`'s image name, without its directory.
    fn name(&self, pid: i32) -> Option<String>;
    /// The terminal `pid` reads from, as `/dev/ttys003`.
    fn tty(&self, pid: i32) -> Option<String>;
}

/// A tmux pane: its shell's pid, its id (`%3`), its session's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub pid: i32,
    pub id: String,
    pub session: String,
}

/// A terminal attached to tmux: its tmux client's pid, its tty, the session
/// it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub pid: i32,
    pub tty: String,
    pub session: String,
}

/// What the jump asks of tmux, so it can be tested without a server.
pub trait Tmux {
    /// Every pane of the default server; `None` with no server running.
    fn panes(&self) -> Option<Vec<Pane>>;
    fn clients(&self) -> Vec<Client>;
    /// Show `pane`, on the client at `tty` when given (switching it to the
    /// pane's session), else on the clients already showing its session.
    fn show(&self, pane: &str, tty: Option<&str>) -> bool;
}

/// `pid` itself or its nearest ancestor that is focusable. Stops at launchd and
/// on a cycle, so a racing process table cannot hang the window.
fn terminal_of(table: &impl ProcessTable, start: i32) -> Option<i32> {
    let mut seen = std::collections::HashSet::new();
    let mut pid = start;
    while pid > 1 && seen.insert(pid) {
        if table.focusable(pid) {
            return Some(pid);
        }
        pid = table.ppid(pid)?;
    }
    None
}

/// `start` and its ancestors up to launchd, bounded as [`terminal_of`] is.
fn ancestors(table: &impl ProcessTable, start: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut pid = start;
    while pid > 1 && !out.contains(&pid) {
        out.push(pid);
        match table.ppid(pid) {
            Some(p) => pid = p,
            None => break,
        }
    }
    out
}

/// Show `pid`'s tmux pane; the client it is shown on. A client already on
/// the pane's session is used as it is, so no one's view of another session
/// is pulled away; with none, the first client is switched over.
fn show_tmux_pane(table: &impl ProcessTable, tmux: &impl Tmux, pid: i32) -> Result<Client, String> {
    let not_in_tmux = crate::i18n::t("找不到它所在的终端", "cannot find the terminal it runs in");
    let up = ancestors(table, pid);
    let pane = tmux
        .panes()
        .ok_or(not_in_tmux)?
        .into_iter()
        .find(|p| up.contains(&p.pid))
        .ok_or(not_in_tmux)?;
    let clients = tmux.clients();
    let (client, tty) = match clients.iter().find(|c| c.session == pane.session) {
        Some(c) => (c, None),
        None => {
            let c = clients.first().ok_or(crate::i18n::t(
                "它在 tmux 里，但没有终端连着 tmux（先 tmux attach）",
                "it runs in tmux, but no terminal is attached to tmux (tmux attach first)",
            ))?;
            (c, Some(c.tty.as_str()))
        }
    };
    if !tmux.show(&pane.id, tty) {
        return Err(crate::i18n::t("tmux 没切过去", "tmux did not switch to it").to_owned());
    }
    Ok(client.clone())
}

/// Raise the terminal `pid` runs in, then its tab; inside tmux, its pane
/// first, and the terminal its client runs in. `Ok` is the footer's note.
fn focus_terminal(
    table: &impl ProcessTable,
    tmux: &impl Tmux,
    pid: i32,
    activate: impl FnOnce(i32) -> bool,
    select_tab: impl FnOnce(Terminal, String),
) -> Result<&'static str, String> {
    let (app, tty, note) = match terminal_of(table, pid) {
        Some(app) => (
            app,
            table.tty(pid),
            crate::i18n::t("已切到它所在的终端", "switched to its terminal"),
        ),
        None => {
            let client = show_tmux_pane(table, tmux, pid)?;
            let app = terminal_of(table, client.pid).ok_or(crate::i18n::t(
                "找不到连着 tmux 的那个终端",
                "cannot find the terminal attached to tmux",
            ))?;
            (
                app,
                Some(client.tty),
                crate::i18n::t("已切到它所在的 tmux 窗格", "switched to its tmux pane"),
            )
        }
    };
    if !activate(app) {
        return Err(crate::i18n::t(
            "macOS 没让终端切到前台",
            "macOS did not bring the terminal forward",
        )
        .to_owned());
    }
    if let (Some(term), Some(tty)) = (table.name(app).as_deref().and_then(Terminal::of), tty) {
        select_tab(term, tty);
    }
    Ok(note)
}

/// One end of a TCP socket, as `lsof -F pn` prints it. A listener has no
/// `remote_port`; an established connection has the port at the other end.
struct Endpoint {
    pid: i32,
    local_port: u16,
    remote_port: Option<u16>,
}

/// Raise the browser that has this `dsh web` open, and say so. With no such
/// browser, raise the terminal above `pid` the way every other session does.
/// The desktop app's own webview is not a browser here: it walks up to the
/// app, which is `pid` or one of its ancestors, and that app is the terminal
/// walk's target already.
fn raise_dsh(
    table: &impl ProcessTable,
    tmux: &impl Tmux,
    pid: i32,
    sockets: &[Endpoint],
    activate: impl FnOnce(i32) -> bool,
    select_tab: impl FnOnce(Terminal, String),
) -> (Result<&'static str, String>, bool) {
    if let Some(app) = browser_apps(table, pid, sockets).into_iter().next() {
        let raised = if activate(app) {
            Ok(crate::i18n::t(
                "已切到浏览器里的 DSH",
                "switched to DSH in the browser",
            ))
        } else {
            Err(crate::i18n::t(
                "macOS 没让浏览器切到前台",
                "macOS did not bring the browser forward",
            )
            .to_owned())
        };
        return (raised, true);
    }
    (
        focus_terminal(table, tmux, pid, activate, select_tab),
        false,
    )
}

/// Focusable apps with a connection to a port `server` is listening on,
/// excluding `server` itself and its ancestors. Order follows `sockets`.
fn browser_apps(table: &impl ProcessTable, server: i32, sockets: &[Endpoint]) -> Vec<i32> {
    let mut ports: Vec<u16> = sockets
        .iter()
        .filter(|e| e.pid == server && e.remote_port.is_none())
        .map(|e| e.local_port)
        .collect();
    ports.sort_unstable();
    ports.dedup();
    if ports.is_empty() {
        return Vec::new();
    }
    let line = ancestors(table, server);
    let mut apps = Vec::new();
    for ep in sockets {
        let Some(remote) = ep.remote_port else {
            continue;
        };
        if ep.pid == server || !ports.contains(&remote) {
            continue;
        }
        let Some(app) = terminal_of(table, ep.pid) else {
            continue;
        };
        if line.contains(&app) || apps.contains(&app) {
            continue;
        }
        apps.push(app);
    }
    apps
}

/// `lsof -F pn` for listeners of `server` and for who has connected to them.
fn tcp_endpoints(server: i32) -> Vec<Endpoint> {
    if server <= 1 {
        return Vec::new();
    }
    let pid = server.to_string();
    let mut out = Vec::new();
    if let Some(text) = lsof(&["-nP", "-Fpn", "-a", "-p", &pid, "-iTCP", "-sTCP:LISTEN"]) {
        out.extend(
            parse_lsof_endpoints(&text)
                .into_iter()
                .filter(|e| e.pid == server && e.remote_port.is_none()),
        );
    }
    let mut ports: Vec<u16> = out.iter().map(|e| e.local_port).collect();
    ports.sort_unstable();
    ports.dedup();
    for port in ports {
        // `-iTCP:port` as one argument is not a selection on this lsof; the
        // address has to be the next argument. `-sTCP:ESTABLISHED` drops the
        // listener, which is already recorded above.
        let spec = format!("TCP:{port}");
        if let Some(text) = lsof(&["-nP", "-Fpn", "-i", &spec, "-sTCP:ESTABLISHED"]) {
            out.extend(parse_lsof_endpoints(&text));
        }
    }
    out
}

fn lsof(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("lsof")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Field output: a `p` line sets the current pid, an `n` line is one socket.
/// A name before any pid, or a name with no port, is not a socket.
fn parse_lsof_endpoints(out: &str) -> Vec<Endpoint> {
    let mut pid = None;
    let mut endpoints = Vec::new();
    for line in out.lines() {
        let mut chars = line.chars();
        let Some(kind) = chars.next() else { continue };
        let rest = chars.as_str();
        match kind {
            'p' => pid = rest.parse().ok(),
            'n' => {
                let Some(pid) = pid else { continue };
                if let Some(endpoint) = endpoint(pid, rest) {
                    endpoints.push(endpoint);
                }
            }
            _ => {}
        }
    }
    endpoints
}

fn endpoint(pid: i32, name: &str) -> Option<Endpoint> {
    let (local, remote) = match name.split_once("->") {
        Some((local, remote)) => (local, Some(remote)),
        None => (name, None),
    };
    Some(Endpoint {
        pid,
        local_port: port_of(local)?,
        remote_port: remote.and_then(port_of),
    })
}

fn port_of(addr: &str) -> Option<u16> {
    addr.rsplit_once(':')?.1.parse().ok()
}

/// A terminal whose tabs can be picked by tty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    ITerm,
    Apple,
}

impl Terminal {
    /// By the app's image name, as `ps` gives it.
    fn of(name: &str) -> Option<Self> {
        match name {
            "iTerm2" => Some(Self::ITerm),
            "Terminal" => Some(Self::Apple),
            _ => None,
        }
    }

    /// The AppleScript that brings the tab reading `item 1 of argv` forward.
    fn script(self) -> &'static str {
        match self {
            Self::ITerm => {
                r#"on run argv
  tell application "iTerm2"
    repeat with w in windows
      repeat with t in tabs of w
        repeat with s in sessions of t
          if tty of s is (item 1 of argv) then
            select w
            select t
            select s
            return
          end if
        end repeat
      end repeat
    end repeat
  end tell
end run"#
            }
            Self::Apple => {
                r#"on run argv
  tell application "Terminal"
    repeat with w in windows
      repeat with t in tabs of w
        if tty of t is (item 1 of argv) then
          set selected of t to true
          set index of w to 1
          return
        end if
      end repeat
    end repeat
  end tell
end run"#
            }
        }
    }
}

/// Pick the tab on `tty` in `term`. An Apple Event, so macOS asks once
/// whether agent-office may control the terminal; refused, the terminal is
/// still in front, on whatever tab it was. Off the window's thread, as the
/// ask blocks until answered.
fn select_tab_os(term: Terminal, tty: String) {
    std::thread::spawn(move || {
        let _ = std::process::Command::new("osascript")
            .args(["-e", term.script(), &tty])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

/// `ps`'s tty column as a device path; `None` for a process with none (`??`).
fn parse_tty(col: &str) -> Option<String> {
    let col = col.trim();
    let name = col.strip_prefix("/dev/").unwrap_or(col);
    (name.starts_with("tty") && name.len() > 3).then(|| format!("/dev/{name}"))
}

/// `tmux list-panes -a -F '#{pane_pid}\t#{pane_id}\t#{session_name}'`.
fn parse_panes(out: &str) -> Vec<Pane> {
    out.lines()
        .filter_map(|l| {
            let mut f = l.splitn(3, '\t');
            Some(Pane {
                pid: f.next()?.parse().ok()?,
                id: f.next()?.to_owned(),
                session: f.next()?.to_owned(),
            })
        })
        .collect()
}

/// `tmux list-clients -F '#{client_pid}\t#{client_tty}\t#{client_session}'`.
fn parse_clients(out: &str) -> Vec<Client> {
    out.lines()
        .filter_map(|l| {
            let mut f = l.splitn(3, '\t');
            Some(Client {
                pid: f.next()?.parse().ok()?,
                tty: f.next()?.to_owned(),
                session: f.next()?.to_owned(),
            })
        })
        .collect()
}

struct OsTmux;

impl OsTmux {
    /// tmux's output for `args`, `None` when it fails. An app started from
    /// the Dock has no Homebrew on its PATH, so Homebrew's places are tried
    /// after the PATH's.
    fn run(args: &[&str]) -> Option<String> {
        ["tmux", "/opt/homebrew/bin/tmux", "/usr/local/bin/tmux"]
            .iter()
            .find_map(|bin| {
                std::process::Command::new(bin)
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()
            })
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Tmux for OsTmux {
    fn panes(&self) -> Option<Vec<Pane>> {
        Self::run(&[
            "list-panes",
            "-a",
            "-F",
            "#{pane_pid}\t#{pane_id}\t#{session_name}",
        ])
        .map(|out| parse_panes(&out))
    }

    fn clients(&self) -> Vec<Client> {
        Self::run(&[
            "list-clients",
            "-F",
            "#{client_pid}\t#{client_tty}\t#{client_session}",
        ])
        .map(|out| parse_clients(&out))
        .unwrap_or_default()
    }

    fn show(&self, pane: &str, tty: Option<&str>) -> bool {
        if let Some(tty) = tty
            && Self::run(&["switch-client", "-c", tty, "-t", pane]).is_none()
        {
            return false;
        }
        Self::run(&["select-window", "-t", pane]).is_some()
            && Self::run(&["select-pane", "-t", pane]).is_some()
    }
}

/// `pid`'s parent and image name, from `ps`: it reads any pid, including the
/// setuid-root `login` a Terminal.app chain runs through, where the same-user
/// `proc_pidinfo` stops one hop short. The name has no directory and no
/// login shell's leading `-`.
pub fn ps_row(pid: i32) -> Option<(i32, String)> {
    let out = std::process::Command::new("ps")
        .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_ps_row(&String::from_utf8_lossy(&out.stdout))
}

/// `pid`'s executable as `ps` reports it, directory included.
fn exe_path(pid: i32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let exe = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!exe.is_empty()).then_some(exe)
}

fn parse_ps_row(line: &str) -> Option<(i32, String)> {
    let (ppid, comm) = line.trim().split_once(char::is_whitespace)?;
    let comm = comm.trim();
    let name = comm.rsplit('/').next().unwrap_or(comm);
    Some((ppid.parse().ok()?, name.trim_start_matches('-').to_owned()))
}

struct OsProcessTable;

impl ProcessTable for OsProcessTable {
    fn ppid(&self, pid: i32) -> Option<i32> {
        ps_row(pid).map(|(ppid, _)| ppid)
    }

    #[cfg(target_os = "macos")]
    fn focusable(&self, pid: i32) -> bool {
        use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
        // A regular activation policy is a Dock app, the terminal; a shell or
        // daemon has no NSRunningApplication or is not regular.
        // SAFETY: plain Cocoa class-method calls on a plain pid.
        unsafe {
            NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                .is_some_and(|app| app.activationPolicy() == NSApplicationActivationPolicy::Regular)
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn focusable(&self, _pid: i32) -> bool {
        false
    }

    fn name(&self, pid: i32) -> Option<String> {
        ps_row(pid).map(|(_, name)| name)
    }

    fn tty(&self, pid: i32) -> Option<String> {
        let out = std::process::Command::new("ps")
            .args(["-o", "tty=", "-p", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        parse_tty(&String::from_utf8_lossy(&out.stdout))
    }
}

/// Bring the app `pid` to the front; whether macOS took the request. Plain
/// Cocoa, not an Apple Event, so no permission prompt.
#[cfg(target_os = "macos")]
fn activate_os(pid: i32) -> bool {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    // SAFETY: as in `focusable`.
    unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .map(|app| {
                #[expect(
                    deprecated,
                    reason = "still honored; the option-less activate() is dropped while the user is busy in another app"
                )]
                app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps)
            })
            .unwrap_or(false)
    }
}

#[cfg(not(target_os = "macos"))]
fn activate_os(_pid: i32) -> bool {
    false
}

/// Open a desktop link only after `open` says something took it. Both desktop
/// jumps use this: spawning `open` alone also succeeds when no app claims the
/// scheme, which used to put a false success note in the footer.
pub fn open_desktop(url: &str) -> Result<&'static str, String> {
    open_desktop_with(url, open_url_checked)
}

/// The injectable seam keeps both callers' result mapping testable without
/// opening a real app.
fn open_desktop_with(
    url: &str,
    open: impl FnOnce(&str) -> Result<(), String>,
) -> Result<&'static str, String> {
    open(url).map(|()| crate::i18n::t("已在 Claude 打开", "opened in Claude"))
}

/// Wait for `open` to say whether anything took the link: a jump must not
/// report a session opened when no app claims `claude://`. The wait is bounded.
pub fn open_url_checked(url: &str) -> Result<(), String> {
    // Its output is dropped: stderr repeats the link, the whole prompt in it.
    let child = std::process::Command::new("open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    opened(child.and_then(|c| exit_within(c, OPEN_WAIT)))
}

/// Long enough for `open` to fail on a link no app claims (it does so at
/// once); a cold-starting app can hold it far longer.
const OPEN_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// How `child` exited, or `None` if it is still running after `limit`; then
/// it is reaped off this thread so it does not become a zombie.
pub(crate) fn exit_within(
    mut child: std::process::Child,
    limit: std::time::Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= limit {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// An `open` still running has found an app and is waiting on it to launch:
/// the link has been taken, and the frame should not stall until it starts.
fn opened(status: std::io::Result<Option<std::process::ExitStatus>>) -> Result<(), String> {
    let status = status.map_err(|e| crate::tr!("open 失败：{e}", "open failed: {e}"))?;
    match status {
        None => Ok(()),
        Some(s) if s.success() => Ok(()),
        Some(s) => Err(crate::tr!(
            "打不开 Claude 桌面 app（open {}）：装好它，或用 agent-office dispatch --terminal 在终端开",
            "could not open the Claude desktop app (open {}): install it, or use agent-office dispatch --terminal",
            s
        )),
    }
}

/// The live pid of CC session `session_id` and its registry entry.
fn registry_entry(dir: &Path, session_id: &str) -> Result<(i32, serde_json::Value), String> {
    let live = live_cc_session_ids(dir).ok_or(crate::i18n::t(
        "读不了 ~/.claude/sessions",
        "cannot read ~/.claude/sessions",
    ))?;
    let pid = *live.pid_of.get(session_id).ok_or_else(gone)?;
    let bytes = std::fs::read(dir.join(format!("{pid}.json"))).map_err(|e| {
        crate::tr!(
            "读不了会话登记：{e}",
            "cannot read the session registry: {e}"
        )
    })?;
    let entry = serde_json::from_slice(&bytes).map_err(|_| {
        crate::i18n::t("会话登记不是 JSON", "the session registry is not JSON").to_owned()
    })?;

    Ok((pid, entry))
}

/// The link that opens the registry entry `entry`'s session, `None` for a
/// session not hosted by the desktop app.
fn url_for(entry: &serde_json::Value) -> Result<Option<String>, &'static str> {
    let field = |k: &str| entry.get(k).and_then(|v| v.as_str());
    if field("entrypoint") != Some("claude-desktop") {
        return Ok(None);
    }
    let host = field("hostSessionId").ok_or(crate::i18n::t(
        "桌面会话没有 hostSessionId",
        "the desktop session has no hostSessionId",
    ))?;
    // The app drops a link whose id is not `^local_[A-Za-z0-9-]{1,64}$`; a
    // bad one is caught here so the user is told, not ignored.
    let tail = host.strip_prefix("local_").unwrap_or_default();
    if tail.is_empty()
        || tail.len() > 64
        || !tail.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(crate::i18n::t(
            "hostSessionId 格式认不出",
            "unrecognized hostSessionId format",
        ));
    }
    Ok(Some(format!("claude://code/continue?session={host}")))
}

/// The id `claude attach` takes, from a background session's registry entry.
fn bg_job(entry: &serde_json::Value) -> Option<&str> {
    // The id goes into a shell script; anything but a plain id is refused.
    entry
        .get("jobId")
        .and_then(|v| v.as_str())
        .filter(|j| !j.is_empty() && j.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The pids running `claude attach <job>`, from `ps -Ao pid=,ppid=,args=`.
/// Those an agent-office process started are left out: the reply path
/// attaches with no window, and the terminal above it is not showing the
/// session. `ours` says whether a parent pid is such a process.
fn attach_pids(ps: &str, job: &str, ours: impl Fn(i32) -> bool) -> Vec<i32> {
    ps.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let pid: i32 = f.next()?.parse().ok()?;
            let ppid: i32 = f.next()?.parse().ok()?;
            let args: Vec<&str> = f.collect();
            let attached = args.windows(2).any(|w| w == ["attach", job]);
            (attached && !ours(ppid)).then_some(pid)
        })
        .collect()
}

/// The script a new terminal window runs to attach to `job`.
fn attach_script(bin: &Path, job: &str) -> String {
    let bin = bin.to_string_lossy().replace('\'', "'\\''");
    format!("#!/bin/sh\nexec '{bin}' attach {job}\n")
}

/// Show background session `job`: the terminal already attached to it when
/// there is one, else a new terminal window running `claude attach`.
fn open_background(job: &str) -> Result<&'static str, String> {
    if !cfg!(target_os = "macos") {
        return Err(crate::tr!(
            "这是后台会话，没有终端窗口：在终端运行 claude attach {job}",
            "a background session has no terminal window: run claude attach {job}"
        ));
    }
    let ps = std::process::Command::new("ps")
        .args(["-Ao", "pid=,ppid=,args="])
        .stderr(std::process::Stdio::null())
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let me = OsProcessTable.name(std::process::id() as i32);
    let ours = |ppid| me.is_some() && OsProcessTable.name(ppid) == me;
    for pid in attach_pids(&ps, job, ours) {
        if focus_terminal(&OsProcessTable, &OsTmux, pid, activate_os, select_tab_os).is_ok() {
            return Ok(crate::i18n::t(
                "已切到连着这个后台会话的终端",
                "switched to the terminal attached to this background session",
            ));
        }
    }
    let by_hand = |why: String| {
        crate::tr!(
            "{why}：在终端运行 claude attach {job}",
            "{why}: run claude attach {job} in a terminal"
        )
    };
    let bin = crate::roles::claude_bin().ok_or_else(|| {
        by_hand(crate::i18n::t("找不到 claude 命令", "claude not found").to_owned())
    })?;
    // A `.command` file opens in the user's terminal without an Apple Event.
    let script = std::env::temp_dir().join(format!("agent-office-attach-{job}.command"));
    let written = (|| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(&script, attach_script(&bin, job))?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
    })();
    written.map_err(|e| {
        by_hand(crate::tr!(
            "写不了启动脚本（{e}）",
            "cannot write the launcher ({e})"
        ))
    })?;
    let child = std::process::Command::new("open")
        .arg(&script)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child.and_then(|c| exit_within(c, OPEN_WAIT)) {
        Ok(None) => {}
        Ok(Some(s)) if s.success() => {}
        _ => {
            return Err(by_hand(
                crate::i18n::t("开不了终端窗口", "could not open a terminal window").to_owned(),
            ));
        }
    }
    Ok(crate::i18n::t(
        "已开新终端窗口接上这个后台会话",
        "attached to this background session in a new terminal window",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    /// Without the desktop app nothing claims `claude://` and `open` exits
    /// 1: a dispatch that called that success would say a session is
    /// waiting when none is. The error must point to `--terminal` and must
    /// not echo the link, which carries the whole prompt.
    #[cfg(unix)]
    #[test]
    fn a_link_nothing_opens_is_an_error_naming_the_way_round() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| Ok(Some(std::process::ExitStatus::from_raw(code << 8)));
        assert_eq!(opened(exit(0)), Ok(()));
        let err = opened(exit(1)).unwrap_err();
        assert!(err.contains("--terminal"), "{err}");
        let missing = Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(opened(missing).is_err());
        // The real `open` on a scheme no app claims.
        #[cfg(target_os = "macos")]
        assert!(open_url_checked("agentofficenosuch://x").is_err());
    }

    /// Both desktop jump paths share this mapping. A refused URL must reach
    /// the footer as an error, never as the old spawn-only false success.
    #[test]
    fn a_desktop_jump_reports_the_checked_open_result() {
        let mut asked = None;
        let failed = open_desktop_with("claude://code/needs-input", |url| {
            asked = Some(url.to_owned());
            Err("no application claims claude://".into())
        });
        assert_eq!(asked.as_deref(), Some("claude://code/needs-input"));
        assert!(failed.is_err_and(|e| e.contains("no application")));

        let opened = open_desktop_with("claude://code/continue?session=local_demo", |_| Ok(()));
        assert!(opened.is_ok());
    }

    /// `open` waits while a cold app starts: the window must not freeze
    /// that long, and an `open` still running has taken the link, so it is
    /// not reported as a failure. One that exits at once is still heard.
    #[cfg(unix)]
    #[test]
    fn a_slow_open_does_not_hold_the_caller() {
        use std::time::{Duration, Instant};
        let sh = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .spawn()
                .unwrap()
        };
        let start = Instant::now();
        let slow = exit_within(sh("sleep 5"), Duration::from_millis(200)).unwrap();
        assert!(slow.is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(opened(Ok(slow)), Ok(()));
        let failed = exit_within(sh("exit 1"), Duration::from_secs(3)).unwrap();
        assert!(opened(Ok(failed)).is_err());
    }

    #[test]
    fn a_desktop_session_opens_by_its_host_id() {
        let e = json!({"entrypoint": "claude-desktop", "hostSessionId": "local_demo"});
        assert_eq!(
            url_for(&e).unwrap().as_deref(),
            Some("claude://code/continue?session=local_demo")
        );
    }

    /// A terminal session has no link to open; it goes on to its terminal
    /// instead of failing.
    #[test]
    fn a_terminal_session_has_no_link_and_goes_to_its_terminal() {
        let e = json!({"entrypoint": "cli", "hostSessionId": "local_x"});
        assert_eq!(url_for(&e), Ok(None));
    }

    /// The app would silently drop these; the user must hear about it.
    #[test]
    fn an_id_the_app_would_reject_is_refused_here() {
        for host in ["local_", "session_abc", "local_a b", "local_a&x=1"] {
            let e = json!({"entrypoint": "claude-desktop", "hostSessionId": host});
            assert!(url_for(&e).is_err(), "{host}");
        }
    }

    /// A background session runs under CC's daemon: no terminal is above it,
    /// so it must be reached by `claude attach`, not the terminal walk, which
    /// used to end in "cannot find the terminal it runs in".
    #[test]
    fn a_background_session_is_reached_by_attach() {
        let e = json!({"entrypoint": "cli", "kind": "bg", "jobId": "18d1db11"});
        assert_eq!(bg_job(&e), Some("18d1db11"));
        assert_eq!(bg_job(&json!({"kind": "bg"})), None);
        // The id is written into a shell script.
        for job in ["", "a b", "x;rm -rf ~", "$(id)"] {
            let e = json!({"kind": "bg", "jobId": job});
            assert_eq!(bg_job(&e), None, "{job}");
        }
    }

    /// A second window per click would pile up: a terminal already attached
    /// is the one to raise. The office's own windowless attach (the reply
    /// path) and other jobs' attaches are not that terminal.
    #[test]
    fn only_a_users_attach_to_this_job_counts_as_attached() {
        let ps = "  501   400 claude attach 18d1db11\n\
                  502    77 /Users/u/.local/bin/claude attach 18d1db11\n\
                  503   400 claude attach ffffffff\n\
                  504   400 claude --name attach\n";
        assert_eq!(attach_pids(ps, "18d1db11", |ppid| ppid == 77), vec![501]);
    }

    /// A path with a quote must not end the quoting and run as shell.
    #[test]
    fn the_attach_script_quotes_the_binary_path() {
        let script = attach_script(Path::new("/a b/it's/claude"), "18d1db11");
        assert_eq!(
            script,
            "#!/bin/sh\nexec '/a b/it'\\''s/claude' attach 18d1db11\n"
        );
    }

    struct Table {
        parents: HashMap<i32, i32>,
        apps: Vec<i32>,
        names: HashMap<i32, &'static str>,
        ttys: HashMap<i32, &'static str>,
    }

    impl Table {
        fn new(parents: &[(i32, i32)], apps: &[i32]) -> Self {
            Self {
                parents: parents.iter().copied().collect(),
                apps: apps.to_vec(),
                names: HashMap::new(),
                ttys: HashMap::new(),
            }
        }
    }

    impl ProcessTable for Table {
        fn ppid(&self, pid: i32) -> Option<i32> {
            self.parents.get(&pid).copied()
        }
        fn focusable(&self, pid: i32) -> bool {
            self.apps.contains(&pid)
        }
        fn name(&self, pid: i32) -> Option<String> {
            self.names.get(&pid).map(|n| (*n).to_owned())
        }
        fn tty(&self, pid: i32) -> Option<String> {
            self.ttys.get(&pid).map(|t| (*t).to_owned())
        }
    }

    /// A tmux server, recording what it was asked to show.
    #[derive(Default)]
    struct FakeTmux {
        panes: Option<Vec<Pane>>,
        clients: Vec<Client>,
        shown: std::cell::RefCell<Vec<(String, Option<String>)>>,
    }

    impl Tmux for FakeTmux {
        fn panes(&self) -> Option<Vec<Pane>> {
            self.panes.clone()
        }
        fn clients(&self) -> Vec<Client> {
            self.clients.clone()
        }
        fn show(&self, pane: &str, tty: Option<&str>) -> bool {
            self.shown
                .borrow_mut()
                .push((pane.to_owned(), tty.map(str::to_owned)));
            true
        }
    }

    fn pane(pid: i32, id: &str, session: &str) -> Pane {
        Pane {
            pid,
            id: id.into(),
            session: session.into(),
        }
    }

    fn client(pid: i32, tty: &str, session: &str) -> Client {
        Client {
            pid,
            tty: tty.into(),
            session: session.into(),
        }
    }

    /// What one jump did: its note, the app raised and the tab picked.
    type Jumped = (
        Result<&'static str, String>,
        Option<i32>,
        Option<(Terminal, String)>,
    );

    fn jump(t: &Table, tmux: &FakeTmux, pid: i32) -> Jumped {
        let mut raised = None;
        let mut tab = None;
        let done = focus_terminal(
            t,
            tmux,
            pid,
            |p| {
                raised = Some(p);
                true
            },
            |term, tty| tab = Some((term, tty)),
        );
        (done, raised, tab)
    }

    /// claude(300) → zsh(200) → login(150) → iTerm2(100) → launchd(1): the
    /// terminal is raised, not the shell or launchd.
    #[test]
    fn a_terminal_session_raises_the_app_it_runs_in() {
        let t = Table::new(&[(300, 200), (200, 150), (150, 100), (100, 1)], &[100]);
        let (done, raised, tab) = jump(&t, &FakeTmux::default(), 300);
        assert!(done.is_ok());
        assert_eq!(raised, Some(100));
        assert_eq!(tab, None, "a terminal not known to take a tab pick");
    }

    /// With several tabs open, raising the app alone lands on whichever tab
    /// was last used; in iTerm2 and Terminal.app the session's own is picked
    /// by its tty.
    #[test]
    fn in_iterm_the_sessions_own_tab_is_picked_by_its_tty() {
        let mut t = Table::new(&[(300, 200), (200, 100), (100, 1)], &[100]);
        t.names.insert(100, "iTerm2");
        t.ttys.insert(300, "/dev/ttys004");
        let (_, _, tab) = jump(&t, &FakeTmux::default(), 300);
        assert_eq!(tab, Some((Terminal::ITerm, "/dev/ttys004".to_owned())));
        t.names.insert(100, "Terminal");
        let (_, _, tab) = jump(&t, &FakeTmux::default(), 300);
        assert_eq!(tab, Some((Terminal::Apple, "/dev/ttys004".to_owned())));
    }

    /// Under tmux the session's chain ends at launchd, under the tmux server.
    /// Its pane is the one whose shell is among its ancestors; tmux shows it,
    /// and the terminal raised is the attached client's, on the client's tab.
    #[test]
    fn a_session_in_tmux_shows_its_pane_and_raises_the_clients_terminal() {
        // claude(300) → zsh(250, pane %7) → tmux server(240) → launchd;
        // tmux client(520) → zsh(510) → iTerm2(100).
        let mut t = Table::new(
            &[
                (300, 250),
                (250, 240),
                (240, 1),
                (520, 510),
                (510, 100),
                (100, 1),
            ],
            &[100],
        );
        t.names.insert(100, "iTerm2");
        let tmux = FakeTmux {
            panes: Some(vec![pane(260, "%6", "work"), pane(250, "%7", "work")]),
            clients: vec![client(520, "/dev/ttys009", "work")],
            ..FakeTmux::default()
        };
        let (done, raised, tab) = jump(&t, &tmux, 300);
        assert_eq!(done, Ok("已切到它所在的 tmux 窗格"));
        assert_eq!(*tmux.shown.borrow(), [("%7".to_owned(), None)]);
        assert_eq!(raised, Some(100));
        assert_eq!(tab, Some((Terminal::ITerm, "/dev/ttys009".to_owned())));
    }

    /// No client shows the pane's session: one is switched to it, rather
    /// than tmux showing a pane nobody can see.
    #[test]
    fn with_no_client_on_its_session_a_client_is_switched_over() {
        let t = Table::new(
            &[(300, 250), (250, 240), (240, 1), (520, 100), (100, 1)],
            &[100],
        );
        let tmux = FakeTmux {
            panes: Some(vec![pane(250, "%7", "side")]),
            clients: vec![client(520, "/dev/ttys009", "main")],
            ..FakeTmux::default()
        };
        assert!(jump(&t, &tmux, 300).0.is_ok());
        assert_eq!(
            *tmux.shown.borrow(),
            [("%7".to_owned(), Some("/dev/ttys009".to_owned()))]
        );
    }

    /// A detached tmux has no terminal to raise: the user is told to attach,
    /// and nothing is raised.
    #[test]
    fn a_detached_tmux_session_says_to_attach() {
        let t = Table::new(&[(300, 250), (250, 240), (240, 1)], &[]);
        let tmux = FakeTmux {
            panes: Some(vec![pane(250, "%7", "work")]),
            ..FakeTmux::default()
        };
        let (done, raised, _) = jump(&t, &tmux, 300);
        assert!(done.unwrap_err().contains("attach"));
        assert_eq!(raised, None);
    }

    /// Neither under a terminal nor in a tmux pane (another multiplexer, a
    /// tmux on its own socket): the user is told, and nothing is raised.
    #[test]
    fn a_session_with_no_terminal_above_it_raises_nothing() {
        let t = Table::new(&[(300, 200), (200, 1)], &[]);
        let tmux = FakeTmux {
            panes: Some(vec![pane(999, "%1", "other")]),
            ..FakeTmux::default()
        };
        let (done, raised, _) = jump(&t, &tmux, 300);
        assert!(done.is_err());
        assert_eq!(raised, None);
        assert!(tmux.shown.borrow().is_empty(), "no stranger's pane shown");
        assert!(jump(&t, &FakeTmux::default(), 300).0.is_err(), "no server");
    }

    /// tmux's own output, as the format strings ask for it; a session name
    /// may hold spaces.
    #[test]
    fn tmux_listings_are_read_by_their_tab_separated_fields() {
        assert_eq!(
            parse_panes("250\t%7\tmy work\nbad line\n"),
            [pane(250, "%7", "my work")]
        );
        assert_eq!(
            parse_clients("520\t/dev/ttys009\tmain\n"),
            [client(520, "/dev/ttys009", "main")]
        );
    }

    #[test]
    fn a_ps_tty_is_a_device_path_and_none_has_no_tab() {
        assert_eq!(parse_tty(" ttys003\n").as_deref(), Some("/dev/ttys003"));
        assert_eq!(parse_tty("??"), None);
        assert_eq!(parse_tty(""), None);
    }

    /// A racing table that loops must not hang the window's thread.
    #[test]
    fn a_parent_cycle_ends_the_walk() {
        let t = Table::new(&[(300, 200), (200, 300)], &[]);
        assert_eq!(terminal_of(&t, 300), None);
        assert_eq!(ancestors(&t, 300), [300, 200]);
    }

    #[test]
    fn macos_refusing_the_raise_is_reported() {
        let t = Table::new(&[], &[300]);
        let done = focus_terminal(
            &t,
            &FakeTmux::default(),
            300,
            |_| false,
            |_, _| panic!("no tab picked behind a refused raise"),
        );
        assert!(done.is_err());
    }

    fn slot_with(pid: Option<pixtuoid_core::source::PidIdentity>) -> AgentSlot {
        let mut scene = SceneState::uniform(8);
        let id = AgentId::from_parts(crate::pipeline::CURSOR_SOURCE, "s");
        pixtuoid_core::Reducer::new().apply(
            &mut scene,
            pixtuoid_core::AgentEvent::SessionStart {
                agent_id: id,
                source: crate::pipeline::CURSOR_SOURCE.into(),
                session_id: "s".into(),
                cwd: "/repo".into(),
                parent_id: None,
            },
            std::time::SystemTime::UNIX_EPOCH,
            pixtuoid_core::Transport::Hook,
        );
        let mut slot = scene.agents.remove(&id).unwrap();
        slot.pid = pid;
        slot
    }

    /// A pid handed to another process since it was stamped would raise an
    /// unrelated app; only the same process, by its start marker, is jumped to.
    #[test]
    fn a_stamped_pid_is_used_only_while_it_is_the_same_process() {
        let stamp = |started| Some(pixtuoid_core::source::PidIdentity::new(4242, started));
        let slot = slot_with(stamp(Some(7)));
        assert_eq!(stamped_pid(&slot, |_| Some(7)), Ok(4242));
        assert!(stamped_pid(&slot, |_| Some(8)).is_err(), "recycled");
        assert!(stamped_pid(&slot, |_| None).is_err(), "gone");
        assert!(
            stamped_pid(&slot_with(None), |_| Some(7)).is_err(),
            "never stamped"
        );
    }

    fn end(pid: i32, local: u16, remote: Option<u16>) -> Endpoint {
        Endpoint {
            pid,
            local_port: local,
            remote_port: remote,
        }
    }

    /// `dsh web` is a headless process whose parent is a terminal. The page
    /// lives in the browser that connected to it, and that is what a click
    /// has to bring forward — raising the terminal leaves the page behind.
    #[test]
    fn a_browser_on_dsh_web_is_raised_instead_of_its_terminal() {
        // node(400) → zsh(300) → Terminal(100). Chrome helper(900) → Chrome(800).
        let t = Table::new(
            &[(400, 300), (300, 100), (100, 1), (900, 800), (800, 1)],
            &[100, 800],
        );
        let sockets = vec![
            end(400, 8787, None),
            end(900, 50_000, Some(8787)),
            // The server's own accepted socket points at the client's port,
            // not at the port it listens on.
            end(400, 8787, Some(50_000)),
        ];
        let mut raised = None;
        let (done, via_browser) = raise_dsh(
            &t,
            &FakeTmux::default(),
            400,
            &sockets,
            |p| {
                raised = Some(p);
                true
            },
            |_, _| panic!("a browser has no tty to pick"),
        );
        assert!(done.is_ok());
        assert!(via_browser);
        assert_eq!(raised, Some(800));
    }

    /// The desktop app's webview walks up to the app itself. Treating that
    /// connection as a browser would fight the raise the terminal walk
    /// already does, so the click stays with the app.
    #[test]
    fn the_desktop_apps_own_webview_stays_with_the_app() {
        let t = Table::new(&[(10, 1), (11, 10)], &[10]);
        let sockets = vec![end(10, 8787, None), end(11, 50_000, Some(8787))];
        let mut raised = None;
        let (done, via_browser) = raise_dsh(
            &t,
            &FakeTmux::default(),
            10,
            &sockets,
            |p| {
                raised = Some(p);
                true
            },
            |_, _| {},
        );
        assert!(done.is_ok());
        assert!(!via_browser);
        assert_eq!(raised, Some(10));
    }

    /// curl, or anything else with no window, is connected and still not a
    /// browser. Raising it would fail the click that should have gone to the
    /// terminal.
    #[test]
    fn a_peer_with_no_window_is_not_a_browser() {
        let t = Table::new(&[(400, 100), (100, 1), (50, 1)], &[100]);
        let sockets = vec![end(400, 8787, None), end(50, 50_000, Some(8787))];
        assert!(browser_apps(&t, 400, &sockets).is_empty());
    }

    /// Two browsers can both have the page open. The first connection is the
    /// one brought forward; a later one must not steal it.
    #[test]
    fn two_browsers_raise_the_first_connected_one() {
        let t = Table::new(
            &[(400, 1), (900, 800), (800, 1), (910, 700), (700, 1)],
            &[800, 700],
        );
        let sockets = vec![
            end(400, 8787, None),
            end(900, 50_000, Some(8787)),
            end(910, 50_001, Some(8787)),
        ];
        assert_eq!(browser_apps(&t, 400, &sockets), vec![800, 700]);
    }

    /// `lsof -F` is the only shape the browser walk reads. A name before a
    /// pid, or one with no port, must not invent a socket; an IPv6 client
    /// still has to yield its port.
    #[test]
    fn lsof_field_output_names_the_listen_port_and_the_client() {
        // `f` is the descriptor lsof prints even when it was not asked for.
        let text = "\
nnot-yet:1
p400
f5
n*:8787
nnot-an-address
p900
f12
n127.0.0.1:50000->127.0.0.1:8787
p901
n[::1]:50001->[::1]:8787
";
        let eps = parse_lsof_endpoints(text);
        assert_eq!(eps.len(), 3);
        assert_eq!(eps[0].pid, 400);
        assert_eq!(eps[0].local_port, 8787);
        assert_eq!(eps[0].remote_port, None);
        assert_eq!(eps[1].pid, 900);
        assert_eq!(eps[1].remote_port, Some(8787));
        assert_eq!(eps[2].pid, 901);
        assert_eq!(eps[2].local_port, 50_001);
        assert_eq!(eps[2].remote_port, Some(8787));
    }

    #[test]
    fn a_ps_row_names_the_image_without_its_path_or_login_dash() {
        assert_eq!(
            parse_ps_row("  412 /Applications/iTerm.app/Contents/MacOS/iTerm2\n"),
            Some((412, "iTerm2".to_owned()))
        );
        assert_eq!(parse_ps_row("9 -zsh"), Some((9, "zsh".to_owned())));
        assert_eq!(parse_ps_row(""), None);
    }
}
