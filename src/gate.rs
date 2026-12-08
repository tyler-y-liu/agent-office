//! The PM's brakes on rework loops, held by the hook rather than left to the
//! PM. A PM is woken by every helper that hands back, so a stop written only
//! in its brief ran on: the home-core rebuild went 29 hours without asking
//! once, one backend helper continued 63 times. Time is no brake: a stop at
//! two hours also cut real work short and left it idle all night, while the
//! waste was retesting the same thing again and again.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::roles::Role;
use crate::tasks::extract;

/// Verification rounds (QA and review on one version count as one) a PM may
/// run before the owner speaks again: one first pass, the brief's two rework
/// rounds, and one to spare for a second item.
const VERIFY_ROUNDS: usize = 4;
/// Continuations of one helper before the owner speaks again, as the brief
/// says. New work goes to a fresh helper: one fed every stage of a rebuild
/// carried the whole of it in its context.
const CONTINUATIONS: usize = 3;

/// Checkers sent out this close together check one version: QA and review
/// in parallel, two QA helpers, or an answer to a checker's question.
const ROUND_SPAN: Duration = Duration::from_secs(10 * 60);

const CHECKERS: [&str; 2] = ["office-qa", "office-reviewer"];

/// Why a top-level PM's tool call must not run: it would start another
/// verification round, or continue one helper once more, without the owner
/// having spoken since the cap was reached. `None` lets it through, and so
/// does anything unreadable: a hook must never wedge a session.
pub fn refusal(payload: &Value, now: SystemTime) -> Option<String> {
    if payload["hook_event_name"] != "PreToolUse" || payload.get("agent_id").is_some() {
        return None;
    }
    let input = &payload["tool_input"];
    let tool = payload["tool_name"].as_str()?;
    if !matches!(tool, "Agent" | "Task" | "SendMessage") {
        return None;
    }
    let path = Path::new(payload["transcript_path"].as_str()?);
    if extract::role_at(path) != Some(Role::Pm) {
        return None;
    }
    let log = since_owner(path, payload["tool_use_id"].as_str())?;
    let target = match tool {
        "SendMessage" => {
            let to = log.key(input["to"].as_str()?);
            if log.sent.get(to).copied().unwrap_or(0) >= CONTINUATIONS {
                return Some(crate::tr!(
                    "这个角色在需求方上次发话后已续派 {CONTINUATIONS} 次，不再续派它。新的一段活：用 Agent 新派一个角色，只带它要的背景。同一处还在返工：换做法、缩范围或撤回，或者停下报进度和剩余，等需求方回复。要停掉它用 TaskStop。",
                    "This role has been continued {CONTINUATIONS} times since the requester last spoke; do not continue it again. For a new piece of work, start a fresh role with the Agent tool and only the context it needs. If the same area is still being reworked, change the approach, cut the scope or back out, or stop and report progress and what is left, then wait for the reply. Use TaskStop to stop it."
                ));
            }
            log.kind.get(to).map(String::as_str)
        }
        _ => input["subagent_type"].as_str(),
    };
    if !CHECKERS.contains(&target?) || log.rounds < VERIFY_ROUNDS {
        return None;
    }
    let started = now.duration_since(log.round_at?).unwrap_or_default();
    if started < ROUND_SPAN {
        return None;
    }
    Some(crate::tr!(
        "需求方上次发话后已经验证了 {VERIFY_ROUNDS} 轮，按 PM 规则不再复测：别的「必须修」记下来，停下报进度、剩余和还没过的问题，结束本轮，等需求方回复后再继续。没有验证的改动不要算通过。",
        "{VERIFY_ROUNDS} verification rounds have run since the requester last spoke, so the PM rules say no more retests: write the remaining must-fixes down, report progress, what is left and what still fails, then end the turn and wait for the reply. Do not count unverified changes as passing."
    ))
}

/// What the PM handed out since the owner last typed a prompt: helpers'
/// hand-backs are turns too, but only a person's restarts the count.
#[derive(Default)]
struct Since {
    /// Verification rounds, and when the last one started.
    rounds: usize,
    round_at: Option<SystemTime>,
    /// Messages to each helper, by agent id.
    sent: HashMap<String, usize>,
    /// Each helper's role, by agent id, from the whole session: a helper
    /// started before the owner spoke can still be continued after.
    kind: HashMap<String, String>,
    /// Agent ids by the names the PM gave helpers, which it may write instead.
    named: HashMap<String, String>,
}

impl Since {
    fn key<'a>(&'a self, to: &'a str) -> &'a str {
        self.named.get(to).map_or(to, String::as_str)
    }

    fn check(&mut self, at: Option<SystemTime>) {
        let same = matches!((self.round_at, at), (Some(last), Some(at))
            if at.duration_since(last).unwrap_or_default() < ROUND_SPAN);
        if !same {
            self.rounds += 1;
            self.round_at = at;
        }
    }
}

fn since_owner(path: &Path, current: Option<&str>) -> Option<Since> {
    let f = std::fs::File::open(path).ok()?;
    let mut s = Since::default();
    // The role and name each Agent call asked for, until its result names
    // the helper.
    let mut asked: HashMap<String, (String, Option<String>)> = HashMap::new();
    for line in BufReader::new(f).split(b'\n').map_while(Result::ok) {
        // Most lines are tool output; skip them before parsing.
        let owner = contains(&line, br#""kind":"human""#);
        if !owner
            && !contains(&line, br#""type":"tool_use""#)
            && !contains(&line, br#""agentId""#)
        {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        // A prompt typed mid-turn is written only as a queued command.
        if (v["type"] == "user" && v["origin"]["kind"] == "human")
            || (v["type"] == "attachment" && v["attachment"]["origin"]["kind"] == "human")
        {
            s.rounds = 0;
            s.round_at = None;
            s.sent.clear();
            continue;
        }
        if let Some(agent) = v["toolUseResult"]["agentId"].as_str() {
            let ids = v["message"]["content"].as_array().into_iter().flatten();
            let call = ids.filter_map(|b| asked.remove(b["tool_use_id"].as_str()?)).next();
            if let Some((role, name)) = call {
                s.kind.insert(agent.to_owned(), role);
                if let Some(name) = name {
                    s.named.insert(name, agent.to_owned());
                }
            }
            continue;
        }
        // Only the PM's own calls: the request copies Claude Code writes
        // carry the same calls again and would count each twice.
        if v["type"] != "assistant" {
            continue;
        }
        let Some(blocks) = v["message"]["content"].as_array() else {
            continue;
        };
        let at = extract::line_time(&v);
        for b in blocks {
            // The call being asked about may already be written.
            if b["type"] != "tool_use" || b["id"].as_str() == current {
                continue;
            }
            let input = &b["input"];
            let role = match b["name"].as_str() {
                Some("Agent" | "Task") => {
                    let role = input["subagent_type"].as_str().unwrap_or_default();
                    if let Some(id) = b["id"].as_str() {
                        let name = input["name"].as_str().map(str::to_owned);
                        asked.insert(id.to_owned(), (role.to_owned(), name));
                    }
                    Some(role.to_owned())
                }
                Some("SendMessage") => {
                    let to = s.key(input["to"].as_str().unwrap_or_default()).to_owned();
                    *s.sent.entry(to.clone()).or_default() += 1;
                    s.kind.get(&to).cloned()
                }
                _ => None,
            };
            if role.is_some_and(|r| CHECKERS.contains(&r.as_str())) {
                s.check(at);
            }
        }
    }
    Some(s)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const PM_HEAD: &str = r#"{"type":"user","origin":{"kind":"human"},"timestamp":"2026-12-01T00:00:00Z","message":{"role":"user","content":"[office:pm] 角色：项目经理\n\n任务：重构"}}"#;

    fn ts(hm: &str) -> String {
        format!("2026-12-01T{hm}:00Z")
    }

    fn at(hm: &str) -> SystemTime {
        extract::line_time(&json!({ "timestamp": ts(hm) })).unwrap()
    }

    fn owner(hm: &str) -> String {
        json!({"type":"user","origin":{"kind":"human"},"timestamp":ts(hm),
            "message":{"role":"user","content":"继续"}})
        .to_string()
    }

    fn transcript(lines: &[String]) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ao-gate-{}-{n}.jsonl", std::process::id()));
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{PM_HEAD}").unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        path
    }

    /// The PM dispatching `role` at `hm`, and the helper `agent` it got.
    fn spawn(hm: &str, role: &str, agent: &str, name: Option<&str>) -> [String; 2] {
        let id = format!("call-{agent}");
        let mut input = json!({ "subagent_type": role });
        if let Some(name) = name {
            input["name"] = json!(name);
        }
        [
            json!({"type":"assistant","timestamp":ts(hm),"message":{"content":[
                {"type":"tool_use","id":id,"name":"Agent","input":input}]}})
            .to_string(),
            json!({"type":"user","timestamp":ts(hm),
                "toolUseResult":{"status":"async_launched","agentId":agent},
                "message":{"content":[{"type":"tool_result","tool_use_id":id}]}})
            .to_string(),
        ]
    }

    fn message(hm: &str, to: &str) -> String {
        json!({"type":"assistant","timestamp":ts(hm),"message":{"content":[
            {"type":"tool_use","id":"m","name":"SendMessage","input":{"to":to}}]}})
        .to_string()
    }

    /// QA and review on one version, as the PM sends them: in parallel,
    /// an hour after the last round.
    fn round(n: usize) -> Vec<String> {
        let hm = format!("{:02}:00", n + 1);
        let mut out = Vec::new();
        out.extend(spawn(&hm, "office-qa", &format!("aq{n}"), None));
        out.extend(spawn(&hm, "office-reviewer", &format!("ar{n}"), None));
        out
    }

    fn call(f: &Path, tool: &str, input: Value) -> Value {
        json!({
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": input,
            "tool_use_id": "now",
            "transcript_path": f,
        })
    }

    fn agent(f: &Path, role: &str, hm: &str) -> Option<String> {
        refusal(&call(f, "Agent", json!({ "subagent_type": role })), at(hm))
    }

    fn send(f: &Path, to: &str, hm: &str) -> Option<String> {
        refusal(&call(f, "SendMessage", json!({ "to": to })), at(hm))
    }

    /// The waste was the same retest run again and again; four rounds is a
    /// first pass, two reworks and one to spare, then the owner decides.
    #[test]
    fn a_fifth_verification_round_waits_for_the_owner() {
        let mut lines: Vec<String> = (0..3).flat_map(round).collect();
        let f = transcript(&lines);
        assert!(agent(&f, "office-qa", "04:00").is_none(), "the fourth round");
        lines.extend(round(3));
        let f = transcript(&lines);
        assert!(agent(&f, "office-qa", "05:00").is_some());
        assert!(agent(&f, "office-reviewer", "05:00").is_some());
        // Retesting by continuing the same checker is a round as well.
        assert!(send(&f, "aq0", "05:00").is_some());
        lines.push(owner("05:30"));
        let f = transcript(&lines);
        assert!(agent(&f, "office-qa", "06:00").is_none(), "the owner restarts the count");
    }

    /// Checkers sent out together check one version: two QA helpers, the
    /// reviewer beside them, an answer to one's question, or a note to one
    /// still running are all the same round, not four.
    #[test]
    fn checkers_sent_together_are_one_round() {
        let mut lines: Vec<String> = (0..3).flat_map(round).collect();
        lines.extend(spawn("04:00", "office-qa", "front", None));
        lines.extend(spawn("04:01", "office-qa", "back", None));
        lines.push(message("04:03", "front"));
        let f = transcript(&lines);
        assert!(agent(&f, "office-reviewer", "04:04").is_none());
        assert!(send(&f, "back", "04:08").is_none());
        assert!(send(&f, "back", "04:20").is_some(), "later, it is a retest");
    }

    /// Long work is not waste: building goes on however long it takes, and
    /// a quiet owner is no reason to stop, as the two-hour stop did.
    #[test]
    fn building_is_never_held_for_time_or_for_verifying() {
        let mut lines: Vec<String> = (0..4).flat_map(round).collect();
        for n in 0..20 {
            lines.extend(spawn("06:00", "office-backend", &format!("ab{n}"), None));
        }
        let f = transcript(&lines);
        for role in ["office-backend", "office-frontend", "office-architect"] {
            assert!(agent(&f, role, "23:00").is_none(), "{role}");
        }
    }

    /// One helper continued 63 times ran 31 hours: the fourth continuation
    /// waits for the owner, other helpers and stopping it do not.
    #[test]
    fn a_fourth_continuation_of_one_helper_waits_for_the_owner() {
        let mut lines = spawn("01:00", "office-backend", "ab", None).to_vec();
        lines.extend(["02:00", "03:00", "04:00"].map(|hm| message(hm, "ab")));
        let f = transcript(&lines);
        assert!(send(&f, "ab", "05:00").is_some());
        assert!(send(&f, "other", "05:00").is_none());
        let stop = call(&f, "TaskStop", json!({ "task_id": "ab" }));
        assert!(refusal(&stop, at("05:00")).is_none());
        lines.push(owner("05:30"));
        lines.push(message("06:00", "ab"));
        let f = transcript(&lines);
        assert!(send(&f, "ab", "07:00").is_none(), "the owner restarts the count");
    }

    /// Claude Code also writes each request it sends, the PM's calls in it:
    /// counted, two real continuations looked like four and the third was
    /// refused in a real session.
    #[test]
    fn request_copies_are_not_the_pm_calling() {
        let mut lines = spawn("01:00", "office-backend", "ab", None).to_vec();
        for hm in ["02:00", "03:00"] {
            let sent = message(hm, "ab");
            lines.push(sent.replace(r#""type":"assistant""#, r#""type":"api-request-blob""#));
            lines.push(sent);
        }
        let f = transcript(&lines);
        assert!(send(&f, "ab", "04:00").is_none(), "the third continuation");
    }

    /// A helper may be continued by the name the PM gave it as well as by
    /// its id: both are the same helper, its continuations and its retests.
    #[test]
    fn a_named_helper_is_counted_by_name_and_id() {
        let mut lines = spawn("01:00", "office-qa", "aq", Some("qa")).to_vec();
        lines.extend([message("02:00", "qa"), message("03:00", "aq"), message("04:00", "qa")]);
        let f = transcript(&lines);
        assert!(send(&f, "aq", "05:00").is_some(), "three continuations, by either key");
        lines.push(owner("05:30"));
        lines.extend(round(5));
        lines.extend(round(6));
        lines.extend([message("09:00", "qa"), message("10:00", "aq")]);
        let f = transcript(&lines);
        assert!(send(&f, "qa", "11:00").is_some(), "retests by name are rounds");
    }

    /// The call asked about is often already written, alongside the parallel
    /// one: counting it would make the fourth round look like a fifth.
    #[test]
    fn the_call_itself_is_not_counted() {
        let mut lines: Vec<String> = (0..3).flat_map(round).collect();
        lines.push(
            json!({"type":"assistant","timestamp":ts("04:00"),"message":{"content":[
                {"type":"tool_use","id":"now","name":"Agent","input":{"subagent_type":"office-qa"}}]}})
            .to_string(),
        );
        let f = transcript(&lines);
        assert!(agent(&f, "office-qa", "04:00").is_none());
    }

    /// A prompt typed while the PM works is written only as a queued
    /// command; it is still the owner speaking.
    #[test]
    fn a_queued_prompt_is_the_owner_too() {
        let mut lines: Vec<String> = (0..4).flat_map(round).collect();
        lines.push(r#"{"type":"attachment","attachment":{"type":"queued_command","prompt":"继续","origin":{"kind":"human"}},"timestamp":"2026-12-01T05:30:00Z"}"#.to_owned());
        let f = transcript(&lines);
        assert!(agent(&f, "office-qa", "06:00").is_none());
    }

    /// Only a PM is held: any other session, a helper's own calls, and a
    /// transcript it cannot read go on as before.
    #[test]
    fn everyone_else_is_left_alone() {
        let lines: Vec<String> = (0..4).flat_map(round).collect();
        let f = transcript(&lines);
        let plain = std::fs::read_to_string(&f).unwrap().replace("[office:pm] ", "");
        std::fs::write(&f, plain).unwrap();
        assert_eq!(extract::role_at(&f), None);
        assert!(agent(&f, "office-qa", "06:00").is_none());
        let f = transcript(&lines);
        let mut helper = call(&f, "Agent", json!({ "subagent_type": "office-qa" }));
        helper["agent_id"] = json!("a123");
        assert!(refusal(&helper, at("06:00")).is_none());
        let gone = json!({"hook_event_name": "PreToolUse", "tool_name": "Agent",
            "tool_input": {"subagent_type": "office-qa"}, "transcript_path": "/nonexistent"});
        assert!(refusal(&gone, at("06:00")).is_none());
    }
}
