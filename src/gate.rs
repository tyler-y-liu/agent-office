//! The PM's two-hour stop, held by the hook rather than left to the PM. A
//! PM is woken by every helper that hands back, so a stop written only in its
//! brief ran on: the home-core rebuild went 29 hours without asking once.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::roles::Role;
use crate::tasks::extract;
use crate::timer::TASK_LIMIT;

/// Time a stopped PM still has to tell running helpers to wrap up.
const WRAP_UP: Duration = Duration::from_secs(10 * 60);

/// Why a top-level PM's tool call must not run: it hands out work and the
/// owner has not spoken for [`TASK_LIMIT`]. `None` lets it through, and so
/// does anything unreadable: a hook must never wedge a session.
pub fn refusal(payload: &Value, now: SystemTime) -> Option<String> {
    if payload["hook_event_name"] != "PreToolUse" || payload.get("agent_id").is_some() {
        return None;
    }
    let tool = payload["tool_name"].as_str()?;
    let grace = match tool {
        "Agent" | "Task" => Duration::ZERO,
        // How a stopping PM tells its helpers to wrap up.
        "SendMessage" => WRAP_UP,
        _ => return None,
    };
    let path = Path::new(payload["transcript_path"].as_str()?);
    if extract::role_at(path) != Some(Role::Pm) {
        return None;
    }
    let quiet = now.duration_since(last_owner_prompt(path)?).ok()?;
    if quiet < TASK_LIMIT + grace {
        return None;
    }
    let hours = TASK_LIMIT.as_secs() / 3600;
    Some(crate::tr!(
        "需求方已经 {hours} 小时没发话，按 PM 规则该停了：不再派活，只让在跑的角色收尾（10 分钟后连消息也发不出），报进度、剩余和预计时间，然后结束本轮，等需求方回复后再继续。",
        "The requester has not spoken for {hours} hours, so the PM rules say stop: hand out no more work, only tell running roles to wrap up (after 10 minutes not even messages go out), report progress, what is left and an estimate, then end the turn and wait for their reply."
    ))
}

/// When the owner last typed a prompt: helpers' hand-backs and task
/// notifications are turns too, but only a person's restarts the clock.
fn last_owner_prompt(path: &Path) -> Option<SystemTime> {
    let f = std::fs::File::open(path).ok()?;
    let mut last = None;
    for line in BufReader::new(f).split(b'\n').map_while(Result::ok) {
        // Most lines are tool output; skip them before parsing.
        if !contains(&line, br#""kind":"human""#) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        // A prompt typed mid-turn is written only as a queued command.
        let queued = &v["attachment"];
        if v["type"] == "user" && v["origin"]["kind"] == "human" {
            last = extract::line_time(&v).or(last);
        } else if v["type"] == "attachment" && queued["origin"]["kind"] == "human" {
            last = extract::line_time(queued).or(extract::line_time(&v)).or(last);
        }
    }
    last
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const PM_HEAD: &str = r#"{"type":"user","origin":{"kind":"human"},"timestamp":"2026-12-01T01:00:00Z","message":{"role":"user","content":"[office:pm] 角色：项目经理\n\n任务：重构"}}"#;

    fn at(hms: &str) -> SystemTime {
        extract::line_time(&json!({ "timestamp": format!("2026-12-01T{hms}Z") })).unwrap()
    }

    fn transcript(lines: &[&str]) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ao-gate-{}-{n}.jsonl", std::process::id()));
        let mut f = std::fs::File::create(&path).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        path
    }

    fn call(f: &Path, tool: &str) -> Value {
        json!({
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "transcript_path": f,
        })
    }

    /// A hand-back wakes the PM like a prompt does; counted as the owner, it
    /// would keep the clock young for ever, as it did through the rebuild.
    #[test]
    fn only_the_owner_restarts_the_clock() {
        let handback = r#"{"type":"user","isMeta":true,"origin":{"kind":"peer"},"timestamp":"2026-12-01T02:50:00Z","message":{"role":"user","content":"Another Claude session sent a message"}}"#;
        let f = transcript(&[PM_HEAD, handback]);
        assert!(refusal(&call(&f, "Agent"), at("02:59:00")).is_none());
        assert!(refusal(&call(&f, "Agent"), at("03:00:00")).is_some());
        let owner = r#"{"type":"user","origin":{"kind":"human"},"timestamp":"2026-12-01T03:05:00Z","message":{"role":"user","content":"继续"}}"#;
        let f = transcript(&[PM_HEAD, handback, owner]);
        assert!(refusal(&call(&f, "Agent"), at("04:00:00")).is_none());
        // Typed while the PM was still working: no user line is written.
        let queued = r#"{"type":"attachment","attachment":{"type":"queued_command","prompt":"继续","origin":{"kind":"human"},"timestamp":"2026-12-01T03:05:00Z"},"timestamp":"2026-12-01T03:05:01Z"}"#;
        let f = transcript(&[PM_HEAD, handback, queued]);
        assert!(refusal(&call(&f, "Agent"), at("04:00:00")).is_none());
    }

    /// The stop itself asks the PM to tell running helpers to wrap up.
    #[test]
    fn a_stopped_pm_may_still_message_helpers_for_ten_minutes() {
        let f = transcript(&[PM_HEAD]);
        assert!(refusal(&call(&f, "SendMessage"), at("03:09:00")).is_none());
        assert!(refusal(&call(&f, "SendMessage"), at("03:10:00")).is_some());
        assert!(refusal(&call(&f, "TaskStop"), at("09:00:00")).is_none());
        assert!(refusal(&call(&f, "Bash"), at("09:00:00")).is_none());
    }

    /// A plain session from the page starts with the task as typed, no
    /// marker: however long its owner is away, it is no PM and is never held.
    #[test]
    fn a_plain_session_is_never_held() {
        let plain = r#"{"type":"user","origin":{"kind":"human"},"timestamp":"2026-12-01T01:00:00Z","message":{"role":"user","content":"只回复 ok，不要做任何改动"}}"#;
        let f = transcript(&[plain]);
        assert_eq!(extract::role_at(&f), None);
        for tool in ["Agent", "Task", "SendMessage"] {
            assert!(refusal(&call(&f, tool), at("09:00:00")).is_none(), "{tool}");
        }
    }

    /// Only a PM is held: any other long session, a helper's own calls, and
    /// a transcript it cannot read go on as before.
    #[test]
    fn everyone_else_is_left_alone() {
        let plain = PM_HEAD.replace("[office:pm] ", "");
        let f = transcript(&[&plain]);
        assert!(refusal(&call(&f, "Agent"), at("09:00:00")).is_none());
        let f = transcript(&[PM_HEAD]);
        let mut helper = call(&f, "Agent");
        helper["agent_id"] = json!("a123");
        assert!(refusal(&helper, at("09:00:00")).is_none());
        let gone = json!({"hook_event_name": "PreToolUse", "tool_name": "Agent", "transcript_path": "/nonexistent"});
        assert!(refusal(&gone, at("09:00:00")).is_none());
    }
}
