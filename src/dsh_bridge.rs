//! The local file bridge to agent-office's DeepSeek Harness plugin. Requests
//! and replies appear by rename, so neither side ever parses a partial JSON
//! document. The plugin owns Session creation; this side only writes and waits.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const ROLES: &[&str] = &[
    "product",
    "ux",
    "architect",
    "frontend",
    "backend",
    "qa",
    "devops",
    "reviewer",
    "pm",
];
const POLL: Duration = Duration::from_millis(25);
/// How long a dispatch waits for a Host whose death it could not see. A Host
/// that can be seen alive is waited for until it answers.
const UNNAMED_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 120 });
/// How long a claimed control request may take. The plugin starts nothing new
/// after 25 seconds, so what it did do is in its answer by then.
const CONTROL_RUN: Duration = Duration::from_secs(30);
/// A control claim and its result keep one operation from running twice, so
/// they outlive any retry of it.
const CONTROL_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A request holds the message. Long expired by this age, it was left by a
/// process that died before it could take it back.
const CONTROL_REQUEST_KEEP: Duration = Duration::from_secs(60 * 60);

/// One role dispatch for the DSH plugin. `id` is also the request file stem,
/// so callers must give each attempt a fresh id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DispatchRequest {
    pub id: String,
    pub role: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub submit: bool,
}

/// The Session DSH created for a successful dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchResult {
    pub session_id: String,
    pub agent_preset: String,
}

#[derive(Debug, Deserialize)]
struct WireResult {
    id: String,
    ok: bool,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "agentPreset")]
    agent_preset: Option<String>,
    error: Option<String>,
}

fn start_hint() -> String {
    crate::tr!(
        "请确认 DeepSeek Harness 正在运行；若插件未更新，请重新运行 agent-office connect dsh，然后重启 DSH",
        "make sure DeepSeek Harness is running; if the plugin is stale, run agent-office connect dsh again and restart DSH"
    )
}

fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !id.ends_with(".result")
}

fn validate(request: &DispatchRequest) -> Result<()> {
    anyhow::ensure!(
        valid_id(&request.id),
        crate::tr!("派活 id 不合法", "invalid dispatch id")
    );
    anyhow::ensure!(
        ROLES.contains(&request.role.as_str()),
        crate::tr!(
            "未知派活角色：{}",
            "unknown dispatch role: {}",
            request.role
        )
    );
    anyhow::ensure!(
        !request.cwd.as_os_str().is_empty(),
        crate::tr!("派活目录不能为空", "dispatch cwd cannot be empty")
    );
    Ok(())
}

fn request_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn result_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.result.json"))
}

fn claim_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.claim.json"))
}

/// What a claim says about the Host that made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Alive,
    Dead,
    /// The claim names no process, so its Host can never be seen to die: one
    /// from a plugin that wrote no pid, or one that cannot be read.
    Unnamed,
}

/// None is an unclaimed request. Only proof makes a Host dead: never turn an
/// uncertain Host into an invitation to dispatch the same task again.
fn claim_owner(path: &Path) -> Option<Owner> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Claim {
        pid: i32,
        start_marker: Option<u64>,
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Owner::Unnamed),
    };
    let Ok(claim) = serde_json::from_str::<Claim>(&text) else {
        return Some(Owner::Unnamed);
    };
    #[cfg(unix)]
    {
        let Some(pid) = rustix::process::Pid::from_raw(claim.pid) else {
            return Some(Owner::Unnamed);
        };
        if rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH) {
            return Some(Owner::Dead);
        }
        // The pid can belong to another process by now: only one that started
        // when the Host did is still that Host.
        let now = pixtuoid_core::source::pid_start_marker(claim.pid);
        let reused = matches!((claim.start_marker, now), (Some(then), Some(now)) if then != now);
        Some(if reused { Owner::Dead } else { Owner::Alive })
    }
    #[cfg(not(unix))]
    {
        let _ = (claim.pid, claim.start_marker);
        Some(Owner::Unnamed)
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| crate::tr!("建 {} 失败", "could not create {}", dir.display()))?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .with_context(|| crate::tr!("设置 {} 权限失败", "could not chmod {}", dir.display()))?;
    Ok(())
}

fn read_result(path: &Path, id: &str) -> Result<WireResult> {
    let raw = std::fs::read(path)
        .with_context(|| crate::tr!("读 {} 失败", "could not read {}", path.display()))?;
    let result: WireResult = serde_json::from_slice(&raw).with_context(|| {
        crate::tr!(
            "DSH 派活结果不是合法 JSON；{}",
            "invalid DSH dispatch result JSON; {}",
            start_hint()
        )
    })?;
    anyhow::ensure!(
        result.id == id,
        crate::tr!(
            "DSH 派活结果 id 不匹配；{}",
            "DSH dispatch result id does not match; {}",
            start_hint()
        )
    );
    Ok(result)
}

fn ready_result(path: &Path, id: &str) -> Result<Option<WireResult>> {
    match read_result(path, id) {
        Ok(result) => Ok(Some(result)),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn retract_request(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e)
            .with_context(|| crate::tr!("撤回 {} 失败", "could not retract {}", path.display())),
    }
}

/// Identifies the one dispatch failure whose request and result must remain
/// available for reconciliation and a Host that is still completing its work.
#[derive(Debug)]
struct RetractionFailed;

impl std::fmt::Display for RetractionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::tr!(
            "DSH 撤回派活请求失败：状态未知，先检查再重试",
            "could not retract the DSH request; outcome unknown: check before retrying"
        ))
    }
}

impl std::error::Error for RetractionFailed {}

fn wait_result(
    path: &Path,
    id: &str,
    request: &Path,
    claim: &Path,
    timeout: Duration,
) -> Result<WireResult> {
    wait_result_with(
        claim,
        timeout,
        || retract_request(request),
        || ready_result(path, id),
    )
}

fn wait_result_with(
    claim: &Path,
    timeout: Duration,
    mut retract: impl FnMut() -> Result<()>,
    mut ready: impl FnMut() -> Result<Option<WireResult>>,
) -> Result<WireResult> {
    let started = Instant::now();
    let mut seen_claim = false;
    let mut unnamed_since: Option<Instant> = None;
    loop {
        if let Some(result) = ready()? {
            return Ok(result);
        }
        // Timeout can retract only work no Host accepted. Once claimed, wait
        // for its session id instead of telling the user it is safe to retry.
        let mut owner = claim_owner(claim);
        seen_claim |= owner.is_some();
        if started.elapsed() >= timeout && owner.is_none() {
            // Retraction is the ordering point: a Host claims before reading
            // the request, so only a request gone before any claim is provably
            // unaccepted. Never leave this window to the caller's cleanup.
            retract().map_err(|error| error.context(RetractionFailed))?;
            owner = claim_owner(claim);
            seen_claim |= owner.is_some();
            // A Host writes its result BEFORE releasing its claim. If a claim
            // from before retraction has just disappeared, its result is thus
            // already durable; reading the result after the claim cannot miss
            // that transition between the two checks.
            if let Some(result) = ready()? {
                return Ok(result);
            }
            if owner.is_none() {
                if seen_claim {
                    bail!(crate::tr!(
                        "DSH 已接受派活，但结果丢失且状态未知：请先检查 DSH 会话列表，勿盲目重试",
                        "the DSH Host accepted the dispatch, but its result is unavailable: check its session list before retrying"
                    ));
                }
                bail!(crate::tr!(
                    "DSH 尚未接受派活，等待超时（{} 毫秒）；{}",
                    "the DSH Host did not accept the dispatch before the {}ms timeout; {}",
                    timeout.as_millis(),
                    start_hint()
                ));
            }
        }
        if owner == Some(Owner::Unnamed) {
            let since = *unnamed_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= UNNAMED_WAIT {
                bail!(crate::tr!(
                    "DSH 接受了派活，但一直没有回复，也认不出是哪个 Host 接的，结果未知：请先检查 DSH 会话列表，勿盲目重试；{}",
                    "a DSH Host accepted the dispatch but never answered, and cannot be identified; the outcome is unknown: check its session list before retrying; {}",
                    start_hint()
                ));
            }
        } else {
            unnamed_since = None;
        }
        if owner == Some(Owner::Dead) {
            // It may have answered just before it died.
            if let Some(result) = ready()? {
                return Ok(result);
            }
            bail!(crate::tr!(
                "DSH Host 在派活中退出，结果未知：可能已创建会话，请先检查 DSH 会话列表，勿盲目重试",
                "the DSH Host exited during dispatch; the outcome is unknown: check its session list before retrying in case the session was created"
            ));
        }
        std::thread::sleep(POLL);
    }
}

fn dispatch_in(dir: &Path, request: DispatchRequest, timeout: Duration) -> Result<DispatchResult> {
    dispatch_in_with(dir, request, timeout, wait_result)
}

fn dispatch_in_with(
    dir: &Path,
    request: DispatchRequest,
    timeout: Duration,
    wait: impl FnOnce(&Path, &str, &Path, &Path, Duration) -> Result<WireResult>,
) -> Result<DispatchResult> {
    validate(&request)?;
    create_private_dir(dir)?;
    let request_path = request_path(dir, &request.id);
    let result_path = result_path(dir, &request.id);
    // A caller that reuses an id must not consume the previous attempt's
    // reply before its new request reaches the plugin.
    match std::fs::remove_file(&result_path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| {
                crate::tr!("删 {} 失败", "could not remove {}", result_path.display())
            });
        }
        _ => {}
    }
    let tmp = dir.join(format!("{}.json.tmp", request.id));
    // A queued request is not permission to work forever. If this process
    // dies before cleanup, a Host started later still refuses the old task.
    let expires_at = (std::time::SystemTime::now() + timeout)
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let expires_at = u64::try_from(expires_at).unwrap_or(u64::MAX);
    let mut json = serde_json::to_value(&request)?;
    json["expiresAt"] = expires_at.into();
    let json = serde_json::to_vec(&json)?;
    crate::atomic::write_private(&request_path, &tmp, &json).with_context(|| {
        crate::tr!(
            "写 DSH 派活请求到 {} 失败",
            "could not write the DSH dispatch request to {}",
            request_path.display()
        )
    })?;

    let attempted = (|| {
        let wire = wait(
            &result_path,
            &request.id,
            &request_path,
            &claim_path(dir, &request.id),
            timeout,
        )?;
        if !wire.ok {
            let reason = wire.error.as_deref().unwrap_or("unknown error");
            if let Some(session_id) = wire.session_id.as_deref().filter(|id| !id.is_empty()) {
                bail!(crate::tr!(
                    "DSH 已创建会话 {}（{}），但任务未提交：{}。打开这个会话继续，不要重复派活",
                    "DSH created session {} ({}), but did not submit the task: {}. Continue in that session; do not redispatch",
                    session_id,
                    wire.agent_preset.as_deref().unwrap_or("office role"),
                    reason,
                ));
            }
            bail!(crate::tr!(
                "DSH 派活失败：{}",
                "DSH dispatch failed: {}",
                reason
            ));
        }
        let session_id = wire.session_id.filter(|s| !s.is_empty());
        let agent_preset = wire.agent_preset.filter(|s| !s.is_empty());
        match (session_id, agent_preset) {
            (Some(session_id), Some(agent_preset)) => Ok(DispatchResult {
                session_id,
                agent_preset,
            }),
            _ => bail!(crate::tr!(
                "DSH 派活结果缺少 sessionId 或 agentPreset；{}",
                "DSH dispatch result is missing sessionId or agentPreset; {}",
                start_hint()
            )),
        }
    })();
    // Successful retraction proves a later Host cannot replay the request. A
    // failed retraction proves nothing: preserve both files so a Host can still
    // finish and the user can recover any session id before choosing a retry.
    let preserve_evidence = attempted
        .as_ref()
        .is_err_and(|error| error.downcast_ref::<RetractionFailed>().is_some());
    if !preserve_evidence {
        let _ = std::fs::remove_file(&request_path);
        let _ = std::fs::remove_file(&result_path);
    }
    attempted
}

/// Ask the running DSH Host to create a Session under `office-<role>`, waiting
/// at most `timeout` for its reply. The caller normally supplies ten seconds.
pub fn dispatch(request: DispatchRequest, timeout: Duration) -> Result<DispatchResult> {
    let dir = crate::dsh::home()
        .map(|home| home.join("agent-office/dispatch"))
        .context(crate::tr!(
            "找不到 dsh 目录（DSH_HOME 或 ~/.dsh）",
            "cannot find the dsh directory (DSH_HOME or ~/.dsh)"
        ))?;
    dispatch_in(&dir, request, timeout)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ControlOp {
    State,
    Say,
    Stop,
    Redirect,
}

/// One operation on a Session that already exists. `id` is the operation id,
/// which a caller may share between a state and one of each other op. The
/// bridge adds `v` and `expiresAt` as it writes the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRequest {
    pub id: String,
    pub op: ControlOp,
    pub session_id: String,
    /// The message of a say or redirect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// What the Host says the Session is, after the operation. Every `None` is
/// the Host not knowing, which is never `false`, empty or zero.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlResult {
    pub id: String,
    pub session_id: String,
    /// DSH queued the message. With [`Code::Unknown`](crate::control::Code)
    /// false does not say that it did not.
    #[serde(default)]
    pub accepted: bool,
    /// Whether the cancel cut a turn off. `Some(false)` is a Session that had
    /// nothing running, or whose turn ended on its own first. `None` is no
    /// cancel yet, or (with `stop_timeout` or `unknown`) not knowing.
    pub interrupted: Option<bool>,
    pub cursor: Option<u64>,
    /// `None` too when `active` is false: another Host may be running it.
    pub running: Option<bool>,
    /// Whether the Host that answered has the Session loaded. False says
    /// nothing about any other Host.
    pub active: Option<bool>,
    /// `approval`, `question` or `other`. Says nothing unless `active`.
    #[serde(default)]
    pub pending_input: Vec<serde_json::Value>,
    /// How many of the office's own queued messages were taken out. They are
    /// gone even when the operation then failed.
    #[serde(default)]
    pub queue_removed: u64,
    /// Every message still queued, whoever sent it.
    pub queue_remaining: Option<u64>,
    /// `{kind, count}` per kind: `job` and `subagent` are running now, while
    /// `schedule` only starts a turn later and blocks nothing. Any other kind
    /// counts as running. A stop leaves all of them alone, so a stopped
    /// Session can still have some; only `Some(vec![])` says it has none.
    pub activity: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ControlError {
    pub code: crate::control::Code,
    pub error: String,
    /// What a refusing Host still said about the Session: a stop may have
    /// happened before the part that failed. `None` when no Host answered.
    pub result: Option<ControlResult>,
}

/// Run one operation on a DSH Session, through a Host that has it loaded or,
/// when none does, one that then loads it. Waits at most `timeout` for a Host
/// to claim the request and 30 seconds more for its answer. A Host that has
/// not loaded the Session holds back 1.5 seconds and then has to load it
/// before the request expires, so `timeout` should be about 10 seconds.
///
/// Blocks, so never call it on the window's thread. The caller keeps two
/// operations on one Session apart.
///
/// # Ok
/// - `State`: read only; never loads the Session. With `active: Some(false)`
///   everything else is unknown.
/// - `Say`: `accepted`. The Session was idle, with nothing queued, no
///   background work, and not archived in DSH.
/// - `Stop`: `running: Some(false)` and `queue_remaining: Some(0)`, confirmed
///   after the turn unwound, on the one Host that holds the Session's write
///   lock. `activity` can still name running work, or be `None`.
/// - `Redirect`: all of a stop, no background work left, then `accepted`.
///
/// # Err
/// **Only `Unknown` leaves it open whether the message was sent. Every other
/// code proves that it was not: DSH's `prompt` was never called. Once it has
/// been, any failure is `Unknown`. Whether a stop took effect is said below.**
///
/// Nothing was done to the Session (it may have been loaded):
/// - `BadRequest`: the request itself is wrong.
/// - `OpConflict`: the same id and op were used for another Session.
/// - `HostDown`: no Host took it in time, it expired first, or DSH failed
///   before changing anything. `result` is `None` when no Host answered.
/// - `Locked`: another Host has the Session open but did not take the request.
/// - `Unsupported`: this DSH lacks a call this needs, or cannot say what is
///   archived.
/// - `NoSuchTask`: DSH has no such Session.
/// - `HostArchived` (say, redirect): archived in DSH. A redirect checks before
///   it stops anything, and again before it sends; `interrupted` is `Some` for
///   the second, where the Session was stopped.
/// - `Busy`, `Waiting`, `QueuePending`, `Background` (say): why it was refused,
///   in this order: waiting, busy, queued messages, background work.
///   `Background` with `activity: None` is not knowing.
/// - `WakeFailed` with `interrupted: None`: DSH would not load the Session.
///
/// A stop or redirect got part of the way. `result` has what was found after:
/// - `QueuePending`: queued messages that are not the office's. With
///   `interrupted: None` the turn was left running, though `queue_removed` of
///   the office's may be gone. With `Some`, it was cancelled and the messages
///   came in after.
/// - `StopTimeout`: the cancel was sent and not confirmed within 15 seconds.
///   It may still be running, may stop yet, or may be in a newer turn. Even
///   `interrupted: Some(true)` only says that the old turn was cut off.
/// - `Waiting`, `Raced`, `Leftover`, `WakeFailed` with `interrupted: Some`, and
///   `HostArchived` likewise (redirect): the Session was stopped, the message
///   was not sent. In order: it asks for an answer, it is running again,
///   background work is left (`activity`, `None` is not knowing), time ran
///   out.
///
/// `Unknown`: the Host died, never answered or answered nonsense (`result` is
/// `None`), the request could not be withdrawn (`None`), or a DSH call failed
/// part way (`Some`, with whatever could still be read). Never send the
/// message again on its own. Under a new id it could arrive twice; only the
/// same id and op is safe, as that returns the answer that came late, if any.
///
/// # The same id again
/// Once a Host has claimed a say, stop or redirect, the same id and op never
/// runs again: it gets the first answer, waiting up to 30 seconds for it, or
/// `Unknown`. One no Host claimed runs as new.
pub fn control(
    request: ControlRequest,
    timeout: Duration,
) -> std::result::Result<ControlResult, ControlError> {
    let Some(dir) = crate::dsh::control_dir() else {
        return Err(refused(
            crate::control::Code::HostDown,
            crate::tr!(
                "找不到 dsh 目录（DSH_HOME 或 ~/.dsh），什么都没做",
                "cannot find the dsh directory (DSH_HOME or ~/.dsh); nothing was done"
            ),
        ));
    };
    control_in(&dir, &request, timeout, CONTROL_RUN)
}

fn refused(code: crate::control::Code, error: String) -> ControlError {
    ControlError {
        code,
        error,
        result: None,
    }
}

fn control_unknown(why: &str) -> ControlError {
    refused(
        crate::control::Code::Unknown,
        crate::tr!(
            "{}，结果未知：先看会话现在的状态，不要重发",
            "{}; the outcome is unknown: look at the session before sending anything again",
            why
        ),
    )
}

#[derive(Debug, Deserialize)]
struct WireControl {
    op: Option<ControlOp>,
    ok: bool,
    code: Option<serde_json::Value>,
    error: Option<String>,
    #[serde(flatten)]
    result: ControlResult,
}

fn read_control(path: &Path) -> Result<Option<WireControl>> {
    match std::fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// What the Host's answer means. One that does not match the request, or says
/// yes without the state that would make it true, proves nothing.
fn judge(
    request: &ControlRequest,
    wire: WireControl,
) -> std::result::Result<ControlResult, ControlError> {
    use crate::control::Code;

    let WireControl {
        op,
        ok,
        code,
        error,
        result,
    } = wire;
    if result.id != request.id || op != Some(request.op) || result.session_id != request.session_id
    {
        return Err(control_unknown(crate::i18n::t(
            "DSH 的回执和这次请求对不上",
            "the DSH answer does not match this request",
        )));
    }
    let stopped = result.running == Some(false) && result.queue_remaining == Some(0);
    let proven = match request.op {
        ControlOp::State => true,
        ControlOp::Say | ControlOp::Redirect => result.accepted,
        ControlOp::Stop => stopped,
    };
    if ok && proven {
        return Ok(result);
    }
    // An accepted message contradicts every code that says it was not sent.
    let code = code
        .filter(|_| !ok && !result.accepted)
        .and_then(|code| serde_json::from_value(code).ok())
        .unwrap_or(Code::Unknown);
    Err(ControlError {
        code,
        error: error.unwrap_or_else(|| {
            crate::tr!(
                "DSH 的回执不完整，结果未知：先看会话现在的状态，不要重发",
                "the DSH answer is incomplete; the outcome is unknown: look at the session before sending anything again"
            )
        }),
        result: Some(result),
    })
}

/// Old claims and results, and requests whose process died. Best effort: one
/// left behind is only a file, and an expired request never runs.
fn sweep_control(dir: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let keep = if name.ends_with(".claim.json") || name.ends_with(".result.json") {
            CONTROL_KEEP
        } else {
            CONTROL_REQUEST_KEEP
        };
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > keep));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn control_in(
    dir: &Path,
    request: &ControlRequest,
    timeout: Duration,
    run: Duration,
) -> std::result::Result<ControlResult, ControlError> {
    use crate::control::Code;

    let has_text = request
        .text
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());
    let wants_text = matches!(request.op, ControlOp::Say | ControlOp::Redirect);
    if !valid_id(&request.id) || request.session_id.is_empty() || has_text != wants_text {
        return Err(refused(
            Code::BadRequest,
            crate::tr!(
                "发给 DSH 的请求不合法，什么都没做",
                "invalid DSH control request; nothing was done"
            ),
        ));
    }
    let now = std::time::SystemTime::now();
    let since_epoch = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // One operation id can take several steps, each its own file. A state
    // changes nothing, so each one is asked afresh.
    let stem = match request.op {
        ControlOp::State => format!(
            "{}.state.{}-{}",
            request.id,
            std::process::id(),
            since_epoch.as_nanos()
        ),
        ControlOp::Say => format!("{}.say", request.id),
        ControlOp::Stop => format!("{}.stop", request.id),
        ControlOp::Redirect => format!("{}.redirect", request.id),
    };
    let not_sent = |error: String| {
        refused(
            Code::HostDown,
            crate::tr!(
                "写不了给 DSH 的请求，什么都没做：{}",
                "could not write the DSH request; nothing was done: {}",
                error
            ),
        )
    };
    create_private_dir(dir).map_err(|e| not_sent(format!("{e:#}")))?;
    sweep_control(dir, now);
    let request_path = request_path(dir, &stem);
    let result_path = result_path(dir, &stem);
    let claim_path = claim_path(dir, &stem);

    // Claimed before: wait for that answer, and never ask again. The Host's
    // exclusive claim keeps this true even if one lands after this check.
    let again = claim_owner(&claim_path).is_some() || result_path.exists();
    if !again {
        let mut json = serde_json::to_value(request).map_err(|e| not_sent(e.to_string()))?;
        json["v"] = 1.into();
        json["expiresAt"] = u64::try_from((since_epoch + timeout).as_millis())
            .unwrap_or(u64::MAX)
            .into();
        let tmp = dir.join(format!("{stem}.json.{}.tmp", std::process::id()));
        crate::atomic::write_private(&request_path, &tmp, json.to_string().as_bytes())
            .map_err(|e| not_sent(e.to_string()))?;
    }
    let answer = wait_control(
        &claim_path,
        timeout,
        again.then(Instant::now),
        run,
        || retract_request(&request_path),
        || read_control(&result_path),
    );
    // It holds the message. Gone, it also keeps a Host that claimed it but has
    // not started from acting once its sender was told the outcome is unknown.
    let _ = std::fs::remove_file(&request_path);
    let wire = answer?;
    if request.op == ControlOp::State {
        let _ = std::fs::remove_file(&claim_path);
        let _ = std::fs::remove_file(&result_path);
    }
    if again && wire.result.session_id != request.session_id {
        return Err(refused(
            Code::OpConflict,
            crate::tr!(
                "这个操作 id 已经用在另一个会话上，没有执行",
                "this operation id was already used for another session; nothing was done"
            ),
        ));
    }
    judge(request, wire)
}

/// `claimed` is set from the start when an earlier call's request was claimed.
fn wait_control(
    claim: &Path,
    timeout: Duration,
    mut claimed: Option<Instant>,
    run: Duration,
    mut retract: impl FnMut() -> Result<()>,
    mut ready: impl FnMut() -> Result<Option<WireControl>>,
) -> std::result::Result<WireControl, ControlError> {
    let mut answer = || {
        ready().map_err(|_| {
            control_unknown(crate::i18n::t(
                "读不懂 DSH 的回执",
                "the DSH answer cannot be read",
            ))
        })
    };
    let started = Instant::now();
    loop {
        // Before the answer: a Host writes that first and may then die, so one
        // seen dead here has left all it ever will.
        let mut owner = claim_owner(claim);
        if let Some(wire) = answer()? {
            return Ok(wire);
        }
        if owner.is_none() && claimed.is_none() && started.elapsed() >= timeout {
            // The ordering point of `wait_result_with`: a Host claims before it
            // reads, so only a request gone before any claim was never accepted.
            retract().map_err(|_| {
                control_unknown(crate::i18n::t(
                    "撤不回给 DSH 的请求",
                    "could not withdraw the DSH request",
                ))
            })?;
            owner = claim_owner(claim);
            if owner.is_none() {
                return match answer()? {
                    Some(wire) => Ok(wire),
                    None => Err(refused(
                        crate::control::Code::HostDown,
                        crate::tr!(
                            "没有 DSH Host 接手，什么都没做。请确认 DeepSeek Harness 正在运行；如果插件是旧版，先运行 agent-office connect dsh，再重启 DSH Host（会中断正在跑的会话）",
                            "no DSH Host took the request; nothing was done. Make sure DeepSeek Harness is running; if its plugin is old, run agent-office connect dsh, then restart the DSH Host (which interrupts running sessions)"
                        ),
                    )),
                };
            }
        }
        if owner == Some(Owner::Dead) {
            return match answer()? {
                Some(wire) => Ok(wire),
                None => Err(control_unknown(crate::i18n::t(
                    "处理请求的 DSH Host 退出了",
                    "the DSH Host exited while handling the request",
                ))),
            };
        }
        if owner.is_some() {
            claimed.get_or_insert_with(Instant::now);
        }
        if claimed.is_some_and(|at| at.elapsed() >= run) {
            return Err(control_unknown(crate::i18n::t(
                "DSH 接了请求，但一直没有回复",
                "a DSH Host took the request but did not answer",
            )));
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agent-office-dsh-bridge-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request(id: &str) -> DispatchRequest {
        DispatchRequest {
            id: id.into(),
            role: "qa".into(),
            cwd: PathBuf::from("/repo"),
            prompt: "[office:qa]\n任务：跑测试".into(),
            submit: true,
        }
    }

    fn write_result(dir: &Path, id: &str, value: serde_json::Value) {
        let path = result_path(dir, id);
        let tmp = dir.join(format!("{id}.result.json.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(&value).unwrap()).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
    }

    fn wait_request(dir: &Path, id: &str) -> PathBuf {
        let path = request_path(dir, id);
        for _ in 0..200 {
            if path.exists() {
                return path;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("request {id} was never published");
    }

    /// Only a missing claim proves that no Host accepted the request. Read
    /// errors, malformed contents and live pids must all fail safe; a directory
    /// at the claim path exercises a real non-NotFound filesystem error.
    #[test]
    fn only_a_missing_or_dead_claim_is_not_alive() {
        let dir = scratch("claim-read-errors");
        let claim = claim_path(&dir, "req-claim-read-errors");
        assert_eq!(claim_owner(&claim), None);
        std::fs::create_dir(&claim).unwrap();
        assert_eq!(claim_owner(&claim), Some(Owner::Unnamed));
        std::fs::remove_dir(&claim).unwrap();
        std::fs::write(&claim, "not JSON\n").unwrap();
        assert_eq!(claim_owner(&claim), Some(Owner::Unnamed));
        std::fs::write(
            &claim,
            serde_json::json!({"pid":std::process::id()}).to_string(),
        )
        .unwrap();
        assert_eq!(claim_owner(&claim), Some(Owner::Alive));
        #[cfg(unix)]
        {
            std::fs::write(&claim, r#"{"pid":2147483647}"#).unwrap();
            assert_eq!(claim_owner(&claim), Some(Owner::Dead));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Permission failure is also uncertainty about a live Host, not proof of
    /// absence. Root can still read a mode-000 file, so that environment uses
    /// the directory case above while this checks the ordinary unprivileged path.
    #[cfg(unix)]
    #[test]
    fn a_permission_denied_claim_fails_safe() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("claim-permission-error");
        let claim = claim_path(&dir, "req-claim-permission-error");
        std::fs::write(
            &claim,
            serde_json::json!({"pid":std::process::id()}).to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&claim, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = std::fs::read_to_string(&claim).is_err();
        let owner = claim_owner(&claim);
        std::fs::set_permissions(&claim, std::fs::Permissions::from_mode(0o600)).unwrap();
        if denied {
            assert_eq!(owner, Some(Owner::Unnamed));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_request_and_its_success_result_follow_the_file_protocol() {
        let dir = scratch("success");
        let worker_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            let path = wait_request(&worker_dir, "req-1");
            let raw = std::fs::read(&path).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            let expires_at = value["expiresAt"].as_u64().expect("an absolute expiry");
            assert!(expires_at > 0);
            assert_eq!(
                value,
                serde_json::json!({
                    "id": "req-1",
                    "role": "qa",
                    "cwd": "/repo",
                    "prompt": "[office:qa]\n任务：跑测试",
                    "submit": true,
                    "expiresAt": expires_at,
                })
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&worker_dir).unwrap().permissions().mode() & 0o777,
                    0o700
                );
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
            write_result(
                &worker_dir,
                "req-1",
                serde_json::json!({
                    "id": "req-1",
                    "ok": true,
                    "sessionId": "session-1",
                    "agentPreset": "office-qa",
                }),
            );
        });
        let result = dispatch_in(&dir, request("req-1"), Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
        assert_eq!(
            result,
            DispatchResult {
                session_id: "session-1".into(),
                agent_preset: "office-qa".into(),
            }
        );
        assert!(!request_path(&dir, "req-1").exists());
        assert!(!result_path(&dir, "req-1").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_plugin_error_comes_back_without_losing_its_reason() {
        let dir = scratch("plugin-error");
        let worker_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            wait_request(&worker_dir, "req-2");
            write_result(
                &worker_dir,
                "req-2",
                serde_json::json!({"id":"req-2","ok":false,"error":"preset is broken"}),
            );
        });
        let error = dispatch_in(&dir, request("req-2"), Duration::from_secs(1)).unwrap_err();
        worker.join().unwrap();
        assert!(error.to_string().contains("preset is broken"), "{error:#}");
        assert!(!request_path(&dir, "req-2").exists());
        assert!(!result_path(&dir, "req-2").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// create succeeding and prompt failing is partial success: hiding the
    /// session id would send the user into a duplicate retry with no recovery.
    #[test]
    fn a_created_but_unsubmitted_session_is_reported_and_the_request_retracted() {
        let dir = scratch("partial");
        let worker_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            while !request_path(&worker_dir, "req-partial").exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            write_result(
                &worker_dir,
                "req-partial",
                serde_json::json!({"id":"req-partial","ok":false,"error":"prompt rejected",
                    "sessionId":"session-created","agentPreset":"office-qa"}),
            );
        });
        let error = dispatch_in(&dir, request("req-partial"), Duration::from_secs(1)).unwrap_err();
        worker.join().unwrap();
        let text = format!("{error:#}");
        assert!(text.contains("session-created"), "{text}");
        assert!(text.contains("任务未提交"), "{text}");
        assert!(text.contains("prompt rejected"), "{text}");
        assert!(!request_path(&dir, "req-partial").exists());
        assert!(!result_path(&dir, "req-partial").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_timeout_says_how_to_make_the_bridge_available() {
        let dir = scratch("timeout");
        let error = dispatch_in(&dir, request("req-3"), Duration::from_millis(20)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("超时"), "{text}");
        assert!(text.contains("agent-office connect dsh"), "{text}");
        assert!(text.contains("重启 DSH"), "{text}");
        assert!(
            !request_path(&dir, "req-3").exists(),
            "a timeout must retract the request"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A claimed prompt may finish after the initial wait budget. Returning at
    /// that budget without its session id would invite a duplicate real task.
    #[test]
    fn a_claimed_request_keeps_waiting_for_its_late_session_id() {
        let dir = scratch("late-after-timeout");
        std::fs::write(
            claim_path(&dir, "req-late"),
            serde_json::json!({"pid":std::process::id()}).to_string(),
        )
        .unwrap();
        let worker_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            write_result(
                &worker_dir,
                "req-late",
                serde_json::json!({"id":"req-late","ok":true,
                    "sessionId":"session-late","agentPreset":"office-qa"}),
            );
        });
        let started = Instant::now();
        let result = dispatch_in(&dir, request("req-late"), Duration::from_millis(20)).unwrap();
        worker.join().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert_eq!(result.session_id, "session-late");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The Host renames the result, then releases its claim. A result arriving
    /// between our first read and the claim read must be read again, never
    /// mistaken for a request that was never accepted.
    #[test]
    fn a_result_landing_while_the_claim_disappears_is_read_again() {
        let mut reads = 0;
        let result = wait_result_with(
            Path::new("/missing-claim"),
            Duration::ZERO,
            || Ok(()),
            || {
                reads += 1;
                if reads == 1 {
                    return Ok(None);
                }
                Ok(Some(WireResult {
                    id: "req-race".into(),
                    ok: true,
                    session_id: Some("session-finished".into()),
                    agent_preset: Some("office-qa".into()),
                    error: None,
                }))
            },
        )
        .unwrap();
        assert_eq!(reads, 2);
        assert_eq!(result.session_id.as_deref(), Some("session-finished"));
    }

    /// A claim can appear after the last poll but before request retraction.
    /// The request was accepted, so the timeout must keep waiting for its real
    /// session id instead of reporting that a retry is safe.
    #[test]
    fn a_claim_created_before_retraction_keeps_waiting_for_success() {
        let dir = scratch("claim-before-retract");
        let id = "req-claim-before-retract";
        let request = request_path(&dir, id);
        let claim = claim_path(&dir, id);
        std::fs::write(&request, "{}\n").unwrap();
        let retracted = std::cell::Cell::new(false);
        let host_read_request = std::cell::Cell::new(false);
        let mut reads = 0;
        let result = wait_result_with(
            &claim,
            Duration::ZERO,
            || {
                // Model a Host that wins the old race: claim and read first.
                std::fs::write(
                    &claim,
                    serde_json::json!({"pid":std::process::id()}).to_string(),
                )
                .unwrap();
                host_read_request.set(std::fs::read(&request).is_ok());
                retract_request(&request)?;
                retracted.set(true);
                Ok(())
            },
            || {
                reads += 1;
                if reads <= 2 {
                    return Ok(None);
                }
                assert!(retracted.get());
                Ok(Some(WireResult {
                    id: id.into(),
                    ok: true,
                    session_id: Some("session-accepted".into()),
                    agent_preset: Some("office-qa".into()),
                    error: None,
                }))
            },
        )
        .unwrap();
        assert!(host_read_request.get());
        assert!(retracted.get());
        assert_eq!(reads, 3);
        assert_eq!(result.session_id.as_deref(), Some("session-accepted"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// readdirSync can return a request just before the client retracts it.
    /// A claim published afterwards can only observe the missing request; its
    /// cancellation result must not be mistaken for an executed Session.
    #[test]
    fn a_claim_created_after_retraction_cannot_execute_the_request() {
        let dir = scratch("claim-after-retract");
        let id = "req-claim-after-retract";
        let request = request_path(&dir, id);
        let claim = claim_path(&dir, id);
        let result_path = result_path(&dir, id);
        std::fs::write(&request, "{}\n").unwrap();
        let create_calls = std::cell::Cell::new(0);
        let result = wait_result_with(
            &claim,
            Duration::ZERO,
            || {
                retract_request(&request)?;
                // Model the stale directory entry claiming only after removal.
                std::fs::write(
                    &claim,
                    serde_json::json!({"pid":std::process::id()}).to_string(),
                )
                .unwrap();
                let outcome = match std::fs::read(&request) {
                    Ok(_) => {
                        create_calls.set(create_calls.get() + 1);
                        serde_json::json!({"id":id,"ok":true,
                            "sessionId":"must-not-exist","agentPreset":"office-qa"})
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        serde_json::json!({"id":id,"ok":false,
                            "error":"dispatch request was cancelled"})
                    }
                    Err(e) => return Err(e.into()),
                };
                // The real plugin also writes its result before this removal.
                write_result(&dir, id, outcome);
                std::fs::remove_file(&claim).unwrap();
                Ok(())
            },
            || ready_result(&result_path, id),
        )
        .unwrap();
        assert!(!result.ok);
        assert_eq!(result.session_id, None);
        assert_eq!(create_calls.get(), 0);
        assert!(!request.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The result/claim release can straddle request retraction. Reading the
    /// result after the post-retraction claim check returns that real reply.
    #[test]
    fn a_result_arriving_during_retraction_is_returned() {
        let dir = scratch("result-during-retract");
        let id = "req-result-during-retract";
        let request = request_path(&dir, id);
        let result_path = result_path(&dir, id);
        std::fs::write(&request, "{}\n").unwrap();
        let result = wait_result_with(
            &claim_path(&dir, id),
            Duration::ZERO,
            || {
                retract_request(&request)?;
                write_result(
                    &dir,
                    id,
                    serde_json::json!({"id":id,"ok":true,
                        "sessionId":"session-during-retract","agentPreset":"office-qa"}),
                );
                Ok(())
            },
            || ready_result(&result_path, id),
        )
        .unwrap();
        assert_eq!(result.session_id.as_deref(), Some("session-during-retract"));
        assert!(!request.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A claim already observed before retraction is proof of acceptance even
    /// if it later disappears without a readable result. That stays unknown.
    #[test]
    fn a_seen_claim_that_disappears_remains_unknown_after_retraction() {
        let dir = scratch("seen-claim-disappears");
        let id = "req-seen-claim-disappears";
        let request = request_path(&dir, id);
        let claim = claim_path(&dir, id);
        std::fs::write(&request, "{}\n").unwrap();
        std::fs::write(
            &claim,
            serde_json::json!({"pid":std::process::id()}).to_string(),
        )
        .unwrap();
        let retracted = std::cell::Cell::new(false);
        let mut reads = 0;
        let error = wait_result_with(
            &claim,
            Duration::ZERO,
            || {
                retract_request(&request)?;
                retracted.set(true);
                Ok(())
            },
            || {
                reads += 1;
                if reads == 2 {
                    std::fs::remove_file(&claim).unwrap();
                }
                Ok(None)
            },
        )
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("状态未知"), "{text}");
        assert!(!text.contains("尚未接受"), "{text}");
        assert!(retracted.get());
        assert!(!request.exists());
        assert_eq!(reads, 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// If retraction fails after a Host result landed, that session id is the
    /// user's only recovery evidence. The dispatch must report an unknown
    /// outcome and leave both the request and result for the existing protocol.
    #[test]
    fn failed_retraction_preserves_a_landed_session_result() {
        let dir = scratch("failed-retraction-keeps-result");
        let id = "req-retract-error";
        let request_file = request_path(&dir, id);
        let result_file = result_path(&dir, id);
        let error = dispatch_in_with(
            &dir,
            request(id),
            Duration::ZERO,
            |result, id, request, claim, timeout| {
                wait_result_with(
                    claim,
                    timeout,
                    || {
                        // A real filesystem failure, not a synthetic anyhow error.
                        std::fs::remove_file(request).unwrap();
                        std::fs::create_dir(request).unwrap();
                        write_result(
                            &dir,
                            id,
                            serde_json::json!({"id":id,"ok":true,
                                "sessionId":"session-before-failed-retract",
                                "agentPreset":"office-qa"}),
                        );
                        retract_request(request)
                    },
                    || ready_result(result, id),
                )
            },
        )
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(result_file.exists(), "result evidence was removed: {text}");
        assert!(request_file.is_dir(), "request path was removed: {text}");
        assert!(text.contains("状态未知"), "{text}");
        assert!(text.contains("先检查再重试"), "{text}");
        let preserved = ready_result(&result_file, id).unwrap().unwrap();
        assert_eq!(
            preserved.session_id.as_deref(),
            Some("session-before-failed-retract")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An accepted request whose Host dies is unknown, not a proven miss. The
    /// error asks for reconciliation rather than suggesting an immediate redo.
    #[test]
    fn a_host_dying_mid_dispatch_reports_an_unknown_outcome() {
        let dir = scratch("host-died");
        std::fs::write(claim_path(&dir, "req-dead"), r#"{"pid":2147483647}"#).unwrap();
        let error = dispatch_in(&dir, request("req-dead"), Duration::from_secs(1)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("结果未知"), "{text}");
        assert!(text.contains("勿盲目重试"), "{text}");
        assert!(!request_path(&dir, "req-dead").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bad_input_never_creates_a_request() {
        let dir = scratch("bad-input");
        let mut bad = request("../escape");
        bad.role = "qa".into();
        assert!(dispatch_in(&dir, bad, Duration::ZERO).is_err());
        let mut bad = request("req-4");
        bad.role = "tester".into();
        assert!(dispatch_in(&dir, bad, Duration::ZERO).is_err());
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stale_result_cannot_answer_a_reused_request_id() {
        let dir = scratch("stale");
        write_result(
            &dir,
            "req-5",
            serde_json::json!({
                "id":"req-5","ok":true,"sessionId":"old","agentPreset":"office-qa"
            }),
        );
        let worker_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            wait_request(&worker_dir, "req-5");
            assert!(!result_path(&worker_dir, "req-5").exists());
            write_result(
                &worker_dir,
                "req-5",
                serde_json::json!({
                    "id":"req-5","ok":true,"sessionId":"new","agentPreset":"office-qa"
                }),
            );
        });
        let result = dispatch_in(&dir, request("req-5"), Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
        assert_eq!(result.session_id, "new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A pid is reused within days, sooner after a restart. Taking whatever
    /// has it now for the Host would wait on a Host that is gone.
    #[cfg(unix)]
    #[test]
    fn a_reused_pid_is_not_the_host_that_claimed() {
        let dir = scratch("claim-reused-pid");
        let claim = claim_path(&dir, "req");
        let me = std::process::id();
        let marker = pixtuoid_core::source::pid_start_marker(me as i32).unwrap();
        for (marker, owner) in [(marker, Owner::Alive), (marker + 1, Owner::Dead)] {
            let text = serde_json::json!({"pid":me,"startMarker":marker}).to_string();
            std::fs::write(&claim, text).unwrap();
            assert_eq!(claim_owner(&claim), Some(owner));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Plugins used to write `{}` as their claim, and one can still be running.
    /// Its death never shows, so without a limit the dispatch never returns.
    #[test]
    fn a_dispatch_claim_without_a_pid_is_not_waited_for_forever() {
        let dir = scratch("unnamed-claim");
        std::fs::write(claim_path(&dir, "req-unnamed"), "{}\n").unwrap();
        let error =
            dispatch_in(&dir, request("req-unnamed"), Duration::from_millis(20)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("结果未知"), "{text}");
        assert!(text.contains("勿盲目重试"), "{text}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    use crate::control::Code;

    const SOON: Duration = Duration::from_millis(60);
    const LONG: Duration = Duration::from_secs(5);

    fn control_request(id: &str, op: ControlOp) -> ControlRequest {
        let text = matches!(op, ControlOp::Say | ControlOp::Redirect).then(|| "改成这样".into());
        ControlRequest {
            id: id.into(),
            op,
            session_id: "s1".into(),
            text,
        }
    }

    /// The answer of a Host that did what was asked.
    fn control_answer(request: &ControlRequest) -> serde_json::Value {
        let sent = request.text.is_some();
        serde_json::json!({
            "id": request.id, "op": request.op, "sessionId": request.session_id,
            "ok": true, "accepted": sent, "interrupted": null, "cursor": 12,
            "running": sent, "active": true, "pendingInput": [],
            "queueRemoved": 0, "queueRemaining": 0, "activity": [],
            "code": null, "error": null,
        })
    }

    fn live_claim(dir: &Path, stem: &str) {
        let text = serde_json::json!({"pid":std::process::id()}).to_string();
        std::fs::write(claim_path(dir, stem), text).unwrap();
    }

    /// Claims the first request to appear and answers it, as the plugin does.
    fn host(
        dir: &Path,
        answer: impl FnOnce(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> std::thread::JoinHandle<(String, serde_json::Value)> {
        let dir = dir.to_owned();
        std::thread::spawn(move || {
            let started = Instant::now();
            while started.elapsed() < LONG {
                for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                    let name = entry.file_name().into_string().unwrap();
                    let Some(stem) = name.strip_suffix(".json") else {
                        continue;
                    };
                    if stem.ends_with(".claim") || stem.ends_with(".result") {
                        continue;
                    }
                    live_claim(&dir, stem);
                    let raw = std::fs::read(entry.path()).unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode();
                        assert_eq!(mode(&dir) & 0o777, 0o700);
                        assert_eq!(mode(&entry.path()) & 0o777, 0o600);
                    }
                    write_result(&dir, stem, answer(&request));
                    return (stem.to_owned(), request);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("no request appeared");
        })
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The request holds the message, so it goes once it is answered. What
    /// shows that it ran stays, or asking again would run it again. A state
    /// changes nothing and leaves nothing.
    #[test]
    fn a_control_request_carries_its_expiry_and_leaves_no_message() {
        for op in [
            ControlOp::State,
            ControlOp::Say,
            ControlOp::Stop,
            ControlOp::Redirect,
        ] {
            let dir = scratch("control-protocol");
            let request = control_request("op-1", op);
            let reply = control_answer(&request);
            let worker = host(&dir, move |_| reply);
            let before = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let got = control_in(&dir, &request, LONG, LONG).unwrap();
            let (stem, sent) = worker.join().unwrap();
            assert_eq!(got.accepted, request.text.is_some());
            assert_eq!(got.cursor, Some(12));
            let name = serde_json::to_value(op).unwrap();
            assert_eq!(sent["v"], 1);
            assert_eq!(sent["id"], "op-1");
            assert_eq!(sent["op"], name);
            assert_eq!(sent["sessionId"], "s1");
            assert_eq!(
                sent.get("text").and_then(|t| t.as_str()),
                request.text.as_deref()
            );
            let expires = sent["expiresAt"].as_u64().unwrap();
            assert!((before + 4_000..=before + 60_000).contains(&expires));
            if op == ControlOp::State {
                assert!(stem.starts_with("op-1.state."), "{stem}");
                assert!(files(&dir).is_empty());
            } else {
                assert_eq!(stem, format!("op-1.{}", name.as_str().unwrap()));
                assert_eq!(
                    files(&dir),
                    [format!("{stem}.claim.json"), format!("{stem}.result.json")]
                );
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// With no Host, or only ones whose plugin knows nothing of `control/`,
    /// nothing can have been sent: it must say so, say what to do, and take
    /// the request back before a Host that starts later finds it.
    #[test]
    fn a_request_no_host_takes_is_withdrawn_with_the_way_out() {
        let dir = scratch("control-no-host");
        let request = control_request("op", ControlOp::Say);
        let error = control_in(&dir, &request, SOON, LONG).unwrap_err();
        assert_eq!(error.code, Code::HostDown);
        assert_eq!(error.result, None);
        assert!(error.error.contains("agent-office connect dsh"));
        assert!(error.error.contains("重启 DSH Host"));
        assert!(files(&dir).is_empty());

        // Nothing claimed it, so the same id may still run.
        let reply = control_answer(&request);
        let worker = host(&dir, move |_| reply);
        assert!(control_in(&dir, &request, LONG, LONG).unwrap().accepted);
        worker.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A Host that dies after its claim may have sent the message already. The
    /// caller gets that at once, as unknown: "not sent" would have it resent,
    /// and waiting on a dead process would hang every remote operation.
    #[cfg(unix)]
    #[test]
    fn a_host_dying_after_its_claim_is_unknown_and_returns_soon() {
        let dir = scratch("control-host-died");
        let request = control_request("op", ControlOp::Redirect);
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let marker = pixtuoid_core::source::pid_start_marker(child.id() as i32).unwrap();
        let claim = serde_json::json!({"pid":child.id(),"startMarker":marker}).to_string();
        let claim_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            wait_request(&claim_dir, "op.redirect");
            std::fs::write(claim_path(&claim_dir, "op.redirect"), claim).unwrap();
            std::thread::sleep(SOON * 3);
            child.kill().unwrap();
            child.wait().unwrap();
        });
        let started = Instant::now();
        let error = control_in(&dir, &request, SOON, Duration::from_secs(20)).unwrap_err();
        worker.join().unwrap();
        assert_eq!(error.code, Code::Unknown);
        assert_eq!(error.code.retry(), crate::control::Retry::Check);
        assert_eq!(error.result, None);
        assert!(started.elapsed() >= SOON * 3, "a live Host is waited for");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!request_path(&dir, "op.redirect").exists());

        // Asking again must not run it on another Host.
        let again = control_in(&dir, &request, SOON, SOON).unwrap_err();
        assert_eq!(again.code, Code::Unknown);
        assert_eq!(files(&dir), ["op.redirect.claim.json"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A Host that hangs inside DSH, as in a `prompt` that never returns, may
    /// have sent the message. That is unknown within a fixed time. So is a
    /// claim nobody can identify, or one that then disappears.
    #[test]
    fn a_claimed_request_without_an_answer_is_unknown_within_its_time() {
        for claim in ["live", "unnamed", "removed"] {
            let dir = scratch("control-no-answer");
            let request = control_request("op", ControlOp::Say);
            let claim_dir = dir.clone();
            let worker = std::thread::spawn(move || {
                wait_request(&claim_dir, "op.say");
                if claim == "unnamed" {
                    std::fs::write(claim_path(&claim_dir, "op.say"), "{}").unwrap();
                } else {
                    live_claim(&claim_dir, "op.say");
                }
                if claim == "removed" {
                    std::thread::sleep(Duration::from_millis(200));
                    std::fs::remove_file(claim_path(&claim_dir, "op.say")).unwrap();
                }
            });
            let started = Instant::now();
            let run = Duration::from_millis(400);
            let error = control_in(&dir, &request, run, run).unwrap_err();
            worker.join().unwrap();
            assert_eq!(error.code, Code::Unknown, "{claim}");
            assert!(started.elapsed() >= run && started.elapsed() < LONG);
            assert!(
                !request_path(&dir, "op.say").exists(),
                "a Host that has not acted yet sees that its sender gave up"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// The checks around taking a request back race with a Host's claim and
    /// answer. Only an absence of both, after it is gone, means it never ran.
    #[test]
    fn only_a_withdrawal_before_any_claim_proves_nothing_ran() {
        let wire = || -> WireControl {
            let request = control_request("op", ControlOp::Say);
            serde_json::from_value(control_answer(&request)).unwrap()
        };
        let dir = scratch("control-withdraw");
        let claim = claim_path(&dir, "op.say");

        // Claimed just before it was withdrawn: wait for that Host's answer.
        let claimed = std::cell::Cell::new(false);
        let mut reads = 0;
        let got = wait_control(
            &claim,
            Duration::ZERO,
            None,
            LONG,
            || {
                live_claim(&dir, "op.say");
                claimed.set(true);
                Ok(())
            },
            || {
                reads += u32::from(claimed.get());
                Ok((reads == 3).then(wire))
            },
        );
        assert!(got.unwrap().result.accepted);

        // Answered by one that released its claim in between.
        std::fs::remove_file(&claim).unwrap();
        let mut answers = [None, Some(wire())].into_iter();
        let got = wait_control(
            &claim,
            Duration::ZERO,
            None,
            LONG,
            || Ok(()),
            || Ok(answers.next().flatten()),
        );
        assert!(got.unwrap().result.accepted);

        // Still there to be claimed: nothing is proven.
        let got = wait_control(
            &claim,
            Duration::ZERO,
            None,
            LONG,
            || bail!("read-only"),
            || Ok(None),
        );
        assert_eq!(got.unwrap_err().code, Code::Unknown);

        // A Host answers and then dies. Its answer still counts.
        std::fs::write(&claim, r#"{"pid":2147483647}"#).unwrap();
        let mut answers = [None, Some(wire())].into_iter();
        let got = wait_control(
            &claim,
            LONG,
            None,
            LONG,
            || Ok(()),
            || Ok(answers.next().flatten()),
        );
        assert!(got.unwrap().result.accepted);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A caller whose receipt was lost asks again with the same id. It must
    /// get the first answer, even a late one, and never a second run. Another
    /// step of the same operation is not that request.
    #[test]
    fn the_same_request_again_gets_the_first_answer_and_never_runs() {
        let dir = scratch("control-again");
        let say = control_request("op", ControlOp::Say);
        let mut late = control_answer(&say);
        late["cursor"] = 99.into();
        live_claim(&dir, "op.say");
        let error = control_in(&dir, &say, LONG, SOON).unwrap_err();
        assert_eq!(error.code, Code::Unknown);
        assert_eq!(files(&dir), ["op.say.claim.json"], "no second request");

        write_result(&dir, "op.say", late);
        for _ in 0..2 {
            let got = control_in(&dir, &say, SOON, SOON).unwrap();
            assert_eq!(got.cursor, Some(99));
        }
        assert_eq!(files(&dir), ["op.say.claim.json", "op.say.result.json"]);

        let mut other = say.clone();
        other.session_id = "s2".into();
        let error = control_in(&dir, &other, SOON, SOON).unwrap_err();
        assert_eq!(error.code, Code::OpConflict);

        let stop = control_request("op", ControlOp::Stop);
        let reply = control_answer(&stop);
        let worker = host(&dir, move |_| reply);
        let got = control_in(&dir, &stop, LONG, LONG).unwrap();
        worker.join().unwrap();
        assert_eq!(got.running, Some(false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A yes without the state behind it, or an answer to something else, is
    /// not proof. Nor is a refusal that also says the message was accepted.
    #[test]
    fn an_answer_that_does_not_prove_itself_is_unknown() {
        use ControlOp::{Redirect, Say, State, Stop};
        let judged = |op, change: serde_json::Value| {
            let request = control_request("op", op);
            let mut reply = control_answer(&request);
            for (key, value) in change.as_object().unwrap() {
                reply[key] = value.clone();
            }
            judge(&request, serde_json::from_value(reply).unwrap())
        };
        for op in [State, Say, Stop, Redirect] {
            assert!(judged(op, serde_json::json!({})).is_ok(), "{op:?}");
        }
        for (op, change) in [
            (Say, serde_json::json!({"accepted":false})),
            (Redirect, serde_json::json!({"accepted":false})),
            (Stop, serde_json::json!({"running":true})),
            (Stop, serde_json::json!({"running":null})),
            (Stop, serde_json::json!({"queueRemaining":1})),
            (Stop, serde_json::json!({"queueRemaining":null})),
            (Say, serde_json::json!({"id":"other"})),
            (Say, serde_json::json!({"sessionId":"s2"})),
            (Say, serde_json::json!({"op":"stop"})),
            (Say, serde_json::json!({"op":null})),
            (
                Say,
                serde_json::json!({"ok":false,"accepted":false,"code":null}),
            ),
            (
                Say,
                serde_json::json!({"ok":false,"accepted":false,"code":"new_one"}),
            ),
            (Say, serde_json::json!({"ok":false,"code":"busy"})),
        ] {
            let error = judged(op, change.clone()).unwrap_err();
            assert_eq!(error.code, Code::Unknown, "{op:?} {change}");
        }
        let dir = scratch("control-nonsense");
        let request = control_request("op", Stop);
        let worker = host(&dir, |_| serde_json::json!({"ok":true}));
        let error = control_in(&dir, &request, LONG, LONG).unwrap_err();
        worker.join().unwrap();
        assert_eq!(error.code, Code::Unknown);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `None` is the Host not knowing. Read as false, zero or none, it would
    /// report a Session as stopped, or its background work as finished.
    #[test]
    fn what_the_host_does_not_know_stays_unknown() {
        let request = control_request("op", ControlOp::State);
        for drop in [false, true] {
            let mut reply = control_answer(&request);
            for key in [
                "interrupted",
                "cursor",
                "running",
                "active",
                "queueRemaining",
                "activity",
            ] {
                if drop {
                    reply.as_object_mut().unwrap().remove(key);
                } else {
                    reply[key] = serde_json::Value::Null;
                }
            }
            let got = judge(&request, serde_json::from_value(reply).unwrap()).unwrap();
            assert_eq!(got.interrupted, None);
            assert_eq!(got.cursor, None);
            assert_eq!(got.running, None);
            assert_eq!(got.active, None);
            assert_eq!(got.queue_remaining, None);
            assert_eq!(got.activity, None);
        }
        let mut reply = control_answer(&request);
        reply["interrupted"] = false.into();
        let got = judge(&request, serde_json::from_value(reply).unwrap()).unwrap();
        assert_eq!(got.interrupted, Some(false));
        assert_eq!(got.activity, Some(Vec::new()));
    }

    /// A redirect can stop the Session and then not send. The caller has to
    /// report both, so the state comes with the refusal.
    #[test]
    fn a_refusal_after_the_stop_keeps_what_the_session_is_now() {
        let request = control_request("op", ControlOp::Redirect);
        for code in [
            Code::Leftover,
            Code::Raced,
            Code::Waiting,
            Code::WakeFailed,
            Code::StopTimeout,
            Code::QueuePending,
            Code::HostArchived,
            Code::Unknown,
        ] {
            let mut reply = control_answer(&request);
            reply["ok"] = false.into();
            reply["accepted"] = false.into();
            reply["code"] = serde_json::to_value(code).unwrap();
            reply["error"] = "why".into();
            reply["interrupted"] = true.into();
            reply["running"] = false.into();
            reply["queueRemoved"] = 2.into();
            reply["activity"] = serde_json::json!([{"kind":"job","count":1}]);
            let error = judge(&request, serde_json::from_value(reply).unwrap()).unwrap_err();
            assert_eq!(error.code, code);
            assert_eq!(error.error, "why");
            let result = error.result.unwrap();
            assert_eq!(result.interrupted, Some(true));
            assert_eq!(result.running, Some(false));
            assert_eq!(result.queue_removed, 2);
            assert_eq!(result.activity.unwrap()[0]["kind"], "job");
        }
    }

    /// The old turn was cut off and a new one runs: `interrupted` alone must
    /// never pass for stopped, whether the Host says no or wrongly says yes.
    #[test]
    fn an_interrupted_session_that_runs_again_is_not_stopped() {
        let request = control_request("op", ControlOp::Stop);
        for (ok, code, want) in [
            (false, "stop_timeout".into(), Code::StopTimeout),
            (true, serde_json::Value::Null, Code::Unknown),
        ] {
            let mut reply = control_answer(&request);
            reply["ok"] = ok.into();
            reply["code"] = code;
            reply["interrupted"] = true.into();
            reply["running"] = true.into();
            let error = judge(&request, serde_json::from_value(reply).unwrap()).unwrap_err();
            assert_eq!(error.code, want);
            let result = error.result.unwrap();
            assert_eq!(result.interrupted, Some(true));
            assert_eq!(result.running, Some(true));
        }
    }

    /// The plugin is not compiled against `Code`. A name this side does not
    /// know turns a plain refusal into an unknown outcome.
    #[test]
    fn every_code_the_plugin_gives_is_one_of_ours() {
        let plugin = include_str!("dsh_plugin.mjs");
        let named = |before: &str| {
            plugin
                .split(before)
                .skip(1)
                .map(|rest| rest.trim_start())
                .filter_map(|rest| {
                    rest.strip_prefix('"')?
                        .split_once('"')
                        .map(|(code, _)| code)
                })
                .collect::<Vec<_>>()
        };
        let mut codes = named("new Refusal(");
        codes.extend(named("ensureIdle(state,"));
        for code in ["busy", "raced", "leftover", "stop_timeout", "unknown"] {
            assert!(codes.contains(&code), "{code} not found in {codes:?}");
        }
        for code in codes {
            let known: Result<Code, _> = serde_json::from_value(code.into());
            assert!(known.is_ok(), "{code}");
        }
    }

    #[test]
    fn a_bad_control_request_never_reaches_the_directory() {
        let dir = scratch("control-bad");
        let good = control_request("op", ControlOp::Say);
        let mut escape = good.clone();
        escape.id = "../op".into();
        let mut blank = good.clone();
        blank.text = Some("  ".into());
        let mut silent = good.clone();
        silent.text = None;
        let mut nobody = good.clone();
        nobody.session_id.clear();
        let mut talking = good;
        talking.op = ControlOp::Stop;
        for bad in [escape, blank, silent, nobody, talking] {
            let error = control_in(&dir, &bad, LONG, LONG).unwrap_err();
            assert_eq!(error.code, Code::BadRequest, "{bad:?}");
        }
        assert!(files(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A request left by a process that died holds the message, so it goes
    /// soon. The proof that one ran has to outlive any retry of it.
    #[test]
    fn old_messages_are_swept_long_before_the_proof_they_ran() {
        let dir = scratch("control-sweep");
        for name in ["a.say.json", "a.say.claim.json", "a.say.result.json"] {
            std::fs::write(dir.join(name), "{}").unwrap();
        }
        let now = std::time::SystemTime::now();
        sweep_control(&dir, now + Duration::from_secs(60));
        assert_eq!(files(&dir).len(), 3);
        sweep_control(&dir, now + Duration::from_secs(2 * 60 * 60));
        assert_eq!(files(&dir), ["a.say.claim.json", "a.say.result.json"]);
        sweep_control(&dir, now + CONTROL_KEEP + Duration::from_secs(60));
        assert!(files(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The two sides are written in two languages, and each one's own tests
    /// would pass if their file formats drifted apart. This one puts the real
    /// plugin, in a process of its own, across the real files from this side.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_real_plugin_and_this_side_agree() {
        const HOST: &str = r#"
import { appendFileSync } from "node:fs"
const { apply } = await import("./plugin.mjs")
const agent = { status: "idle" }
const listeners = []
const on = (name, f) => { if (name === "session/event") listeners.push(f); return () => {} }
const end = (kind) => {
  agent.status = "idle"
  for (const f of listeners) f({ header: { id: "s1" } }, { type: "turn/end", data: { reason: { kind } } })
}
const controller = {
  state: async () => ({ cursor: 5, active: true, running: agent.status === "running", queue: [], pendingInput: [] }),
  updateQueue: async () => { throw new Error("not expected") },
  cancel: async () => { appendFileSync("calls", "cancel\n"); if (agent.status === "running") setTimeout(() => end("aborted"), 30) },
  wait: async () => {
    while (agent.status === "running") await new Promise((r) => setTimeout(r, 5))
    return { reason: "idle" }
  },
  prompt: async ({ requestId, content }) => {
    appendFileSync("calls", `${requestId} ${content[0].text}\n`)
    if (content[0].text === "hang") return new Promise(() => {})
    agent.status = "running"
    return { accepted: true }
  },
}
const scope = {
  sessionController: controller, on, effect: (f) => f(),
  get: () => ({ archivedSessionIds: [] }),
  events: { dispatch: () => [() => {}] }, waterfall: async () => [],
}
apply({
  agents: { list: () => [], get: (id) => (id === "s1" ? agent : undefined) }, on, effect() {},
  inject: (services, callback) => services[0] === "sessionController" && callback(scope),
})
setInterval(() => {}, 1000)
"#;
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = scratch("real-plugin");
        let dir = root.join("control");
        let mut plugin = include_str!("dsh_plugin.mjs").to_owned();
        for (name, path) in [
            ("__HOOK_EXE__", "no-such-program"),
            ("__TRANSCRIPTS__", "transcripts"),
            ("__VIEWING__", "viewing"),
            ("__DISPATCH__", "dispatch"),
            ("__CONTROL__", "control"),
            ("__JUMP__", "jump.json"),
        ] {
            plugin = plugin.replace(name, &serde_json::to_string(&root.join(path)).unwrap());
        }
        std::fs::write(root.join("plugin.mjs"), plugin).unwrap();
        std::fs::write(root.join("host.mjs"), HOST).unwrap();
        let mut node = Kill(
            std::process::Command::new("node")
                .arg("host.mjs")
                .current_dir(&root)
                .env("HOME", &root)
                .env("DSH_HOME", &root)
                .env("AGENT_OFFICE_SOCKET", root.join("no.sock"))
                .spawn()
                .unwrap(),
        );
        let ask = |id: &str, op| control_in(&dir, &control_request(id, op), LONG, LONG);

        let state = ask("op-1", ControlOp::State).unwrap();
        assert_eq!((state.running, state.cursor), (Some(false), Some(5)));
        assert_eq!(state.activity, Some(Vec::new()));
        assert!(ask("op-1", ControlOp::Say).unwrap().accepted);
        assert!(ask("op-1", ControlOp::Say).unwrap().accepted, "replayed");
        let busy = ask("op-2", ControlOp::Say).unwrap_err();
        assert_eq!(busy.code, Code::Busy);
        assert_eq!(busy.result.unwrap().running, Some(true));
        let moved = ask("op-3", ControlOp::Redirect).unwrap();
        assert_eq!((moved.accepted, moved.interrupted), (true, Some(true)));
        let stopped = ask("op-4", ControlOp::Stop).unwrap();
        assert_eq!(
            (stopped.running, stopped.interrupted),
            (Some(false), Some(true))
        );

        // It claims the request, hands the message to DSH, and dies there.
        let killed = std::thread::scope(|scope| {
            let asked = scope.spawn(|| {
                let mut request = control_request("op-5", ControlOp::Say);
                request.text = Some("hang".into());
                control_in(&dir, &request, LONG, CONTROL_RUN)
            });
            let calls = || std::fs::read_to_string(root.join("calls")).unwrap_or_default();
            let started = Instant::now();
            while !calls().contains("hang") && started.elapsed() < LONG {
                std::thread::sleep(POLL);
            }
            node.0.kill().unwrap();
            node.0.wait().unwrap();
            let at = Instant::now();
            let got = asked.join().unwrap();
            assert!(at.elapsed() < LONG, "its death is seen, not waited out");
            got
        });
        assert_eq!(killed.unwrap_err().code, Code::Unknown);
        assert_eq!(
            std::fs::read_to_string(root.join("calls")).unwrap(),
            "agent-office-op-1 改成这样\ncancel\nagent-office-op-3 改成这样\ncancel\nagent-office-op-5 hang\n"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
