//! What a Claude session is doing, from its transcript, its job file and the
//! CLI's list together: none of the three can say it alone. The window, the
//! control commands and the snapshot all ask here, so they cannot disagree.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::claude_cli::{Field, Session};
use crate::store::SessionOps;
use crate::tasks::extract::{Transcript, line_time};

/// After a start or a wake the job file says nothing is in flight for a few
/// seconds, and only then lists the subagents that came back.
const SETTLE: Duration = Duration::from_secs(10);
/// How long nothing may have been written before a subagent whose end is not
/// on record counts as not running. Some ends are never written, and one that
/// works for a while without a word is still in the job file.
const QUIET: Duration = Duration::from_secs(30);
/// How long a working session may be without a process before it counts as
/// crashed. The daemon restarts one within about thirteen seconds.
const CRASHED_AFTER: Duration = Duration::from_secs(60);
/// Past this only the end is read, and nothing can be ruled out any more.
const WHOLE: u64 = 1 << 30;
const TAIL: u64 = 16 << 20;
/// The bytes before the place reading stopped, to notice a rewritten file.
const GUARD: usize = 64;
/// Past this many sessions in memory, those not asked about for [`IDLE`] go.
/// The ones in use stay however many they are: dropped, each round would read
/// them all again. The window asks at least once a minute.
const CACHED: usize = 256;
const IDLE: Duration = Duration::from_secs(5 * 60);

/// `Unsure` is never a `No`: whatever is safe only without the thing asked
/// about must wait for a `No`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Known {
    Yes,
    No,
    #[default]
    Unsure,
}

impl Known {
    fn of(yes: bool) -> Self {
        if yes { Self::Yes } else { Self::No }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    /// A fingerprint of the text.
    pub key: String,
    pub text: String,
}

impl Text {
    pub fn new(text: &str) -> Self {
        Self {
            key: crate::tasks::memo::key(&[text]),
            text: text.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    /// When the last human message was written, in milliseconds; `None` when
    /// it could not be told.
    pub turn_key: Option<String>,
    /// Whether the main session's turn is over.
    pub ended: Known,
    /// The last reply's closing `问：` paragraph.
    pub question: Option<Text>,
    pub reply: Option<Text>,
    /// The AskUserQuestion not answered yet.
    pub ask: Option<crate::store::Ask>,
    /// The last tool call still out, as `Tool target`.
    pub tool: Option<String>,
    /// Background commands (`local_bash`) of a session that has a process.
    pub shells: Known,
    /// Subagents a wake would start again: any that is not known to have
    /// ended for good, also one that failed and runs no more.
    pub agents: Known,
    /// `agents` is only unsure as it began too short a time ago.
    pub settling: bool,
    /// Subagents at work right now, which a stop would cut off. Means nothing
    /// for a session without a process.
    pub agents_running: Known,
    /// The same from the transcript alone, which is all there is once a
    /// session is off the CLI's list.
    pub recorded_agents: Known,
    /// Whether it ever had a subagent. A `No` is a whole transcript without a
    /// trace of one, so there is none for a wake to bring back.
    pub ever_agents: Known,
    /// The subagents not known to have ended, as their ids were recorded.
    pub agent_ids: Vec<String>,
    /// When the transcript was last written, in Unix milliseconds.
    pub last_write: Option<u64>,
    /// How much of the transcript was read, in bytes.
    pub transcript_at: Option<u64>,
}

// ── one transcript, line by line ─────────────────────────────────────────

/// What the last word on a subagent was, in one of the places it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Running,
    Ended,
    /// An ending this build does not know.
    Other,
}

/// Where a notification is written. The same one is often in all three, and
/// the later places lag behind the first.
#[derive(Debug, Clone, Copy)]
enum Place {
    Enqueued,
    Delivered,
    Removed,
}

#[derive(Debug, Clone)]
struct Agent {
    /// Per [`Place`]: how many notifications, and what happened last.
    seen: [(u32, Word); 3],
}

impl Agent {
    fn new() -> Self {
        Self {
            seen: [(0, Word::Running); 3],
        }
    }

    /// Everything is enqueued in the order it happened. Unless some other
    /// place has a notification that one lacks, its last word decides: an old
    /// notification can be delivered after the agent was started again.
    fn word(&self) -> Word {
        let [enqueued, rest @ ..] = self.seen;
        if enqueued.0 > 0 && rest.iter().all(|r| r.0 <= enqueued.0) {
            return enqueued.1;
        }
        let words = || self.seen.iter().filter(|s| s.0 > 0).map(|s| s.1);
        if words().count() == 0 || words().any(|w| w == Word::Running) {
            Word::Running
        } else if words().any(|w| w == Word::Other) {
            Word::Other
        } else {
            Word::Ended
        }
    }
}

/// What tells one human message from another. A message sent while the agent
/// worked can have two records.
#[derive(Debug, Default)]
struct Humans {
    /// User records' ids, then attachments'.
    ids: [HashSet<String>; 2],
    /// The same two, as time and text, each good for one match.
    sent: [HashSet<(u64, String)>; 2],
}

impl Humans {
    /// Whether this is a message not seen before, by the rule the bridge's
    /// `withoutTwins` shows the conversation by. Never by its text alone:
    /// people do send `继续` twice.
    fn is_new(&mut self, attached: bool, id: Option<&str>, at: u64, text: &str) -> bool {
        let (mine, other) = (usize::from(attached), usize::from(!attached));
        let repeated = attached && id.is_some_and(|id| self.ids[1].contains(id));
        let sent = (at, crate::tasks::memo::key(&[text]));
        let same_time = !repeated && self.sent[other].remove(&sent);
        let twin = same_time || id.is_some_and(|id| self.ids[other].contains(id));
        if let Some(id) = id {
            self.ids[mine].insert(id.to_owned());
        }
        if repeated || twin {
            return false;
        }
        self.sent[mine].insert(sent);
        true
    }
}

#[derive(Debug, Default)]
struct Fold {
    seen: Transcript,
    /// A human message may have been missed, until the next certain one.
    turn_lost: bool,
    turn_at: Option<u64>,
    humans: Humans,
    last_message: Option<String>,
    over: Option<bool>,
    /// Some turn was seen to end, so this CLI records it.
    records_ends: bool,
    /// `over` before a command typed in the session, which starts no turn.
    over_before_command: bool,
    /// Enqueued since the turn ended: another one is about to start.
    enqueued: u32,
    /// Calls with no result yet, as `(id, "Tool target")`.
    calls: Vec<(String, String)>,
    agents: BTreeMap<String, Agent>,
    /// The last turn ended with subagents running, and none has ended since.
    agents_pending: bool,
    /// The last turn ended so, whatever was said since. It does not prove
    /// that one still runs, but no end told since is proof by its words alone.
    left_running: bool,
    /// Any trace of a subagent at all, however it ended.
    ever_agents: bool,
    /// When the session last started, woke or was sent something.
    started: Option<u64>,
    /// Part of it was not read, or not as JSON.
    gaps: bool,
}

fn millis(t: SystemTime) -> Option<u64> {
    u64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

/// A message's text, or `None` for the answer to a tool call.
fn user_text(v: &Value) -> Option<String> {
    match v.pointer("/message/content") {
        Some(Value::Array(blocks)) => {
            if blocks.iter().any(|b| b["type"] == "tool_result") {
                return None;
            }
            let texts = blocks.iter().filter_map(|b| b["text"].as_str());
            Some(texts.collect::<Vec<_>>().join("\n"))
        }
        Some(Value::String(text)) => Some(text.clone()),
        _ => Some(String::new()),
    }
}

/// What the harness writes as the user's when a person interrupts a turn.
fn interrupted(text: &str) -> bool {
    text.trim_start().starts_with("[Request interrupted")
}

/// A subagent whose turn ended with a command of its own in the background
/// is reported `completed`, and again once the command is over and it has
/// gone on. Only the wording tells the two apart: no field does.
fn awaits_its_own(note: &str) -> bool {
    let words: Vec<_> = note.split_whitespace().map(str::to_lowercase).collect();
    words
        .join(" ")
        .contains("is waiting on its own background work")
}

/// Every `<tag>…</tag>` in `text`.
fn tags<'a>(text: &'a str, tag: &str) -> impl Iterator<Item = &'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut rest = text;
    std::iter::from_fn(move || {
        let (_, after) = rest.split_once(&open)?;
        let (body, after) = after.split_once(&close)?;
        rest = after;
        Some(body.trim())
    })
}

impl Fold {
    fn feed(&mut self, line: &[u8]) {
        if line.trim_ascii().is_empty() {
            return;
        }
        let parsed = std::str::from_utf8(line)
            .ok()
            .and_then(|text| Some((text, Kind::of(text)?)));
        let Some((text, kind)) = parsed else {
            // It could be anything, also a person's message.
            (self.gaps, self.turn_lost, self.over) = (true, true, None);
            return;
        };
        if !kind.wanted(text) {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            (self.gaps, self.turn_lost, self.over) = (true, true, None);
            return;
        };
        if v["isSidechain"] == true {
            self.ever_agents = true;
            return;
        }
        match v["type"].as_str() {
            Some("user") => self.user(&v, text),
            Some("assistant") => self.assistant(&v, text),
            Some("attachment") => self.attachment(&v, text),
            Some("queue-operation") => self.queue_operation(&v, text),
            Some("system") if v["subtype"] == "turn_duration" => {
                (self.over, self.records_ends, self.enqueued) = (Some(true), true, 0);
                let pending = &v["pendingBackgroundAgentCount"];
                self.agents_pending = !pending.is_null() && pending.as_u64() != Some(0);
                self.left_running = self.agents_pending;
                self.ever_agents |= self.agents_pending;
            }
            _ => self.seen.feed(text),
        }
    }

    fn user(&mut self, v: &Value, line: &str) {
        let at = line_time(v).and_then(millis);
        let Some(text) = user_text(v) else {
            self.seen.feed(line);
            for result in v["message"]["content"].as_array().into_iter().flatten() {
                let id = result["tool_use_id"].as_str();
                self.calls.retain(|(call, _)| Some(call.as_str()) != id);
            }
            self.agent_started(&v["toolUseResult"]);
            self.over = Some(false);
            return;
        };
        let origin = &v["origin"];
        let meta = v["isMeta"] == true;
        let person = if meta || v["isCompactSummary"] == true {
            self.seen.feed(line);
            Known::No
        } else if origin.is_null() {
            // An older record. The extractor's rule, asked with nothing from
            // an earlier message left to mistake for this one's.
            let before = self.seen.turn_started.take();
            self.seen.feed(line);
            let spoke = self.seen.turn_started.is_some();
            if !spoke {
                self.seen.turn_started = before;
            }
            if at.is_none() && !interrupted(&text) {
                Known::Unsure
            } else {
                Known::of(spoke)
            }
        } else {
            self.seen.feed(line);
            match origin["kind"].as_str() {
                Some(kind) => Known::of(kind == "human"),
                None => Known::Unsure,
            }
        };
        self.person(person, false, v["uuid"].as_str(), at, &text);
        if origin["kind"] == "task-notification" {
            self.notified(Place::Delivered, &text, at);
        }
        if meta && text.starts_with("Continue from where you left off") {
            self.started = self.started.max(at);
        }
        let words = text.trim_start();
        if words.starts_with("<command-name>") || words.starts_with("<command-message>") {
            self.over_before_command = self.over == Some(true);
            self.over = Some(false);
        } else if words.starts_with("<local-command-") {
            if self.over_before_command {
                self.over = Some(true);
            }
        } else {
            self.over = Some(interrupted(&text));
        }
    }

    fn attachment(&mut self, v: &Value, line: &str) {
        self.seen.feed(line);
        let a = &v["attachment"];
        if a["type"] != "queued_command" {
            return;
        }
        let at = line_time(v).and_then(millis);
        self.over = Some(false);
        let text = match &a["prompt"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => {
                let texts = parts.iter().filter_map(|p| p["text"].as_str());
                texts.collect::<Vec<_>>().join("\n")
            }
            _ => String::new(),
        };
        if a["commandMode"] == "task-notification" {
            self.notified(Place::Delivered, &text, at);
            return;
        }
        let person = match a["origin"]["kind"].as_str() {
            _ if v["isMeta"] == true || a["isMeta"] == true => Known::No,
            Some("human") if a["commandMode"] == "prompt" => Known::Yes,
            Some("human") | None => Known::Unsure,
            Some(_) => Known::No,
        };
        self.person(person, true, a["source_uuid"].as_str(), at, &text);
    }

    fn queue_operation(&mut self, v: &Value, line: &str) {
        self.seen.feed(line);
        let at = line_time(v).and_then(millis);
        let content = v["content"].as_str().unwrap_or_default();
        let place = if v["operation"] == "enqueue" {
            self.enqueued += 1;
            Place::Enqueued
        } else {
            self.enqueued = self.enqueued.saturating_sub(1);
            Place::Removed
        };
        self.notified(place, content, at);
    }

    fn person(
        &mut self,
        person: Known,
        attached: bool,
        id: Option<&str>,
        at: Option<u64>,
        text: &str,
    ) {
        match (person, at) {
            (Known::No, _) => {}
            (Known::Yes, Some(at)) => {
                self.started = self.started.max(Some(at));
                if self.humans.is_new(attached, id, at, text) {
                    self.turn_at = Some(at);
                    self.turn_lost = false;
                    self.last_message = Some(text.to_owned());
                }
            }
            _ => self.turn_lost = true,
        }
    }

    fn assistant(&mut self, v: &Value, line: &str) {
        // The harness's own filler after an interruption. As a reply it would
        // take the place of the question a person is still to answer.
        let filler = v["message"]["model"] == "<synthetic>"
            && v["isApiErrorMessage"] != true
            && v["message"]["content"][0]["text"] == "No response requested.";
        if !filler {
            self.seen.feed(line);
        }
        let blocks = v["message"]["content"].as_array().into_iter().flatten();
        let calls = blocks.filter(|b| b["type"] == "tool_use");
        self.ever_agents |= calls
            .clone()
            .any(|b| b["name"] == "Agent" || b["name"] == "Task");
        let ids: Vec<&str> = calls.filter_map(|b| b["id"].as_str()).collect();
        let lines = self.seen.recent_tools.iter().rev();
        let made: Vec<_> = ids
            .iter()
            .rev()
            .zip(lines)
            .map(|(id, line)| ((*id).to_owned(), line.clone()))
            .collect();
        self.calls.extend(made.into_iter().rev());
        self.over = Some(false);
    }

    /// A tool result that started a subagent, or sent one that had finished
    /// back to work.
    fn agent_started(&mut self, result: &Value) {
        let launched = result["status"] == "async_launched" || result["isAsync"] == true;
        // One that ran in the foreground has an id too, whatever tool ran it.
        self.ever_agents |=
            launched || !result["agentId"].is_null() || !result["resumedAgentId"].is_null();
        let id = result["agentId"].as_str().filter(|_| launched);
        for id in [id, result["resumedAgentId"].as_str()]
            .into_iter()
            .flatten()
        {
            let agent = self.agents.entry(id.to_owned()).or_insert_with(Agent::new);
            for seen in &mut agent.seen {
                seen.1 = Word::Running;
            }
        }
    }

    fn notified(&mut self, place: Place, text: &str, at: Option<u64>) {
        for note in tags(text, "task-notification") {
            let status = tags(note, "status").next();
            let restarted = status.is_none() && note.contains("was restarted");
            let word = match status {
                Some("completed") if awaits_its_own(note) => Word::Running,
                Some("completed" | "killed") => Word::Ended,
                None if restarted => Word::Running,
                _ => Word::Other,
            };
            if restarted {
                self.started = self.started.max(at);
            }
            self.ever_agents |= word == Word::Running;
            for id in tags(note, "task-id") {
                // Shells notify in the same form. Only a restart and a wait
                // name an agent whose launch could have been missed.
                if word == Word::Running {
                    self.agents.entry(id.to_owned()).or_insert_with(Agent::new);
                }
                if let Some(agent) = self.agents.get_mut(id) {
                    let seen = &mut agent.seen[place as usize];
                    *seen = (seen.0 + 1, word);
                    self.agents_pending &= word != Word::Ended;
                }
            }
        }
    }

    fn ended(&self) -> Known {
        match self.over {
            Some(true) if self.enqueued == 0 => Known::Yes,
            Some(false) if self.records_ends => Known::No,
            _ => Known::Unsure,
        }
    }

    fn recorded_agents(&self) -> Known {
        let any = |word| self.agents.values().any(|a| a.word() == word);
        if any(Word::Running) || self.agents_pending {
            Known::Yes
        } else if any(Word::Other)
            || self.left_running
            || self.gaps
            || self.seen.awaits_any(&["Agent", "Task"])
        {
            Known::Unsure
        } else {
            Known::No
        }
    }

    /// As if the job file had stayed the same and the transcript's time were
    /// not known.
    #[cfg(test)]
    fn turn(&self, flight: Flight, now: u64) -> Turn {
        self.turn_at(&Looks::same(flight), None, now)
    }

    /// `written` is when the transcript last was, if it still says so after
    /// the second look.
    fn turn_at(&self, looks: &Looks, written: Option<u64>, now: u64) -> Turn {
        let flight = looks.before;
        let settled = self
            .started
            .is_some_and(|at| at + SETTLE.as_millis() as u64 <= now);
        let recorded_agents = self.recorded_agents();
        let recorded_shells = self.seen.has_background_work();
        let shells = match flight {
            Flight::Is { shells, .. } if settled => shells,
            Flight::Is {
                shells: Known::Yes, ..
            } => Known::Yes,
            _ if recorded_shells => Known::Yes,
            Flight::Is {
                shells: Known::Unsure,
                ..
            } => Known::Unsure,
            _ if self.gaps => Known::Unsure,
            _ => Known::No,
        };
        let listed = looks.before.lists_agents() || looks.after.lists_agents();
        let agents_if = |settled| match (recorded_agents, flight) {
            _ if listed => Known::Yes,
            (Known::Yes, _) => Known::Yes,
            // Emptied by the stop, so it says nothing.
            (recorded, Flight::Stopped) => recorded,
            // One that waits for its own command is not listed, only the
            // command is. This holds whatever words it is reported in.
            (
                Known::No,
                Flight::Is {
                    agents: Known::No, ..
                },
            ) if settled && (shells == Known::No || !self.ever_agents) => Known::No,
            _ => Known::Unsure,
        };
        let agents = agents_if(settled);
        let settling = agents == Known::Unsure && agents_if(true) == Known::No;
        // The CLI has had time to list them, after the turn that could have
        // sent one out. How the last one ended does not matter, but one that
        // has no end on record takes more than that.
        let lists_none = |flight| {
            matches!(
                flight,
                Flight::Is {
                    agents: Known::No,
                    ..
                }
            )
        };
        let reliable = settled
            && !self.turn_lost
            && self.ended() == Known::Yes
            && lists_none(looks.before)
            && lists_none(looks.after);
        let no_end = recorded_agents == Known::Yes || self.seen.awaits_any(&["Agent", "Task"]);
        let quiet =
            looks.unchanged && written.is_some_and(|at| at + QUIET.as_millis() as u64 <= now);
        let agents_running = if listed {
            Known::Yes
        } else if reliable && (!no_end || quiet) {
            Known::No
        } else if recorded_agents == Known::Yes {
            Known::Yes
        } else {
            Known::Unsure
        };
        let reply = self.seen.reply_text.as_deref().map(str::trim);
        Turn {
            turn_key: self
                .turn_at
                .filter(|_| !self.turn_lost)
                .map(|at| at.to_string()),
            ended: self.ended(),
            question: reply.and_then(question_in).map(Text::new),
            reply: reply.map(Text::new),
            ask: self.seen.ask.clone(),
            tool: self.calls.last().map(|(_, line)| line.clone()),
            shells,
            agents,
            settling,
            agents_running,
            recorded_agents,
            ever_agents: match self.ever_agents {
                true => Known::Yes,
                false if self.gaps => Known::Unsure,
                false => Known::No,
            },
            agent_ids: self
                .agents
                .iter()
                .filter(|(_, a)| a.word() != Word::Ended)
                .map(|(id, _)| id.clone())
                .collect(),
            last_write: None,
            transcript_at: None,
        }
    }
}

/// A line's `type`, read without building the rest: most of a transcript is
/// lines nothing here looks at.
#[derive(serde::Deserialize)]
struct Kind<'a> {
    #[serde(rename = "type", borrow, default)]
    kind: Option<std::borrow::Cow<'a, str>>,
}

impl<'a> Kind<'a> {
    fn of(line: &'a str) -> Option<Self> {
        serde_json::from_str(line).ok()
    }

    fn wanted(&self, line: &str) -> bool {
        match self.kind.as_deref() {
            Some("user" | "assistant" | "queue-operation" | "agent-office" | "last-prompt") => true,
            Some("attachment") => line.contains("queued_command"),
            Some("system") => line.contains("turn_duration"),
            _ => false,
        }
    }
}

// ── the files ────────────────────────────────────────────────────────────

/// What `jobs/<short id>/state.json` says is running beside the main turn.
/// The file is the CLI's own and may change, so nothing else reads it. Its
/// `queued` count is not used: it can stay up after everything has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flight {
    Is {
        agents: Known,
        shells: Known,
    },
    /// Stopped, which empties it.
    Stopped,
    /// Not there, another session's, or in a form not known here.
    Unreadable,
}

impl Flight {
    fn lists_agents(self) -> bool {
        matches!(
            self,
            Self::Is {
                agents: Known::Yes,
                ..
            }
        )
    }
}

/// The job file before the transcript was read and after: an agent can start
/// while a long one is being read.
#[derive(Debug, Clone, Copy)]
struct Looks {
    before: Flight,
    after: Flight,
    /// The whole file, not only what is understood of it.
    unchanged: bool,
}

impl Looks {
    fn new(session_id: &str, before: Option<&[u8]>, after: Option<&[u8]>) -> Self {
        let read = |job: Option<&[u8]>| {
            job.and_then(|job| serde_json::from_slice(job).ok())
                .map_or(Flight::Unreadable, |job| flight_in(&job, session_id))
        };
        Self {
            before: read(before),
            after: read(after),
            unchanged: before.is_some() && before == after,
        }
    }

    fn same(flight: Flight) -> Self {
        Self {
            before: flight,
            after: flight,
            unchanged: true,
        }
    }
}

fn flight_in(job: &Value, session_id: &str) -> Flight {
    if job["sessionId"] != session_id {
        return Flight::Unreadable;
    }
    let flight = &job["inFlight"];
    if flight.is_null() && job["state"] == "stopped" {
        return Flight::Stopped;
    }
    let (Some(tasks), Some(kinds)) = (flight["tasks"].as_u64(), flight["kinds"].as_array()) else {
        return Flight::Unreadable;
    };
    let has = |kind: &str| kinds.iter().any(|k| k == kind);
    let odd = (tasks == 0) != kinds.is_empty() || kinds.len() as u64 > tasks;
    let strange = kinds
        .iter()
        .any(|k| k != "local_agent" && k != "local_bash");
    let monitors = &flight["drainableMonitors"];
    let monitors = !monitors.is_null() && monitors.as_u64() != Some(0);
    let known = |kind: &str, doubt: bool| match has(kind) {
        true => Known::Yes,
        false if odd || strange || doubt => Known::Unsure,
        false => Known::No,
    };
    Flight::Is {
        agents: known("local_agent", false),
        shells: known("local_bash", monitors),
    }
}

fn job_file(short_id: Option<&str>) -> Option<Vec<u8>> {
    let short = short_id.filter(|id| crate::store::valid_id(id))?;
    let jobs = crate::tasks::claude_dir()?.join("jobs");
    std::fs::read(jobs.join(short).join("state.json")).ok()
}

/// A transcript read so far.
#[derive(Debug)]
struct Log {
    asked: Instant,
    path: PathBuf,
    file: (u64, u64),
    modified: Option<SystemTime>,
    size: u64,
    /// The end of the last whole line.
    at: u64,
    guard: Vec<u8>,
    fold: Fold,
}

#[cfg(unix)]
pub(crate) fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
pub(crate) fn file_id(_: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Feed every whole line of `file` from where it stands; how many bytes they
/// were, the last of those bytes, and whether half a line follows.
fn whole_lines(file: File, mut each: impl FnMut(&[u8])) -> std::io::Result<(u64, Vec<u8>, bool)> {
    let mut file = BufReader::with_capacity(1 << 20, file);
    let (mut read, mut last, mut line) = (0, Vec::new(), Vec::new());
    loop {
        line.clear();
        let n = file.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            return Ok((read, last, n > 0));
        }
        read += n as u64;
        last.extend_from_slice(&line[line.len().saturating_sub(GUARD)..]);
        last.drain(..last.len().saturating_sub(GUARD));
        each(&line);
    }
}

impl Log {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        Self::open_with(path, WHOLE, TAIL)
    }

    fn open_with(path: PathBuf, whole: u64, tail: u64) -> std::io::Result<Self> {
        let size = std::fs::metadata(&path)?.len();
        let mut log = Self {
            asked: Instant::now(),
            path,
            file: (0, 0),
            modified: None,
            size: 0,
            at: 0,
            guard: Vec::new(),
            fold: Fold::default(),
        };
        if size > whole {
            let mut file = BufReader::new(File::open(&log.path)?);
            log.at = file.seek(SeekFrom::Start(size - tail))?;
            log.at += file.read_until(b'\n', &mut Vec::new())? as u64;
            log.fold.gaps = true;
        }
        log.file = file_id(&std::fs::metadata(&log.path)?);
        log.read_on()?;
        Ok(log)
    }

    /// Whether nothing was written since it was read.
    fn is_current(&self) -> bool {
        std::fs::metadata(&self.path).is_ok_and(|meta| {
            let modified = meta.modified().ok();
            file_id(&meta) == self.file
                && meta.len() == self.size
                && modified.is_some()
                && modified == self.modified
        })
    }

    /// Whether what was read is still the start of the file.
    fn still_fits(&self, file: &mut File, meta: &std::fs::Metadata) -> std::io::Result<bool> {
        if file_id(meta) != self.file || meta.len() < self.size {
            return Ok(false);
        }
        let mut guard = vec![0; self.guard.len()];
        file.seek(SeekFrom::Start(self.at - guard.len() as u64))?;
        file.read_exact(&mut guard)?;
        Ok(guard == self.guard)
    }

    /// Read what was added. `false` when the file is not the one read before.
    fn read_on(&mut self) -> std::io::Result<bool> {
        if self.is_current() {
            return Ok(true);
        }
        let mut file = File::open(&self.path)?;
        let meta = file.metadata()?;
        let modified = meta.modified().ok();
        if !self.still_fits(&mut file, &meta)? {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(self.at))?;
        let (read, guard, _) = whole_lines(file, |line| self.fold.feed(line))?;
        if read > 0 {
            self.guard = guard;
        }
        self.at += read;
        (self.modified, self.size) = (modified, meta.len().max(self.at));
        Ok(true)
    }
}

static LOGS: Mutex<Option<HashMap<String, Log>>> = Mutex::new(None);

/// Ask `what` of the log `key` names, read up to date. `None` when it cannot
/// be read: a part of it could not be told from the whole.
fn with_log<T>(key: &str, path: PathBuf, what: impl FnOnce(&Log) -> T) -> Option<T> {
    let mut logs = LOGS.lock().unwrap_or_else(PoisonError::into_inner);
    let logs = logs.get_or_insert_default();
    let kept = logs
        .remove(key)
        .filter(|log| log.path == path)
        .and_then(|mut log| log.read_on().ok()?.then_some(log));
    let log = match kept {
        Some(log) => log,
        None => Log::open(path.clone())
            .inspect_err(|e| eprintln!("agent-office: 读 {} 失败：{e}", path.display()))
            .ok()?,
    };
    let out = what(&log);
    let asked = Instant::now();
    forget_idle(logs, asked);
    logs.insert(key.to_owned(), Log { asked, ..log });
    Some(out)
}

fn forget_idle(logs: &mut HashMap<String, Log>, now: Instant) {
    if logs.len() >= CACHED {
        logs.retain(|_, log| now.saturating_duration_since(log.asked) < IDLE);
    }
}

fn with_transcript<T>(session_id: &str, what: impl FnOnce(&Log) -> T) -> Option<T> {
    // Looked for each time: another file can turn up beside the one read.
    with_log(session_id, crate::claude_cli::transcript(session_id)?, what)
}

fn turn_of(log: &Log, looks: &Looks) -> Turn {
    let now = millis(SystemTime::now()).unwrap_or(0);
    let written = log.modified.and_then(millis);
    let turn = log
        .fold
        .turn_at(looks, written.filter(|_| log.is_current()), now);
    Turn {
        last_write: written,
        transcript_at: Some(log.at),
        // Half a line at the end could be about the first one.
        ever_agents: match turn.ever_agents {
            Known::No if log.at != log.size => Known::Unsure,
            known => known,
        },
        ..turn
    }
}

/// Reads the disk, the whole transcript the first time: never call it on the
/// render thread.
pub fn inspect(session_id: &str, short_id: Option<&str>) -> Turn {
    inspect_at(session_id, short_id, || {
        crate::claude_cli::transcript(session_id)
    })
}

/// The same for one of many, all found in one list of the files.
pub fn inspect_in(
    all: &crate::claude_cli::Transcripts,
    session_id: &str,
    short_id: Option<&str>,
) -> Turn {
    inspect_at(session_id, short_id, || all.find(session_id).ok()?)
}

fn inspect_at(
    session_id: &str,
    short_id: Option<&str>,
    find: impl FnOnce() -> Option<PathBuf>,
) -> Turn {
    // Before the transcript: an agent that ends in between is then counted
    // once too often, not missed. And after it, for one that starts.
    let before = job_file(short_id);
    let looks = || Looks::new(session_id, before.as_deref(), job_file(short_id).as_deref());
    let read = |path| with_log(session_id, path, |log| turn_of(log, &looks()));
    find()
        .and_then(read)
        .unwrap_or_else(|| unread(Looks::new(session_id, before.as_deref(), None).before))
}

/// What is known with no transcript to read.
fn unread(flight: Flight) -> Turn {
    let nothing = Fold {
        gaps: true,
        ..Fold::default()
    };
    nothing.turn_at(&Looks::same(flight), None, 0)
}

/// The same from a task log agent-office keeps itself, as it does for DSH.
/// Only the turn, the question and the reply mean anything there.
pub fn inspect_log(path: &Path) -> Turn {
    let key = path.display().to_string();
    with_log(&key, path.to_path_buf(), |log| {
        turn_of(log, &Looks::same(Flight::Unreadable))
    })
    .unwrap_or_default()
}

/// The last thing a person told this session, as they wrote it.
pub fn last_message(session_id: &str) -> Option<String> {
    with_transcript(session_id, |log| log.fold.last_message.clone())?
}

/// What a session's transcript gained after some point.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Activity {
    /// Anything that belongs to a conversation, also what a stop itself may
    /// have written: the two cannot be told apart.
    pub any: bool,
    /// A person's message, or what cannot be told from one.
    pub human: bool,
    /// The main session at work, or told something that may have begun a
    /// turn: all but the notice a stop leaves of what it killed.
    pub main: bool,
}

/// What was written after the first `from` bytes. `None` when that cannot be
/// told, a half-written line included.
pub fn activity_since(session_id: &str, from: u64) -> Option<Activity> {
    activity_in(&crate::claude_cli::transcript(session_id)?, from)
}

fn activity_in(path: &Path, from: u64) -> Option<Activity> {
    let mut file = File::open(path).ok()?;
    if from > 0 {
        // Not at a line's end: it is another file, or was rewritten.
        let mut before = [0];
        file.seek(SeekFrom::Start(from - 1)).ok()?;
        file.read_exact(&mut before).ok()?;
        if before != *b"\n" {
            return None;
        }
    }
    let mut seen = Some(Activity::default());
    let (_, _, cut) = whole_lines(file, |line| {
        if let Some(all) = &mut seen {
            match serde_json::from_slice::<Value>(line) {
                Ok(v) => all.add(&v),
                Err(_) => seen = None,
            }
        }
    })
    .ok()?;
    seen.filter(|_| !cut)
}

/// Whether a person's message with these words was written after the first
/// `from` bytes. Only a new line counts: an older one with the same words
/// says nothing of this one.
pub fn told_since(session_id: &str, from: u64, text: &str) -> bool {
    let Some(path) = crate::claude_cli::transcript(session_id) else {
        return false;
    };
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    if file.seek(SeekFrom::Start(from)).is_err() {
        return false;
    }
    let mut told = false;
    let _ = whole_lines(file, |line| {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        told |= v["type"] == "user"
            && v["isSidechain"] != true
            && v["isMeta"] != true
            && v["origin"]["kind"].as_str().is_none_or(|k| k == "human")
            && user_text(&v).is_some_and(|said| said.trim() == text.trim());
    });
    told
}

impl Activity {
    fn add(&mut self, v: &Value) {
        if v["isSidechain"] == true {
            return;
        }
        let (any, human) = match v["type"].as_str() {
            Some("assistant" | "system") => (true, false),
            Some("user") => {
                let theirs = v["isMeta"] != true
                    && v["origin"]["kind"].as_str().is_none_or(|k| k == "human")
                    && user_text(v).is_some_and(|text| !interrupted(&text));
                (true, theirs)
            }
            Some("attachment") if v["attachment"]["type"] == "queued_command" => {
                let a = &v["attachment"];
                let theirs = a["commandMode"] != "task-notification"
                    && a["origin"]["kind"].as_str().is_none_or(|k| k == "human");
                (true, theirs)
            }
            // A message typed into a busy session is at first only here.
            Some("queue-operation") => {
                let text = v["content"].as_str().unwrap_or_default().trim_start();
                let told = ["<task-notification>", "<agent-message "]
                    .iter()
                    .any(|tag| text.starts_with(tag));
                (true, v["operation"] == "enqueue" && !told)
            }
            _ => (false, false),
        };
        self.any |= any;
        self.human |= human;
        self.main |= any
            && match v["type"].as_str() {
                Some("system") => v["subtype"] == "turn_duration",
                Some("queue-operation") => !only_killed(v),
                _ => true,
            };
    }
}

/// Whether all it does is queue word of what was killed.
fn only_killed(v: &Value) -> bool {
    let text = v["content"].as_str().unwrap_or_default();
    let mut notes = tags(text, "task-notification").peekable();
    v["operation"] == "enqueue"
        && notes.peek().is_some()
        && notes.all(|note| tags(note, "status").next() == Some("killed"))
}

// ── what it all means ────────────────────────────────────────────────────

/// The last paragraph, when it opens with `问：`. Shared by all three hosts.
pub fn question_in(reply: &str) -> Option<&str> {
    let reply = reply.trim();
    let mut start = 0;
    let mut at = 0;
    for line in reply.split_inclusive('\n') {
        at += line.len();
        if line.trim().is_empty() {
            start = at;
        }
    }
    let last = reply[start..].trim();
    last.starts_with("问：").then_some(last)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Not enough to go by. Never an ending.
    Unknown,
    Working,
    Waiting(Wait),
    /// The turn is over. That is not the same as the task being done.
    TurnDone,
    Stopped,
    Crashed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    /// The CLI itself is waiting for input.
    Input,
    Question(Text),
    /// Blocked, with no `问：` to show.
    Attention(Text),
}

/// Its status and state, empty where the CLI gave none. `None` when either
/// cannot be read.
fn words(s: &Session) -> Option<(&str, &str)> {
    let word = |field| match field {
        &Field::Missing => Some(""),
        Field::Is(word) => Some(String::as_str(word)),
        Field::Unreadable => None,
    };
    Some((word(&s.status)?, word(&s.state)?))
}

/// `no_pid_for` is how long it has had no process; `None` when it has one.
pub fn phase(s: &Session, t: &Turn, no_pid_for: Option<Duration>) -> Phase {
    let Some((status, state)) = words(s) else {
        return Phase::Unknown;
    };
    let question = || {
        t.question
            .clone()
            .filter(|_| t.ended == Known::Yes)
            .map(|q| Phase::Waiting(Wait::Question(q)))
    };
    let attention = || {
        let reply = t.reply.clone().unwrap_or_else(|| Text::new(""));
        Phase::Waiting(Wait::Attention(reply))
    };
    if s.pid == Field::Unreadable {
        return Phase::Unknown;
    }
    if s.pid == Field::Missing {
        return match state {
            "stopped" => Phase::Stopped,
            "done" => question().unwrap_or(Phase::TurnDone),
            // It kept what it was waiting for, whether or not it comes back.
            "blocked" if t.ask.is_some() => Phase::Waiting(Wait::Input),
            "blocked" => question().unwrap_or_else(attention),
            "working" if no_pid_for.is_some_and(|d| d >= CRASHED_AFTER) => Phase::Crashed,
            _ => Phase::Unknown,
        };
    }
    if status == "waiting" {
        return Phase::Waiting(Wait::Input);
    }
    if !matches!(status, "busy" | "idle" | "") {
        return Phase::Unknown;
    }
    if let Some(asked) = question() {
        return asked;
    }
    let busy = status == "busy";
    match (t.ended, state) {
        (_, "stopped") => Phase::Unknown,
        (Known::No | Known::Unsure, _) if busy => Phase::Working,
        (Known::No, "working") => Phase::Working,
        (Known::No | Known::Unsure, _) => Phase::Unknown,
        (Known::Yes, _) if t.agents_running == Known::Yes || t.shells == Known::Yes => {
            Phase::Working
        }
        (Known::Yes, "blocked") if !status.is_empty() => attention(),
        // The list is a few seconds behind the transcript, or something this
        // build cannot name is still running.
        (Known::Yes, _) if busy => Phase::Working,
        (Known::Yes, "done") if !status.is_empty() => Phase::TurnDone,
        // The list gives a session opened by hand no state at all.
        (Known::Yes, _)
            if s.kind == "interactive" && s.state == Field::Missing && status == "idle" =>
        {
            Phase::TurnDone
        }
        _ => Phase::Unknown,
    }
}

/// Whether a reply is typed into its running process: its turn is over, the
/// CLI says so too, and something it started may run on. Stopped and resumed
/// instead, that would be killed.
pub fn types_in(s: &Session, t: &Turn) -> bool {
    let over = matches!(&s.state, Field::Is(state) if matches!(state.as_str(), "done" | "blocked"));
    s.id.is_some() && over && takes(s, t) == Takes::Background
}

/// Whether a background session can take a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    /// The safe way may be started. It looks again, stops the session, and
    /// makes sure that it is down and nothing was said meanwhile. This skips
    /// none of that.
    Now,
    /// It is in a turn, or may be.
    Busy,
    /// Its turn is over, and something it started runs on, or may.
    Background,
    /// It waits for a click on the Mac.
    Waiting,
}

/// The one rule for this, also behind the page's buttons. The caller decides
/// about sessions that are not background ones, or not on the list, and about
/// a busy sibling and [`resumes_agents`]. What cannot be read is `Busy`.
pub fn takes(s: &Session, t: &Turn) -> Takes {
    let Some((status, state)) = words(s) else {
        return Takes::Busy;
    };
    if s.kind != "background" || s.pid == Field::Unreadable {
        return Takes::Busy;
    }
    let over = t.ended == Known::Yes;
    if s.pid == Field::Missing {
        return match (status, state) {
            ("", "stopped" | "done") => Takes::Now,
            // Left waiting for hours, a session ends by itself, and this is
            // how it looks from then on. One that just crashed looks the same,
            // but a stop keeps that from coming back too.
            ("", "blocked") if t.ask.is_some() => Takes::Waiting,
            ("", "blocked") if over => Takes::Now,
            // A working one is about to be brought back.
            _ => Takes::Busy,
        };
    }
    let known = matches!(status, "" | "busy" | "idle" | "waiting")
        && matches!(state, "working" | "blocked" | "done");
    match status {
        _ if !known => Takes::Busy,
        "waiting" => Takes::Waiting,
        _ if over && (t.agents_running != Known::No || t.shells != Known::No) => Takes::Background,
        "idle" if over && state != "working" => Takes::Now,
        _ => Takes::Busy,
    }
}

/// Whether it has no process and is not about to be given one.
fn resting(s: Option<&Session>) -> bool {
    s.is_none_or(|s| {
        s.pid == Field::Missing
            && matches!(&s.state, Field::Is(state)
                if matches!(state.as_str(), "stopped" | "done" | "blocked"))
    })
}

/// Subagents a wake would start again. Without a process nothing lists them
/// any more: a stop empties the job file, and one that ended by itself need
/// not have left any. Then only the transcript can prove that all are over.
pub fn unfinished_agents(s: Option<&Session>, t: &Turn) -> Known {
    if resting(s) && t.agents != Known::Yes {
        t.recorded_agents
    } else {
        t.agents
    }
}

/// Whether waking the session would, or might, start old subagents again, and
/// they would repeat their commands. `s` is its row in the CLI's list, `None`
/// when it has none. For one still running this is about what a stop and a
/// wake would do; whether it takes a message now is another question.
pub fn resumes_agents(ops: &SessionOps, s: Option<&Session>, t: &Turn) -> bool {
    // What the last stop recorded holds until somebody wakes it on the Mac,
    // which a later message shows.
    let woken_since = ops.before_stop.as_ref().is_some_and(|before| {
        before.turn_key.is_some() && t.turn_key.is_some() && before.turn_key != t.turn_key
    });
    // It may only have been stopped too soon to tell. A `Some(true)` is not
    // doubt, and nothing read later takes it back.
    let never = t.ever_agents == Known::No
        && ops.before_stop.as_ref().is_some_and(|before| {
            before.unfinished_agents.is_none() && before.settling == Some(true)
        });
    (resting(s) && ops.resumes_agents() && !woken_since && !never)
        || unfinished_agents(s, t) != Known::No
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StopSnapshot;
    use serde_json::json;

    const T0: u64 = 1_795_000_000_000;
    const LONG_AFTER: u64 = T0 + 3_600_000;

    fn stamp(ms: u64) -> String {
        // Seconds and milliseconds are enough to tell records apart.
        let (s, ms) = ((ms - T0) / 1000, (ms - T0) % 1000);
        format!("2026-11-18T12:{:02}:{:02}.{ms:03}Z", s / 60 % 60, s % 60)
    }

    fn human(at: u64, text: &str) -> Value {
        json!({"type":"user","uuid":format!("u{at}"),"timestamp":stamp(at),
            "origin":{"kind":"human"},"message":{"content":text}})
    }

    fn sent_mid_turn(at: u64, id: &str, text: &str) -> Value {
        json!({"type":"attachment","timestamp":stamp(at),"attachment":{
            "type":"queued_command","commandMode":"prompt","prompt":text,
            "source_uuid":id,"origin":{"kind":"human"}}})
    }

    fn says(text: &str) -> Value {
        json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}})
    }

    fn turn_over() -> Value {
        json!({"type":"system","subtype":"turn_duration"})
    }

    fn launch(agent: &str) -> Value {
        json!({"type":"user","toolUseResult":{"status":"async_launched","isAsync":true,
            "agentId":agent},"message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}})
    }

    fn resumed(agent: &str) -> Value {
        json!({"type":"user","toolUseResult":{"success":true,"resumedAgentId":agent},
            "message":{"content":[{"type":"tool_result","tool_use_id":"t2"}]}})
    }

    fn note(agent: &str, status: Option<&str>) -> String {
        let status = status.map_or_else(
            || {
                "<summary>Background agent was restarted after the previous session ended</summary>"
                    .to_owned()
            },
            |s| format!("<status>{s}</status>"),
        );
        format!("<task-notification>\n<task-id>{agent}</task-id>\n{status}\n</task-notification>")
    }

    fn enqueued(text: &str) -> Value {
        json!({"type":"queue-operation","operation":"enqueue","content":text})
    }

    fn as_user(text: &str) -> Value {
        json!({"type":"user","origin":{"kind":"task-notification"},
            "message":{"content":text}})
    }

    fn attached(text: &str) -> Value {
        json!({"type":"attachment","attachment":{"type":"queued_command",
            "commandMode":"task-notification","prompt":text}})
    }

    fn fold(lines: &[Value]) -> Fold {
        let mut fold = Fold::default();
        for line in lines {
            fold.feed(line.to_string().as_bytes());
        }
        fold
    }

    const EMPTY: Flight = Flight::Is {
        agents: Known::No,
        shells: Known::No,
    };

    fn job(flight: Value) -> Flight {
        flight_in(
            &json!({"sessionId":"s","state":"done","inFlight":flight}),
            "s",
        )
    }

    /// What says a subagent is over can be in any of three places, and the
    /// model may read it in only one. Miss one and nobody can reply; take a
    /// restart for an end and a reply makes it run its commands again.
    #[test]
    fn a_subagent_is_over_only_when_the_last_word_on_it_says_so() {
        let places: [fn(&str) -> Value; 3] = [enqueued, as_user, attached];
        let after = |lines: Vec<Value>| fold(&[vec![launch("a1")], lines].concat());
        assert_eq!(after(vec![]).recorded_agents(), Known::Yes);
        for place in places {
            let said = |status| place(&note("a1", status));
            let example = said(None);
            for (status, want) in [
                (Some("completed"), Known::No),
                (Some("killed"), Known::No),
                // Whether a wake brings these back is not known.
                (Some("failed"), Known::Unsure),
                (Some("stopped"), Known::Unsure),
                (None, Known::Yes),
            ] {
                let got = after(vec![said(status), said(status)]);
                assert_eq!(got.recorded_agents(), want, "{status:?} in {example}");
            }
            let back = after(vec![said(Some("killed")), said(None)]);
            assert_eq!(back.recorded_agents(), Known::Yes, "{example}");
            let over = after(vec![said(Some("killed")), said(None), said(Some("killed"))]);
            assert_eq!(over.recorded_agents(), Known::No, "{example}");
            let other = after(vec![place(&note("a2", Some("completed")))]);
            assert_eq!(other.recorded_agents(), Known::Yes, "{example}");
        }
        // A launch that was never seen still comes back.
        assert_eq!(
            fold(&[enqueued(&note("a9", None))]).recorded_agents(),
            Known::Yes
        );
    }

    /// One whose own command runs on in the background says `completed`, then
    /// goes on when the command is over and says so again. Taken for the end,
    /// that first word let a redirect stop it without asking anybody.
    #[test]
    fn a_subagent_waiting_for_its_own_command_is_not_over() {
        let said = |summary: &str| {
            format!(
                "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n\
                 <summary>Agent \"x\" {summary}</summary>\n</task-notification>"
            )
        };
        let waits = said("is waiting on its own background work");
        let command = enqueued(&note("b1", Some("completed")));
        for place in [enqueued, as_user, attached] {
            let mut lines = vec![launch("a1"), place(&waits)];
            let waiting = fold(&lines);
            assert_eq!(waiting.recorded_agents(), Known::Yes);
            assert_eq!(waiting.turn(EMPTY, LONG_AFTER).agent_ids, ["a1"]);
            lines.push(command.clone());
            assert_eq!(fold(&lines).recorded_agents(), Known::Yes);
            lines.push(place(&said("finished")));
            assert_eq!(fold(&lines).recorded_agents(), Known::No);
            let killed = note("a1", Some("killed"));
            let killed = fold(&[launch("a1"), place(&waits), place(&killed)]);
            assert_eq!(killed.recorded_agents(), Known::No);
        }
        let odd = said("IS  waiting\non its own\u{a0}Background work.");
        let odd = fold(&[launch("a1"), enqueued(&odd)]);
        assert_eq!(odd.recorded_agents(), Known::Yes);
        // Its first word can be handed over after its last.
        let late = [
            launch("a1"),
            enqueued(&waits),
            enqueued(&said("finished")),
            as_user(&waits),
        ];
        assert_eq!(fold(&late).recorded_agents(), Known::No);
        // It is at work already, so the wait is no start of anything.
        let mut timed = enqueued(&waits);
        timed["timestamp"] = stamp(T0 + 60_000).into();
        let timed = fold(&[human(T0, "go"), launch("a1"), timed]);
        assert_eq!(timed.started, fold(&[human(T0, "go")]).started);
    }

    /// The words above are the CLI's to change. Whatever it says, such a
    /// subagent's command is listed, so while there is one, none of them is
    /// known to be over. A session that never had any is not held up by that.
    #[test]
    fn a_running_command_leaves_it_open_whether_a_subagent_waits_for_it() {
        let ask = |lines: &[Value], flight| fold(lines).turn(flight, LONG_AFTER);
        let over =
            |lines: &[Value]| [&[human(T0, "go")], lines, &[says("好"), turn_over()]].concat();
        let had = over(&[launch("a1"), enqueued(&note("a1", Some("completed")))]);
        let never = over(&[]);
        let command = job(json!({"tasks":1,"kinds":["local_bash"]}));
        let monitor = job(json!({"tasks":0,"kinds":[],"drainableMonitors":1}));
        for flight in [command, monitor] {
            let turn = ask(&had, flight);
            assert_eq!(turn.agents, Known::Unsure, "{flight:?}");
            assert_eq!(turn.agents_running, Known::No, "{flight:?}");
            assert_eq!(ask(&never, flight).agents, Known::No, "{flight:?}");
        }
        assert_eq!(ask(&had, EMPTY).agents, Known::No);
        let live = session("busy", "working", Some(1));
        let none = SessionOps::default();
        assert!(resumes_agents(&none, Some(&live), &ask(&had, command)));
        assert!(!resumes_agents(&none, Some(&live), &ask(&never, command)));
        assert!(!resumes_agents(&none, Some(&live), &ask(&had, EMPTY)));
    }

    /// Without a process nothing but the transcript is left to go by, and its
    /// words for an end may change. A last turn that ended with one running
    /// cannot prove that it is not over, and says no end is known to be one.
    #[test]
    fn a_last_turn_that_left_one_running_keeps_its_end_in_doubt() {
        let mut left = turn_over();
        left["pendingBackgroundAgentCount"] = 1.into();
        let done = enqueued(&note("a1", Some("completed")));
        let lines = [human(T0, "go"), launch("a1"), left, done];
        let stopped = session("", "stopped", None);
        let warns = |lines: &[Value]| {
            let turn = fold(lines).turn(Flight::Stopped, LONG_AFTER);
            resumes_agents(&SessionOps::default(), Some(&stopped), &turn)
        };
        assert_eq!(fold(&lines).recorded_agents(), Known::Unsure);
        assert!(warns(&lines));
        // The turn that took its result in has ended with none.
        let after = [&lines[..], &[says("好"), turn_over()]].concat();
        assert_eq!(fold(&after).recorded_agents(), Known::No);
        assert!(!warns(&after));
    }

    /// "Never had one" lifts a warning, so any trace of one, in any record,
    /// must keep it. So must anything that could not be read.
    #[test]
    fn only_a_whole_transcript_without_a_trace_proves_there_never_was_a_subagent() {
        let ever = |lines: &[Value]| fold(lines).turn(EMPTY, LONG_AFTER).ever_agents;
        let call = |name: &str| {
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1",
                "name":name,"input":{"command":"ls"}}]}})
        };
        let result = |result: Value| {
            json!({"type":"user","toolUseResult":result,
                "message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}})
        };
        let plain = [
            human(T0, "go"),
            call("Bash"),
            result(json!({"backgroundTaskId":"b1"})),
            enqueued(&note("b1", Some("completed"))),
            as_user(&note("b1", Some("killed"))),
            says("好"),
            turn_over(),
        ];
        assert_eq!(ever(&plain), Known::No);
        let mut counted = turn_over();
        counted["pendingBackgroundAgentCount"] = 1.into();
        let mut aside = says("好");
        aside["isSidechain"] = true.into();
        for trace in [
            call("Agent"),
            call("Task"),
            launch("a1"),
            resumed("a1"),
            result(json!({"status":"async_launched"})),
            result(json!({"status":"completed","agentId":"a1"})),
            enqueued(&note("a1", None)),
            as_user(&note("a1", None)),
            attached(&note("a1", None)),
            enqueued(
                "<task-notification><task-id>a1</task-id><status>completed</status>\
                 is waiting on its own background work</task-notification>",
            ),
            counted,
            aside,
        ] {
            let lines = [&plain[..], std::slice::from_ref(&trace)].concat();
            assert_eq!(ever(&lines), Known::Yes, "{trace}");
        }
        let mut torn = fold(&plain);
        torn.feed(b"{\"type\":\"user\",\"toolUse\n");
        assert_eq!(torn.turn(EMPTY, LONG_AFTER).ever_agents, Known::Unsure);

        let dir = scratch("ever");
        let path = dir.join("s.jsonl");
        write(&path, &plain);
        let looks = Looks::same(EMPTY);
        let read = |log: std::io::Result<Log>| turn_of(&log.unwrap(), &looks).ever_agents;
        assert_eq!(read(Log::open(path.clone())), Known::No);
        let tail = Log::open_with(path.clone(), 10, 200);
        assert_eq!(read(tail), Known::Unsure, "only the end was read");
        let mut text = std::fs::read(&path).unwrap();
        text.extend(b"{\"type\":\"assistant\"");
        std::fs::write(&path, text).unwrap();
        assert_eq!(read(Log::open(path)), Known::Unsure, "half a line");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(Turn::default().ever_agents, Known::Unsure);
    }

    /// Stopped within seconds of a message, no session can be told apart from
    /// one whose subagents are still coming back. One that never had any must
    /// not warn of them for good; a doubt of any other kind must.
    #[test]
    fn a_session_that_never_had_subagents_warns_of_none_once_it_is_stopped() {
        let turn = |ever_agents| Turn {
            turn_key: Some("1".into()),
            recorded_agents: Known::No,
            ever_agents,
            ..Turn::default()
        };
        let before = |unfinished_agents| SessionOps {
            before_stop: Some(StopSnapshot {
                turn_key: Some("1".into()),
                unfinished_agents,
                settling: Some(true),
                ..StopSnapshot::default()
            }),
            ..SessionOps::default()
        };
        let down = session("", "stopped", None);
        let mut other = before(None);
        for settling in [None, Some(false)] {
            other.before_stop.as_mut().unwrap().settling = settling;
            assert!(resumes_agents(&other, Some(&down), &turn(Known::No)));
        }
        let warns =
            |before: &SessionOps, s: Option<&Session>, t: &Turn| resumes_agents(before, s, t);
        for s in [Some(&down), None] {
            assert!(!warns(&before(None), s, &turn(Known::No)));
            assert!(warns(&before(None), s, &turn(Known::Yes)));
            assert!(warns(&before(None), s, &turn(Known::Unsure)));
            assert!(warns(&before(Some(true)), s, &turn(Known::No)));
        }
        // Still there, or about to be: the first seconds are still unsure.
        for s in [
            session("busy", "working", Some(1)),
            session("", "working", None),
        ] {
            assert!(resumes_agents(&before(None), Some(&s), &turn(Known::No)));
        }
    }

    /// Sending a finished subagent more work writes no `restarted`. Only the
    /// tool's own result shows it, and a wake would run that work again.
    #[test]
    fn a_subagent_sent_back_to_work_is_not_over() {
        let done = || enqueued(&note("a1", Some("completed")));
        let late = || attached(&note("a1", Some("completed")));
        let mut lines = vec![launch("a1"), done(), late(), resumed("a1")];
        assert_eq!(fold(&lines).recorded_agents(), Known::Yes);
        lines.extend([done(), resumed("a1"), done()]);
        assert_eq!(fold(&lines).recorded_agents(), Known::No);
        // Word of its first ending can be handed over after the resume.
        let lines = [launch("a1"), done(), resumed("a1"), late()];
        assert_eq!(fold(&lines).recorded_agents(), Known::Yes);
        assert_eq!(fold(&lines).turn(EMPTY, LONG_AFTER).agent_ids, ["a1"]);
    }

    /// `No` is what lets a reply wake a session without asking. Everything
    /// short of proof has to stay short of it.
    #[test]
    fn no_subagents_takes_both_sources_and_a_settled_session() {
        let quiet = [human(T0, "go"), says("好"), turn_over()];
        let ask = |lines: &[Value], flight, now| fold(lines).turn(flight, now).agents;
        assert_eq!(ask(&quiet, EMPTY, LONG_AFTER), Known::No);
        assert_eq!(ask(&quiet, Flight::Unreadable, LONG_AFTER), Known::Unsure);
        // The job file lists the ones that come back only after a while.
        let at = fold(&quiet).started.unwrap();
        assert_eq!(ask(&quiet, EMPTY, at + 5_000), Known::Unsure);
        assert_eq!(ask(&quiet, EMPTY, at + 10_000), Known::No);
        assert_eq!(ask(&quiet, EMPTY, at - 60_000), Known::Unsure);
        // Stopped, the job file is emptied, and the transcript alone decides.
        let running = [human(T0, "go"), launch("a1"), says("好"), turn_over()];
        assert_eq!(ask(&quiet, Flight::Stopped, LONG_AFTER), Known::No);
        assert_eq!(ask(&running, Flight::Stopped, LONG_AFTER), Known::Yes);
        let failed = enqueued(&note("a1", Some("failed")));
        let unsure = [&running[..], &[failed, turn_over()]].concat();
        assert_eq!(ask(&unsure, Flight::Stopped, LONG_AFTER), Known::Unsure);
        assert_eq!(ask(&running, EMPTY, LONG_AFTER), Known::Yes);
        let listed = job(json!({"tasks":1,"queued":0,"kinds":["local_agent"]}));
        assert_eq!(ask(&quiet, listed, LONG_AFTER), Known::Yes);
        // The turn's own count is no proof of none, but it is of some.
        let mut counted = quiet.to_vec();
        counted[2]["pendingBackgroundAgentCount"] = 1.into();
        assert_eq!(ask(&counted, EMPTY, LONG_AFTER), Known::Yes);
        // Part of it unread, or unreadable, could have held a launch.
        let mut torn = fold(&quiet);
        torn.feed(b"{\"type\":\"user\",\"toolUse\n");
        assert_eq!(torn.turn(EMPTY, LONG_AFTER).agents, Known::Unsure);
    }

    /// A subagent that failed may come back with a wake, but it is not at
    /// work. Taken for that, its session could never be replied to, not even
    /// by someone who has agreed to the risk. Taken the other way round, a
    /// reply would cut off one that is.
    #[test]
    fn what_a_wake_brings_back_is_not_what_is_running_now() {
        let ended = |status: &str| {
            let word = enqueued(&note("a1", Some(status)));
            let taken = json!({"type":"queue-operation","operation":"dequeue"});
            fold(&[
                human(T0, "go"),
                launch("a1"),
                word,
                taken,
                says("好"),
                turn_over(),
            ])
        };
        let ask = |log: &Fold, flight, now| {
            let turn = log.turn(flight, now);
            (turn.agents, turn.agents_running)
        };
        for status in ["failed", "stopped", "new"] {
            let log = ended(status);
            let at = log.started.unwrap();
            assert_eq!(
                ask(&log, EMPTY, at + 10_000),
                (Known::Unsure, Known::No),
                "{status}"
            );
            let unsure = (Known::Unsure, Known::Unsure);
            assert_eq!(ask(&log, EMPTY, at + 9_999), unsure, "{status}");
            assert_eq!(ask(&log, Flight::Unreadable, LONG_AFTER), unsure);
            let new = job(json!({"tasks":1,"kinds":["new"]}));
            assert_eq!(ask(&log, new, LONG_AFTER), unsure);
            let listed = job(json!({"tasks":1,"kinds":["local_agent"]}));
            assert_eq!(ask(&log, listed, LONG_AFTER), (Known::Yes, Known::Yes));
        }
        let over = ended("completed");
        assert_eq!(ask(&over, EMPTY, LONG_AFTER), (Known::No, Known::No));
        // Nothing says this one has ended in any way.
        let running = fold(&[human(T0, "go"), launch("a1"), turn_over()]);
        assert_eq!(ask(&running, EMPTY, LONG_AFTER), (Known::Yes, Known::Yes));
        // A turn under way, or one that may have just begun, can send one out.
        let mut log = ended("failed");
        log.feed(says("继续").to_string().as_bytes());
        assert_eq!(log.turn(EMPTY, LONG_AFTER).agents_running, Known::Unsure);
        let mut log = ended("failed");
        log.feed(b"not json");
        log.feed(turn_over().to_string().as_bytes());
        assert_eq!(log.turn(EMPTY, LONG_AFTER).agents_running, Known::Unsure);
    }

    /// Some subagents' ends are never written. Waiting for one would keep its
    /// session from ever being replied to. But a missing end is also what one
    /// at work looks like, and only the job file tells the two apart.
    #[test]
    fn a_missing_end_is_outweighed_only_by_a_quiet_session_and_two_equal_looks() {
        let log = fold(&[human(T0, "go"), launch("a1"), says("已派出"), turn_over()]);
        let job = |flight: Value| {
            let job = json!({"sessionId":"s","state":"done","inFlight":flight});
            job.to_string().into_bytes()
        };
        let none = job(json!({"tasks":0,"queued":0,"kinds":[]}));
        let listed = job(json!({"tasks":1,"queued":0,"kinds":["local_agent"]}));
        let looks = |before: &[u8], after: &[u8]| Looks::new("s", Some(before), Some(after));
        let now = LONG_AFTER;
        let running = |looks: &Looks, written| {
            let turn = log.turn_at(looks, written, now);
            // Waking it is another question, and needs consent either way.
            assert_eq!(
                (turn.agents, turn.recorded_agents),
                (Known::Yes, Known::Yes)
            );
            assert!(resumes_agents(&SessionOps::default(), None, &turn));
            assert_eq!(turn.agent_ids, ["a1"]);
            turn.agents_running
        };
        let same = looks(&none, &none);
        let quiet = Some(now - 30_000);
        assert_eq!(running(&same, quiet), Known::No);
        for written in [
            Some(now - 29_999),
            Some(now - 29_000),
            Some(now),
            // The clock went back, or the time could not be read.
            Some(now + 60_000),
            None,
        ] {
            assert_eq!(running(&same, written), Known::Yes, "{written:?}");
        }
        // Read differently, also where what is understood of it is the same.
        let other = job(json!({"tasks":0,"queued":1,"kinds":[]}));
        let new = job(json!({"tasks":1,"kinds":["new"]}));
        let stopped = json!({"sessionId":"s","state":"stopped","inFlight":null});
        let stopped = stopped.to_string().into_bytes();
        let theirs = json!({"sessionId":"x","inFlight":{"tasks":0,"kinds":[]}});
        let theirs = theirs.to_string().into_bytes();
        for bad in [&listed, &other, &new, &stopped, &theirs, &b"{".to_vec()] {
            let text = String::from_utf8_lossy(bad);
            assert_eq!(running(&looks(&none, bad), quiet), Known::Yes, "{text}");
            assert_eq!(running(&looks(bad, &none), quiet), Known::Yes, "{text}");
            if *bad != other {
                assert_eq!(running(&looks(bad, bad), quiet), Known::Yes, "{text}");
            }
        }
        for (before, after) in [
            (None, None),
            (Some(&none[..]), None),
            (None, Some(&none[..])),
        ] {
            assert_eq!(running(&Looks::new("s", before, after), quiet), Known::Yes);
        }

        // One that starts during the read counts even if all had ended, and
        // one that failed needs no quiet but still both looks.
        let over = fold(&[human(T0, "go"), says("好"), turn_over()]);
        let turn = over.turn_at(&looks(&none, &listed), quiet, now);
        assert_eq!((turn.agents, turn.agents_running), (Known::Yes, Known::Yes));
        assert!(resumes_agents(&SessionOps::default(), None, &turn));
        for looks in [looks(&none, b"{"), looks(b"{", &none)] {
            let turn = over.turn_at(&looks, quiet, now);
            assert_eq!(turn.agents_running, Known::Unsure, "{looks:?}");
        }
        assert_eq!(over.turn_at(&same, None, now).agents_running, Known::No);

        // Nor is it enough right after a start or while a turn goes on.
        let at = log.started.unwrap();
        let early = log.turn_at(&same, Some(at - 60_000), at + 9_999);
        assert_eq!(early.agents_running, Known::Yes);
        let going = fold(&[human(T0, "go"), turn_over(), launch("a1"), says("在做")]);
        assert_eq!(going.turn_at(&same, quiet, now).agents_running, Known::Yes);
        // A call still out, which the older CLI writes for one at work.
        let call = json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"t9","name":"Agent","input":{}}]}});
        let out = fold(&[human(T0, "go"), call, turn_over()]);
        assert_eq!(out.turn_at(&same, None, now).agents_running, Known::Unsure);
        assert_eq!(out.turn_at(&same, quiet, now).agents_running, Known::No);
    }

    /// The time that says a transcript is quiet has to be that of what was
    /// read: a write during the read is the opposite of quiet.
    #[test]
    fn a_transcript_written_to_since_it_was_read_is_not_quiet() {
        let dir = scratch("quiet");
        let path = dir.join("s.jsonl");
        let lines = [human(T0, "go"), launch("a1"), says("已派出"), turn_over()];
        write(&path, &lines);
        let set_old = || {
            let file = std::fs::File::options().append(true).open(&path).unwrap();
            let old = SystemTime::now() - Duration::from_secs(60);
            file.set_modified(old).unwrap();
        };
        let running = |log: &Log| turn_of(log, &Looks::same(EMPTY)).agents_running;
        let log = Log::open(path.clone()).unwrap();
        assert_eq!(running(&log), Known::Yes, "just written");
        set_old();
        assert_eq!(running(&log), Known::Yes, "its time changed since");
        let log = Log::open(path.clone()).unwrap();
        assert_eq!(running(&log), Known::No);
        // Another time, though an old one as well.
        let at = log.modified.unwrap();
        let set = |at: SystemTime| {
            let file = std::fs::File::options().append(true).open(&path).unwrap();
            file.set_modified(at).unwrap();
        };
        set(at - Duration::from_secs(60));
        assert_eq!(running(&log), Known::Yes);
        set(at);
        assert_eq!(running(&log), Known::No);
        // Replaced or longer, with the very same time.
        std::fs::copy(&path, dir.join("new")).unwrap();
        std::fs::rename(dir.join("new"), &path).unwrap();
        set(at);
        assert_eq!(running(&log), Known::Yes);
        let log = Log::open(path.clone()).unwrap();
        assert_eq!(running(&log), Known::No);
        write(&path, &[&lines[..], &[says("又有了")]].concat());
        set(log.modified.unwrap());
        assert_eq!(running(&log), Known::Yes);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(running(&log), Known::Yes);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The job file belongs to the CLI and can change under this build. Any
    /// form but the one that was seen must never come out as nothing running.
    #[test]
    fn a_changed_job_file_proves_nothing() {
        let none = json!({"tasks":0,"queued":3,"kinds":[],"drainableMonitors":0});
        assert_eq!(job(none.clone()), EMPTY, "`queued` outlives what it counts");
        assert_eq!(
            flight_in(&json!({"sessionId":"other","inFlight":none}), "s"),
            Flight::Unreadable
        );
        for changed in [
            json!(null),
            json!({}),
            json!({"tasks":"0","kinds":[]}),
            json!({"tasks":0,"kinds":{}}),
        ] {
            assert_eq!(job(changed.clone()), Flight::Unreadable, "{changed}");
        }
        let stopped = json!({"sessionId":"s","state":"stopped","inFlight":null});
        assert_eq!(flight_in(&stopped, "s"), Flight::Stopped);
        let is = |agents, shells| Flight::Is { agents, shells };
        for (flight, want) in [
            (
                json!({"tasks":2,"kinds":["local_agent","local_bash"]}),
                is(Known::Yes, Known::Yes),
            ),
            (
                json!({"tasks":1,"kinds":["local_bash"]}),
                is(Known::No, Known::Yes),
            ),
            (
                json!({"tasks":2,"kinds":["local_bash","new"]}),
                is(Known::Unsure, Known::Yes),
            ),
            (
                json!({"tasks":1,"kinds":["new"]}),
                is(Known::Unsure, Known::Unsure),
            ),
            (
                json!({"tasks":1,"kinds":[]}),
                is(Known::Unsure, Known::Unsure),
            ),
            (
                json!({"tasks":0,"kinds":["local_bash"]}),
                is(Known::Unsure, Known::Yes),
            ),
            (
                json!({"tasks":0,"kinds":[],"drainableMonitors":1}),
                is(Known::No, Known::Unsure),
            ),
        ] {
            assert_eq!(job(flight.clone()), want, "{flight}");
        }
    }

    /// Some commands never get an end notification. Going by the transcript
    /// alone, such a session could never be replied to again; going by the
    /// job file right after a start, one that is still running is missed.
    #[test]
    fn a_settled_job_file_outranks_a_command_whose_end_was_never_written() {
        let lines = [
            human(T0, "go"),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"b1",
                "name":"Bash","input":{"command":"make","run_in_background":true}}]}}),
            json!({"type":"user","toolUseResult":{"backgroundTaskId":"x1"},"message":{
                "content":[{"type":"tool_result","tool_use_id":"b1","content":"started"}]}}),
            says("已启动"),
            turn_over(),
        ];
        let log = fold(&lines);
        let at = log.started.unwrap();
        let shells = |flight, now| log.turn(flight, now).shells;
        assert_eq!(shells(EMPTY, LONG_AFTER), Known::No);
        assert_eq!(shells(EMPTY, at + 5_000), Known::Yes);
        assert_eq!(shells(Flight::Unreadable, LONG_AFTER), Known::Yes);
        let listed = job(json!({"tasks":1,"kinds":["local_bash"]}));
        assert_eq!(shells(listed, LONG_AFTER), Known::Yes);
        let new = job(json!({"tasks":1,"kinds":["new"]}));
        assert_eq!(shells(new, LONG_AFTER), Known::Unsure);
        let quiet = fold(&lines[..1]);
        assert_eq!(quiet.turn(Flight::Unreadable, at).shells, Known::No);
        // It was answered, so it is no call still out.
        assert_eq!(log.turn(EMPTY, LONG_AFTER).tool, None);
    }

    /// A queued reply is sent only into the turn it was written for. A
    /// message counted twice loses it; one not counted sends an old answer
    /// to a new request. The bridge shows the conversation by the same rule.
    #[test]
    fn each_human_message_is_a_turn_once_however_it_is_recorded() {
        let turns = |lines: &[Value]| {
            let mut fold = Fold::default();
            let mut seen: Vec<Option<String>> = Vec::new();
            for line in lines {
                fold.feed(line.to_string().as_bytes());
                let key = fold.turn(EMPTY, LONG_AFTER).turn_key;
                if seen.last() != Some(&key) {
                    seen.push(key);
                }
            }
            seen.len()
        };
        let go = || human(T0, "开始");
        let on = || human(T0 + 5_000, "继续");
        assert_eq!(turns(&[go(), on(), human(T0 + 9_000, "继续")]), 3);
        let two = [
            sent_mid_turn(T0 + 5_000, "x", "继续"),
            sent_mid_turn(T0 + 9_000, "y", "继续"),
        ];
        assert_eq!(turns(&[vec![go()], two.to_vec()].concat()), 3);
        // Typed once while it worked and once after, with the same words.
        let later = sent_mid_turn(T0 + 9_000, "y", "继续");
        assert_eq!(turns(&[go(), on(), later]), 3);
        // The same message: by its id, then by its words and millisecond.
        let mut late = sent_mid_turn(T0 + 7_000, "u", "继续");
        late["attachment"]["source_uuid"] = on()["uuid"].clone();
        assert_eq!(turns(&[go(), on(), late.clone()]), 2);
        assert_eq!(turns(&[go(), late, on()]), 2);
        let twin = || sent_mid_turn(T0 + 5_000, "z", "继续");
        assert_eq!(turns(&[go(), on(), twin()]), 2);
        assert_eq!(turns(&[go(), twin(), twin()]), 2, "one attachment, twice");
        // One record cancels one: the second at that time is another message.
        let mut again = on();
        again["uuid"] = "another".into();
        let key = |lines: &[Value]| fold(lines).humans.sent[0].len();
        assert_eq!(key(&[go(), twin(), on(), again]), 2);
    }

    /// Whatever may have been a person's message and cannot be read as one
    /// has to hold a queued reply back, and nothing else may.
    #[test]
    fn only_a_certain_human_message_starts_a_turn() {
        let key = |lines: &[Value]| fold(lines).turn(EMPTY, LONG_AFTER).turn_key;
        let go = || human(T0, "开始");
        let first = key(&[go()]);
        assert!(first.is_some());
        let mut peer = human(T0 + 1_000, "Another session");
        peer["origin"]["kind"] = "peer".into();
        let mut meta = human(T0 + 1_000, "Continue from where you left off.");
        meta["isMeta"] = true.into();
        meta["origin"] = Value::Null;
        let mut side = human(T0 + 1_000, "x");
        side["isSidechain"] = true.into();
        let told = attached(&note("a1", Some("completed")));
        for other in [peer, meta, side, told, says("好"), turn_over(), launch("a")] {
            assert_eq!(key(&[go(), other.clone()]), first, "{other}");
        }
        // An old record has no origin. The extractor knows a typed one.
        let mut old = human(T0 + 2_000, "再来");
        old.as_object_mut().unwrap().remove("origin");
        assert!(key(&[go(), old.clone()]) > first);
        old["message"]["content"] = "<system-reminder>x</system-reminder>".into();
        assert_eq!(key(&[go(), old]), first);

        let mut unnamed = sent_mid_turn(T0 + 3_000, "x", "谁发的");
        unnamed["attachment"]
            .as_object_mut()
            .unwrap()
            .remove("origin");
        let mut undated = human(T0 + 3_000, "x");
        undated.as_object_mut().unwrap().remove("timestamp");
        for unsure in [unnamed, undated] {
            assert_eq!(key(&[go(), unsure.clone()]), None, "{unsure}");
            let next = human(T0 + 9_000, "清楚的");
            assert!(key(&[go(), unsure, next]) > first);
        }
        // Who sent it stands after its text. Cut off inside a very long one,
        // it has no sender, and no JSON either.
        let long = sent_mid_turn(T0 + 3_000, "x", &"长".repeat(400_000)).to_string();
        let mut cut = fold(&[go()]);
        let end = long.find("\"origin\"").unwrap();
        cut.feed(&long.as_bytes()[..end]);
        assert_eq!(cut.turn(EMPTY, LONG_AFTER).turn_key, None);
        cut = fold(&[go()]);
        cut.feed(long.as_bytes());
        assert!(cut.turn(EMPTY, LONG_AFTER).turn_key > first);
    }

    /// "Over" is what lets a reply stop the process. It has to be this
    /// turn's end, with nothing begun or about to begin after it.
    #[test]
    fn a_turn_is_over_only_until_something_follows_its_end() {
        let ended = |lines: &[Value]| fold(lines).ended();
        let done = vec![human(T0, "go"), says("好"), turn_over()];
        let then = |line: Value| ended(&[done.clone(), vec![line]].concat());
        assert_eq!(ended(&[]), Known::Unsure);
        // Some versions write no ends at all, so that one is missing means
        // nothing yet.
        assert_eq!(ended(&done[..2]), Known::Unsure);
        assert_eq!(ended(&done), Known::Yes);
        for next in [
            human(T0 + 1, "再来"),
            sent_mid_turn(T0 + 1, "x", "再来"),
            as_user(&note("a1", Some("completed"))),
            says("新回复"),
            launch("a1"),
        ] {
            assert_eq!(then(next.clone()), Known::No, "{next}");
        }
        let waiting = enqueued(&note("a1", Some("completed")));
        assert_eq!(then(waiting.clone()), Known::Unsure);
        let taken = json!({"type":"queue-operation","operation":"remove"});
        assert_eq!(
            ended(&[done.clone(), vec![waiting, taken]].concat()),
            Known::Yes
        );
        // Interrupted by a person: the turn is over, with no end written.
        assert_eq!(then(as_user("x")), Known::No);
        let mut stopped = as_user("[Request interrupted by user]");
        stopped["origin"] = Value::Null;
        assert_eq!(
            ended(&[done.clone(), vec![human(T0 + 1, "再来"), stopped]].concat()),
            Known::Yes
        );
        // `/usage` and the like start no turn.
        let typed = human(T0 + 1, "<command-name>/usage</command-name>");
        let shown = human(T0 + 1, "<local-command-stdout>x</local-command-stdout>");
        assert_eq!(then(typed.clone()), Known::No);
        assert_eq!(
            ended(&[done.clone(), vec![typed, shown]].concat()),
            Known::Yes
        );
    }

    /// The one rule for all three hosts. The marker elsewhere in a reply is
    /// not a question, and the whole paragraph is what its key is made of.
    #[test]
    fn only_a_last_paragraph_that_opens_with_the_marker_is_a_question() {
        assert_eq!(question_in("问：A？"), Some("问：A？"));
        assert_eq!(
            question_in("做完了。\n\n问：选哪个？\n- A\n- B\n\n"),
            Some("问：选哪个？\n- A\n- B")
        );
        assert_eq!(question_in("a\n \n  问：A？  \n"), Some("问：A？"));
        for none in ["", "做完了", "问：A？\n\n没事了", "请问：A？", "a\n问：A？"] {
            assert_eq!(question_in(none), None, "{none:?}");
        }
    }

    fn session(status: &str, state: &str, pid: Option<i32>) -> Session {
        let field = |word: &str| match word {
            "" => Field::Missing,
            "?" => Field::Unreadable,
            word => Field::Is(word.to_owned()),
        };
        Session {
            id: Some("1a2b3c4d".into()),
            session_id: "s".into(),
            kind: "background".into(),
            status: field(status),
            waiting_for: Field::Missing,
            state: field(state),
            pid: pid.map_or(Field::Missing, Field::Is),
        }
    }

    /// Every combination here was seen on a real session. Each wrong answer
    /// is a wrong message to a phone: a question nobody hears of, or "done"
    /// while work goes on.
    #[test]
    fn every_state_that_was_seen_means_what_it_meant() {
        let q = || Text::new("问：选 A 还是 B？");
        let replied = || Text::new("任务失败：缺少访问权限。");
        let over = Turn {
            ended: Known::Yes,
            agents: Known::No,
            shells: Known::No,
            reply: Some(replied()),
            ..Turn::default()
        };
        let asking = Turn {
            question: Some(q()),
            reply: Some(q()),
            ..over.clone()
        };
        let with_agent = |t: &Turn| Turn {
            agents: Known::Yes,
            agents_running: Known::Yes,
            ..t.clone()
        };
        // It may come back with a wake, and is not at work: its end was never
        // written, or what became of it is not known.
        let lost = |t: &Turn, agents_running| Turn {
            agents: Known::Yes,
            agents_running,
            ..t.clone()
        };
        let lost_over = lost(&over, Known::No);
        let lost_asking = lost(&asking, Known::No);
        let lost_unsure = lost(&over, Known::Unsure);
        let with_shell = Turn {
            shells: Known::Yes,
            ..over.clone()
        };
        let going = Turn {
            ended: Known::No,
            ..asking.clone()
        };
        let question = || Phase::Waiting(Wait::Question(q()));
        let attention = || Phase::Waiting(Wait::Attention(replied()));
        let up = Some(1);
        for (status, state, pid, t, gone, want) in [
            (
                "waiting",
                "blocked",
                up,
                &going,
                0,
                Phase::Waiting(Wait::Input),
            ),
            // A question outranks whatever runs beside it.
            ("busy", "working", up, &with_agent(&asking), 0, question()),
            ("busy", "blocked", up, &with_agent(&asking), 0, question()),
            ("idle", "blocked", up, &asking, 0, question()),
            ("", "blocked", up, &asking, 0, question()),
            // It was asked in a turn that another has followed.
            ("busy", "working", up, &going, 0, Phase::Working),
            ("idle", "working", up, &going, 0, Phase::Working),
            ("idle", "blocked", up, &over, 0, attention()),
            ("busy", "done", up, &with_shell, 0, Phase::Working),
            ("busy", "blocked", up, &with_agent(&over), 0, Phase::Working),
            ("idle", "done", up, &with_agent(&over), 0, Phase::Working),
            // Shown as working for good, its result would never be told.
            ("idle", "done", up, &lost_over, 0, Phase::TurnDone),
            ("idle", "blocked", up, &lost_over, 0, attention()),
            ("idle", "blocked", up, &lost_asking, 0, question()),
            ("idle", "done", up, &lost_unsure, 0, Phase::TurnDone),
            ("idle", "blocked", up, &lost_unsure, 0, attention()),
            // Busy with something it does not name is not done.
            ("busy", "done", up, &lost_over, 0, Phase::Working),
            ("busy", "done", up, &lost_unsure, 0, Phase::Working),
            ("busy", "working", up, &lost_unsure, 0, Phase::Working),
            // The list is some seconds behind the transcript.
            ("busy", "working", up, &over, 0, Phase::Working),
            ("idle", "done", up, &over, 0, Phase::TurnDone),
            ("idle", "done", up, &going, 0, Phase::Unknown),
            ("idle", "done", up, &Turn::default(), 0, Phase::Unknown),
            ("", "working", up, &over, 0, Phase::Unknown),
            ("idle", "stopped", up, &over, 0, Phase::Unknown),
            // Crashed. The daemon is back within about 13 seconds.
            ("", "working", None, &going, 1, Phase::Unknown),
            ("", "working", None, &going, 59, Phase::Unknown),
            ("", "working", None, &going, 60, Phase::Crashed),
            ("", "blocked", None, &asking, 600, question()),
            ("", "blocked", None, &over, 600, attention()),
            ("", "stopped", None, &asking, 1, Phase::Stopped),
            ("", "done", None, &over, 1, Phase::TurnDone),
            ("", "done", None, &asking, 1, question()),
            // Just after a stop the list can still say so.
            ("", "working", None, &over, 0, Phase::Unknown),
            ("?", "done", up, &over, 0, Phase::Unknown),
            ("idle", "?", up, &over, 0, Phase::Unknown),
            ("new", "done", up, &over, 0, Phase::Unknown),
            ("idle", "", up, &over, 0, Phase::Unknown),
        ] {
            let s = session(status, state, pid);
            let gone = pid.is_none().then(|| Duration::from_secs(gone));
            assert_eq!(
                phase(&s, t, gone),
                want,
                "{status}+{state} {pid:?} {gone:?}"
            );
        }
        let mut s = session("idle", "done", up);
        s.pid = Field::Unreadable;
        assert_eq!(phase(&s, &over, None), Phase::Unknown);
    }

    /// A session opened by hand has no state on the list. Without this its
    /// "waits for you" could never be cleared, but only for that kind: a
    /// background session without a state is one this build cannot read.
    #[test]
    fn an_idle_session_opened_by_hand_is_done_without_a_state() {
        let over = Turn {
            ended: Known::Yes,
            agents: Known::Unsure,
            ..Turn::default()
        };
        let of = |kind: &str, status: &str, t: &Turn| {
            let mut s = session(status, "", Some(1));
            s.kind = kind.to_owned();
            phase(&s, t, None)
        };
        assert_eq!(of("interactive", "idle", &over), Phase::TurnDone);
        for kind in ["background", "", "new"] {
            assert_eq!(of(kind, "idle", &over), Phase::Unknown, "{kind}");
        }
        let asking = Turn {
            question: Some(Text::new("问：A？")),
            ..over.clone()
        };
        assert_eq!(
            of("interactive", "idle", &asking),
            Phase::Waiting(Wait::Question(Text::new("问：A？")))
        );
        assert_eq!(
            of("interactive", "waiting", &over),
            Phase::Waiting(Wait::Input)
        );
        let working = Turn {
            shells: Known::Yes,
            ..over.clone()
        };
        assert_eq!(of("interactive", "idle", &working), Phase::Working);
        for ended in [Known::No, Known::Unsure] {
            let t = Turn {
                ended,
                ..over.clone()
            };
            assert_eq!(of("interactive", "idle", &t), Phase::Unknown);
        }
    }

    /// This alone decides if a reply has to be confirmed first. Wrongly no,
    /// and old subagents run their commands a second time.
    #[test]
    fn waking_is_safe_only_when_every_subagent_is_known_to_be_over() {
        let quiet = Turn {
            turn_key: Some("1".into()),
            agents: Known::No,
            recorded_agents: Known::No,
            shells: Known::Yes,
            ..Turn::default()
        };
        let stopped = |unfinished_agents| SessionOps {
            before_stop: Some(StopSnapshot {
                turn_key: Some("1".into()),
                unfinished_agents,
                ..StopSnapshot::default()
            }),
            ..SessionOps::default()
        };
        let none = SessionOps::default();
        let down = session("", "stopped", None);
        // An old shell keeps running by itself and is not started again.
        assert!(!resumes_agents(&none, Some(&down), &quiet));
        assert!(!resumes_agents(&none, None, &quiet));
        assert!(!resumes_agents(&stopped(Some(false)), Some(&down), &quiet));
        for before in [Some(true), None] {
            let ops = stopped(before);
            assert!(resumes_agents(&ops, Some(&down), &quiet), "{before:?}");
            // Somebody woke it on the Mac since, and they have all ended.
            let later = Turn {
                turn_key: Some("2".into()),
                ..quiet.clone()
            };
            assert!(!resumes_agents(&ops, Some(&down), &later));
            let lost = Turn {
                turn_key: None,
                ..quiet.clone()
            };
            assert!(resumes_agents(&ops, Some(&down), &lost));
        }
        // Stopped on the Mac, so there is only the transcript to go by. A
        // message that went through clears the record, never the agents.
        for recorded_agents in [Known::Yes, Known::Unsure] {
            let t = Turn {
                recorded_agents,
                ..quiet.clone()
            };
            for ops in [&none, &stopped(Some(false))] {
                assert!(resumes_agents(ops, Some(&down), &t), "{recorded_agents:?}");
            }
        }
        // Ended by itself while it waited. The job file can be gone by then,
        // so a proof that it lists none would never come.
        let blocked = session("", "blocked", None);
        let gone = Turn {
            agents: Known::Unsure,
            ..quiet.clone()
        };
        assert!(!resumes_agents(&none, Some(&blocked), &gone));
        assert_eq!(unfinished_agents(Some(&blocked), &gone), Known::No);
        assert!(resumes_agents(&stopped(Some(true)), Some(&blocked), &gone));
        for recorded_agents in [Known::Yes, Known::Unsure] {
            let t = Turn {
                recorded_agents,
                ..gone.clone()
            };
            assert!(resumes_agents(&none, Some(&blocked), &t));
            assert_eq!(unfinished_agents(Some(&blocked), &t), recorded_agents);
        }
        // Listed when its process went, it was still at work.
        let listed = Turn {
            agents: Known::Yes,
            ..quiet.clone()
        };
        assert!(resumes_agents(&none, Some(&blocked), &listed));
        // Running, or about to: what a stop and a wake would bring back.
        for s in [
            session("idle", "done", Some(1)),
            session("idle", "blocked", Some(1)),
            session("", "working", None),
            session("", "", None),
        ] {
            assert!(!resumes_agents(&none, Some(&s), &quiet));
            assert!(!resumes_agents(&stopped(Some(true)), Some(&s), &quiet));
            let t = Turn {
                agents: Known::Unsure,
                ..quiet.clone()
            };
            assert!(resumes_agents(&none, Some(&s), &t));
        }
    }

    /// The page's buttons, a typed message and a queued one all go by this.
    /// Every combination has one answer, worked out here a second way, and
    /// `Now` takes a reason for each of the things it depends on.
    #[test]
    fn every_combination_has_one_answer_on_taking_a_message() {
        let knowns = [Known::Yes, Known::No, Known::Unsure];
        let ask = || crate::store::Ask {
            id: "q".into(),
            questions: Vec::new(),
        };
        let mut now = Vec::new();
        for status in ["", "busy", "idle", "waiting", "new", "?"] {
            for state in ["", "working", "blocked", "done", "stopped", "new", "?"] {
                for pid in [Some(1), None] {
                    for ended in knowns {
                        for shells in knowns {
                            for agents_running in knowns {
                                for asks in [false, true] {
                                    let s = session(status, state, pid);
                                    let t = Turn {
                                        ended,
                                        shells,
                                        agents_running,
                                        ask: asks.then(ask),
                                        // About waking it, not about now.
                                        agents: Known::Yes,
                                        recorded_agents: Known::Yes,
                                        ..Turn::default()
                                    };
                                    let got = takes(&s, &t);
                                    let over = ended == Known::Yes;
                                    let alone = shells == Known::No && agents_running == Known::No;
                                    let readable = ["", "busy", "idle", "waiting"]
                                        .contains(&status)
                                        && ["working", "blocked", "done"].contains(&state);
                                    let want = match (pid, status, state) {
                                        (None, "", "done" | "stopped") => Takes::Now,
                                        (None, "", "blocked") if asks => Takes::Waiting,
                                        (None, "", "blocked") if over => Takes::Now,
                                        (None, ..) => Takes::Busy,
                                        _ if !readable => Takes::Busy,
                                        (_, "waiting", _) => Takes::Waiting,
                                        _ if over && !alone => Takes::Background,
                                        (_, "idle", "blocked" | "done") if over => Takes::Now,
                                        _ => Takes::Busy,
                                    };
                                    assert_eq!(got, want, "{s:?} {t:?}");
                                    if got == Takes::Now {
                                        now.push((status, state, pid));
                                    }
                                    for kind in ["interactive", "", "new"] {
                                        let mut s = s.clone();
                                        s.kind = kind.into();
                                        assert_eq!(takes(&s, &t), Takes::Busy, "{s:?}");
                                    }
                                    let mut s = s;
                                    s.pid = Field::Unreadable;
                                    assert_eq!(takes(&s, &t), Takes::Busy, "{s:?}");
                                }
                            }
                        }
                    }
                }
            }
        }
        now.dedup();
        now.sort_unstable();
        now.dedup();
        let up = Some(1);
        assert_eq!(
            now,
            [
                ("", "blocked", None),
                ("", "done", None),
                ("", "stopped", None),
                ("idle", "blocked", up),
                ("idle", "done", up),
            ]
        );
    }

    /// What a session writes when it ends by itself after hours of waiting:
    /// with no time on any of it, and the file's own time hours after the
    /// last message.
    fn farewell() -> [Value; 4] {
        [
            json!({"type":"last-prompt","lastPrompt":"继续","leafUuid":"x","sessionId":"s"}),
            json!({"type":"data-flow-records","records":[],"sessionId":"s","v":1}),
            json!({"type":"cost-state","totalCostUSD":1.5,"startTime":T0,"sessionId":"s"}),
            json!({"type":"last-prompt","lastPrompt":"别的话","leafUuid":"y","sessionId":"s"}),
        ]
    }

    /// Someone who answers the next morning answers the question from the
    /// night before. If leaving looked like a new message, a new turn or a
    /// half-written one, that answer could never be sent.
    #[test]
    fn what_a_session_writes_as_it_ends_by_itself_changes_nothing() {
        let call = json!({"type":"assistant","message":{"id":"m1","content":[{
            "type":"tool_use","id":"q1","name":"AskUserQuestion","input":{"questions":[{
                "question":"颜色？","header":"h","options":[{"label":"红","description":""}]}]}}]}});
        let asked = [human(T0, "做"), says("好。\n\n问：A 还是 B？"), turn_over()];
        let ended = |status: &str| {
            let word = attached(&note("a1", Some(status)));
            [
                vec![human(T0, "做"), launch("a1"), word],
                asked[1..].to_vec(),
            ]
            .concat()
        };
        for (name, lines) in [
            ("question", asked.to_vec()),
            ("done", vec![human(T0, "做"), says("做完了"), turn_over()]),
            ("native question", vec![human(T0, "做"), call]),
            (
                "running",
                vec![human(T0, "做"), launch("a1"), says("在做"), turn_over()],
            ),
            ("completed", ended("completed")),
            ("failed", ended("failed")),
            ("open turn", vec![human(T0, "做"), says("在做")]),
        ] {
            let before = fold(&lines);
            let after = fold(&[&lines[..], &farewell()].concat());
            assert!(!after.gaps, "{name}");
            for flight in [EMPTY, Flight::Stopped, Flight::Unreadable] {
                let turn = |fold: &Fold| fold.turn(flight, LONG_AFTER);
                assert_eq!(turn(&after), turn(&before), "{name} {flight:?}");
            }
            assert_eq!(after.last_message, before.last_message, "{name}");
        }
        let turn = fold(&[&asked[..], &farewell()].concat()).turn(EMPTY, LONG_AFTER);
        assert_eq!(turn.question, Some(Text::new("问：A 还是 B？")));
        assert_eq!((turn.ended, turn.recorded_agents), (Known::Yes, Known::No));

        // As it lies on disk: read to its end, and nobody has said anything.
        let dir = scratch("farewell");
        let path = dir.join("s.jsonl");
        write(&path, &asked);
        let from = std::fs::metadata(&path).unwrap().len();
        let mut log = Log::open(path.clone()).unwrap();
        let before = turn_of(&log, &Looks::same(Flight::Unreadable));
        write(&path, &[&asked[..], &farewell()].concat());
        assert_eq!(activity_in(&path, from), Some(Activity::default()));
        assert!(log.read_on().unwrap(), "the same file, only longer");
        let after = turn_of(&log, &Looks::same(Flight::Unreadable));
        let size = std::fs::metadata(&path).unwrap().len();
        assert_eq!(after.transcript_at, Some(size));
        let same = Turn {
            last_write: after.last_write,
            transcript_at: after.transcript_at,
            ..before
        };
        assert_eq!(after, same);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ao-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, lines: &[Value]) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(path, text).unwrap();
    }

    /// Reading on saves going through hundreds of megabytes again, but only
    /// of the same file. Half a line is not read yet, and an unread start
    /// may hold the launch of an agent still running.
    #[test]
    fn a_transcript_is_read_on_only_while_it_is_the_same_one() {
        let dir = scratch("log");
        let path = dir.join("s.jsonl");
        write(&path, &[human(T0, "一"), says("好")]);
        let mut log = Log::open(path.clone()).unwrap();
        let key = |log: &Log| log.fold.turn(EMPTY, LONG_AFTER).turn_key;
        let (first, at) = (key(&log), log.at);
        assert_eq!(at, std::fs::metadata(&path).unwrap().len());
        assert!(log.read_on().unwrap());

        let more = format!("{}\n", human(T0 + 5_000, "二"));
        let append = |text: &str| {
            use std::io::Write;
            let mut file = std::fs::File::options().append(true).open(&path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        append(&more[..40]);
        assert!(log.read_on().unwrap());
        assert_eq!((key(&log), log.at), (first.clone(), at));
        append(&more[40..]);
        assert!(log.read_on().unwrap());
        assert!(key(&log) > first);
        assert_eq!(log.at, at + more.len() as u64);

        // Rewritten longer in place, shorter, and replaced by another file.
        let long: Vec<Value> = (0..9).map(|_| says("另一段对话")).collect();
        write(&path, &long);
        assert!(!log.read_on().unwrap());
        let mut log = Log::open(path.clone()).unwrap();
        write(&path, &long[..2]);
        assert!(!log.read_on().unwrap());
        let mut log = Log::open(path.clone()).unwrap();
        std::fs::copy(&path, dir.join("new")).unwrap();
        std::fs::rename(dir.join("new"), &path).unwrap();
        assert!(!log.read_on().unwrap());

        let mut lines = vec![launch("a1")];
        lines.extend((0..200).map(|_| says("很长的对话")));
        lines.extend([human(T0, "go"), says("好"), turn_over()]);
        write(&path, &lines);
        let tail = Log::open_with(path.clone(), 4096, 2048).unwrap();
        let turn = turn_of(&tail, &Looks::same(EMPTY));
        assert_eq!((turn.agents, turn.ended), (Known::Unsure, Known::Yes));
        assert_eq!(turn.recorded_agents, Known::Unsure);
        assert_eq!(
            turn.transcript_at,
            std::fs::metadata(&path).ok().map(|m| m.len())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What was written while the session was being stopped decides if the
    /// message is still the next thing it should hear.
    #[test]
    fn anything_new_is_activity_and_what_cannot_be_read_is_no_answer() {
        let dir = scratch("activity");
        let path = dir.join("s.jsonl");
        let first = [human(T0, "go"), turn_over()];
        write(&path, &first);
        let from = std::fs::metadata(&path).unwrap().len();
        let since = |lines: &[Value]| {
            write(&path, &[&first[..], lines].concat());
            activity_in(&path, from)
        };
        let seen = |any, human, main| Some(Activity { any, human, main });
        assert_eq!(since(&[]), seen(false, false, false));
        let harmless = json!({"type":"last-prompt","lastPrompt":"go"});
        assert_eq!(since(&[harmless]), seen(false, false, false));
        let mut aside = says("子代理的回复");
        aside["isSidechain"] = true.into();
        assert_eq!(since(&[aside]), seen(false, false, false));
        let mut interrupted = human(T0 + 1, "[Request interrupted by user]");
        interrupted.as_object_mut().unwrap().remove("origin");
        // A stop reports the commands and subagents it ended, and that alone
        // is no work of the main session. Whatever else is told to it, or
        // taken off its queue, may have begun a turn that the stop cut off.
        let dequeued = json!({"type":"queue-operation","operation":"dequeue"});
        let killed = note("b1", Some("killed"));
        let both = format!("{killed}\n{}", note("b2", Some("completed")));
        let other = json!({"type":"system","subtype":"away_summary"});
        for (line, theirs, main) in [
            (human(T0 + 1, "新消息"), true, true),
            (sent_mid_turn(T0 + 1, "x", "新消息"), true, true),
            (enqueued("新消息"), true, true),
            (enqueued(&killed), false, false),
            (enqueued(&both), false, true),
            (enqueued(&note("a1", Some("completed"))), false, true),
            (enqueued(&note("a1", Some("failed"))), false, true),
            (enqueued(&note("a1", None)), false, true),
            (enqueued("<agent-message from=\"a1\">x"), false, true),
            (enqueued("<task-notification>"), false, true),
            (as_user(&killed), false, true),
            (attached(&killed), false, true),
            (dequeued, false, true),
            (other, false, false),
            (launch("a1"), false, true),
            (says("新回复"), false, true),
            (turn_over(), false, true),
            (interrupted, false, true),
        ] {
            assert_eq!(
                since(std::slice::from_ref(&line)),
                seen(true, theirs, main),
                "{line}"
            );
        }
        for bad in ["not json\n", "{\"type\":\"user\""] {
            write(&path, &first);
            let mut text = std::fs::read(&path).unwrap();
            text.extend(bad.as_bytes());
            std::fs::write(&path, text).unwrap();
            assert_eq!(activity_in(&path, from), None, "{bad:?}");
        }
        write(&path, &first);
        assert_eq!(activity_in(&path, from - 3), None, "inside a line");
        assert_eq!(activity_in(&path, from + 3), None, "past its end");
        assert_eq!(activity_in(&dir.join("gone"), 0), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// With no transcript to read, only the job file is left, and it can show
    /// what is running but never that nothing is.
    #[test]
    fn without_a_transcript_only_what_is_listed_is_known() {
        let known = [Known::Yes, Known::No, Known::Unsure];
        let each = known
            .iter()
            .flat_map(|a| known.iter().map(move |s| (*a, *s)));
        let flights = each.map(|(agents, shells)| Flight::Is { agents, shells });
        for flight in flights.chain([Flight::Stopped, Flight::Unreadable]) {
            let (agents, shells) = match flight {
                Flight::Is { agents, shells } => (agents, shells),
                _ => (Known::Unsure, Known::Unsure),
            };
            let yes = |known| match known {
                Known::Yes => Known::Yes,
                _ => Known::Unsure,
            };
            let want = Turn {
                agents: yes(agents),
                agents_running: yes(agents),
                shells: yes(shells),
                ..Turn::default()
            };
            assert_eq!(unread(flight), want, "{flight:?}");
        }
    }

    /// Every session ever asked about would stay in memory otherwise, with
    /// what was read of it. One asked about lately is about to be again.
    #[test]
    fn only_what_nobody_asks_about_any_more_is_forgotten() {
        let dir = scratch("forget");
        let path = dir.join("s.jsonl");
        write(&path, &[turn_over()]);
        let now = Instant::now() + IDLE * 2;
        let fill = |idle: usize, used: usize| {
            let log = |asked| Log {
                asked,
                ..Log::open(path.clone()).unwrap()
            };
            let idle = (0..idle).map(|n| (format!("idle-{n}"), log(now - IDLE)));
            let used = (0..used).map(|n| (format!("used-{n}"), log(now - IDLE / 2)));
            let mut logs: HashMap<_, _> = idle.chain(used).collect();
            forget_idle(&mut logs, now);
            let kept = |kind: &str| logs.keys().filter(|id| id.starts_with(kind)).count();
            (kept("idle"), kept("used"))
        };
        assert_eq!(fill(0, 300), (0, 300));
        assert_eq!(fill(100, 200), (0, 200));
        assert_eq!(fill(55, 200), (55, 200), "there is room");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Time alone clears only this doubt. One about a job file that cannot be
    /// read, or lists what is not known here, is just as large later on.
    #[test]
    fn only_the_time_since_it_began_makes_a_session_settling() {
        let quiet = [human(T0, "go"), says("好"), turn_over()];
        let at = fold(&quiet).started.unwrap();
        let settling = |lines: &[Value], flight, now| fold(lines).turn(flight, now).settling;
        assert!(settling(&quiet, EMPTY, at + 5_000));
        assert!(!settling(&quiet, EMPTY, at + 10_000), "it is sure");
        let odd = job(json!({"tasks":1,"kinds":["new"]}));
        let listed = job(json!({"tasks":1,"kinds":["local_agent"]}));
        for flight in [odd, listed, Flight::Unreadable, Flight::Stopped] {
            assert!(!settling(&quiet, flight, at + 5_000), "{flight:?}");
        }
        let failed = enqueued(&note("a1", Some("failed")));
        let had = [&quiet[..], &[launch("a1"), failed, turn_over()]].concat();
        assert!(!settling(&had, EMPTY, at + 5_000), "not the time alone");
        let mut torn = fold(&quiet);
        torn.feed(b"{\"type\":\"user\",\"toolUse\n");
        assert!(!torn.turn(EMPTY, at + 5_000).settling);
    }

    /// The window tells one permission request from the next by it, and the
    /// harness's filler after a stop must not replace the open question.
    #[test]
    fn the_call_still_out_and_the_real_reply_are_kept() {
        let call = |id: &str, command: &str| {
            json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}})
        };
        let result = |id: &str| {
            json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":id,"content":"x"}]}})
        };
        let tool = |lines: &[Value]| fold(lines).turn(EMPTY, LONG_AFTER).tool;
        let two = [call("a", "make one"), call("b", "make two")];
        assert!(tool(&two).unwrap().contains("make two"));
        let first = tool(&[&two[..], &[result("b")]].concat()).unwrap();
        assert!(
            first.starts_with("Bash ") && first.contains("make one"),
            "{first}"
        );
        assert_eq!(
            tool(&[&two[..], &[result("b"), result("a")]].concat()),
            None
        );

        let mut filler = says("No response requested.");
        filler["message"]["model"] = "<synthetic>".into();
        let lines = [
            human(T0, "go"),
            says("好。\n\n问：A？"),
            turn_over(),
            filler,
        ];
        let turn = fold(&lines).turn(EMPTY, LONG_AFTER);
        assert_eq!(turn.question, Some(Text::new("问：A？")));
        assert_eq!(turn.reply, Some(Text::new("好。\n\n问：A？")));
    }
}
