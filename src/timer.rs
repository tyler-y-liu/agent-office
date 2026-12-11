//! The clock on a running task, told to its owner. A PM that waits on
//! subagents has no turn to look at a clock in, and one whose helper waits on
//! a hung command looks idle, so neither can be left to time itself.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pixtuoid_core::{ActivityState, AgentId, AgentSlot, SceneState};

use crate::panel;
use crate::tasks::{TaskView, TaskViews};

/// How often a long task is told of. Only told: long work is not stopped.
pub(crate) const TASK_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);
/// The multiples of [`TASK_LIMIT`] that are told. A long task that is fine
/// was told of every two hours, up to thirteen times a day, and its owner
/// learnt to skip them; past the last one the stall alarm still
/// stands.
const TOLD_AT: [u64; 3] = [1, 2, 4];
/// Work killed with its host never says it ended: nothing written for this
/// long is left alone, or it would be told of for ever.
const GIVEN_UP: Duration = Duration::from_secs(4 * 60 * 60);

const STALLED: &str = "stalled:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    pub agent: AgentId,
    /// The same for as long as it is the same news, across restarts too.
    pub key: String,
    pub text: String,
}

impl Alarm {
    pub fn is_stall(&self) -> bool {
        self.key.starts_with(STALLED)
    }
}

/// What is due at `now` in `scene`, as the panel draws it before it hides
/// sessions that have idled long: a task can hang behind one of those.
/// `stalled` is how long nothing may be written before it is told.
pub fn due(
    scene: &SceneState,
    views: &TaskViews,
    now: SystemTime,
    stalled: Duration,
) -> Vec<Alarm> {
    let mut out = Vec::new();
    for lead in scene.agents.values() {
        if lead.parent_id.is_some() || lead.exiting_at.is_some() {
            continue;
        }
        let Some(view) = views.get(&lead.agent_id) else {
            continue;
        };
        let helpers: Vec<&AgentSlot> = scene
            .agents
            .values()
            .filter(|s| s.exiting_at.is_none() && leads(scene, lead.agent_id, s))
            .collect();
        // Waiting on its owner is told of already.
        let asks = |s: &AgentSlot| matches!(s.state, ActivityState::RequiresAction { .. });
        if !unfinished(lead, view, now) || helpers.iter().any(|s| asks(s)) {
            continue;
        }
        let written = helpers
            .iter()
            .filter_map(|s| views.get(&s.agent_id)?.written_at)
            .chain(view.written_at)
            .max();
        let Some(written) = written else { continue };
        let quiet = now.duration_since(written).unwrap_or_default();
        if quiet >= GIVEN_UP.max(stalled * 2) {
            continue;
        }
        let mut tell = |key: String, text: String| {
            out.push(Alarm {
                agent: lead.agent_id,
                key,
                text,
            });
        };
        if let Some(started) = view.turn_started {
            let took = now.duration_since(started).unwrap_or_default();
            let times = took.as_secs() / TASK_LIMIT.as_secs();
            if TOLD_AT.contains(&times) {
                let hours = times * TASK_LIMIT.as_secs() / 3600;
                tell(
                    format!("over:{}:{times}", secs(started)),
                    crate::tr!(
                        "这个任务已经跑了 {hours} 小时，还没结束。看看要不要让它收尾",
                        "This task has run for {hours} hours and is not done. See whether it should wrap up"
                    ),
                );
            }
        }
        // A turn the hook has just begun is not quiet since the transcript
        // was last read. Only this check: the key and `GIVEN_UP` stay on the
        // transcript, so a restart neither re-tells nor revives a dead task.
        // The slot's clock only when it is not the replay's: that one says
        // "just now" for every task after a restart.
        let in_state = view
            .state_since
            .map_or(Duration::MAX, |at| now.duration_since(at).unwrap_or_default());
        if quiet.min(in_state) >= stalled {
            let minutes = stalled.as_secs() / 60;
            tell(
                format!("{STALLED}{}", secs(written)),
                crate::tr!(
                    "{minutes} 分钟没有新进展，但任务还没结束，可能卡住了",
                    "Nothing new for {minutes} minutes and the task is not done; it may be stuck"
                ),
            );
        }
    }
    out
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether `lead` is above `slot`, at any depth.
fn leads(scene: &SceneState, lead: AgentId, slot: &AgentSlot) -> bool {
    let mut at = slot.parent_id;
    // Bounded: a corrupt parent cycle must not hang the window.
    for _ in 0..scene.agents.len() {
        match at {
            Some(id) if id == lead => return true,
            Some(id) => at = scene.agents.get(&id).and_then(|s| s.parent_id),
            None => return false,
        }
    }
    false
}

fn unfinished(lead: &AgentSlot, view: &TaskView, now: SystemTime) -> bool {
    // Timed from its own notice: a later turn writes to the transcript, but
    // says nothing of a helper that was killed with its host.
    let waits = view
        .helpers_wait
        .is_some_and(|at| now.duration_since(at).unwrap_or_default() < GIVEN_UP);
    // A dev server left running is not a task, so a session's own background
    // command only counts in a role, which was given one to finish.
    let background = waits || (view.background && view.role.is_some());
    // Read but not answered, a question is still the owner's to answer, and
    // the office may by then draw its session working.
    let asked = view.needs_task || view.asks || view.summary_asks();
    match &lead.state {
        ActivityState::RequiresAction { .. } => false,
        ActivityState::Running { item } => match item.as_ref().and_then(|i| i.detail.as_deref()) {
            Some(panel::ON_TODO) => false,
            Some(panel::ON_HELPERS) => !asked,
            Some(panel::ON_BACKGROUND) => background && !asked,
            _ => true,
        },
        ActivityState::Idle => background && !asked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::Role;
    use pixtuoid_core::Reducer;
    use pixtuoid_core::source::{AgentEvent, Transport};
    use pixtuoid_core::state::{ToolKind, ToolUse};
    use std::sync::Arc;

    const LIMIT: Duration = Duration::from_secs(20 * 60);

    /// `m` minutes into the task.
    fn min(m: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000 + m * 60)
    }

    fn office() -> (SceneState, AgentId, AgentId) {
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let mut start = |sid: &str, parent_id| {
            let agent_id = AgentId::from_parts(crate::pipeline::CC_SOURCE, sid);
            let event = AgentEvent::SessionStart {
                agent_id,
                source: crate::pipeline::CC_SOURCE.into(),
                session_id: sid.into(),
                cwd: "/repo".into(),
                parent_id,
            };
            r.apply(&mut scene, event, min(0), Transport::Hook);
            agent_id
        };
        let lead = start("lead", None);
        let helper = start("helper", Some(lead));
        (scene, lead, helper)
    }

    fn running(detail: Option<&str>) -> ActivityState {
        ActivityState::Running {
            item: detail.map(|d| ToolUse {
                tool_use_id: None,
                detail: Some(d.into()),
                kind: ToolKind::Other,
            }),
        }
    }

    fn wrote(m: u64) -> TaskView {
        TaskView {
            turn_started: Some(min(0)),
            written_at: Some(min(m)),
            ..TaskView::default()
        }
    }

    fn keys(scene: &SceneState, views: &[(AgentId, TaskView)], now: u64) -> Vec<String> {
        let views: TaskViews = Arc::new(views.iter().cloned().collect());
        due(scene, &views, min(now), LIMIT)
            .into_iter()
            .map(|a| {
                assert_eq!(scene.agents[&a.agent].parent_id, None, "told of the task");
                a.key.split(':').next().unwrap().to_owned() + a.key.rsplit(':').next().unwrap()
            })
            .collect()
    }

    /// A long task is worth telling its owner of, though it goes on: told
    /// every two hours for ever, the twelfth was skipped like the rest, so it
    /// backs off and stops.
    #[test]
    fn a_busy_task_is_told_of_at_two_four_and_eight_hours_only() {
        let (mut scene, lead, helper) = office();
        scene.agents.get_mut(&lead).unwrap().state = running(Some(panel::ON_HELPERS));
        scene.agents.get_mut(&helper).unwrap().state = running(None);
        let told = |now| keys(&scene, &[(lead, wrote(1)), (helper, wrote(now))], now);
        assert!(told(119).is_empty());
        assert_eq!(told(120), ["over1"]);
        assert_eq!(told(239), ["over1"], "the same news");
        assert_eq!(told(240), ["over2"]);
        assert!(told(360).is_empty(), "six hours is not told");
        assert_eq!(told(480), ["over4"]);
        assert!(told(600).is_empty(), "nor anything after eight");
        assert!(told(960).is_empty());
    }

    /// The hook marks a new turn at once, and the transcript is read up to a
    /// tick later: timed from the last turn's write, a turn one second old was
    /// told 「没有新进展」 the moment it was sent. Left in that state, it is.
    /// The clock is the view's, which the tasks loop vouches for.
    #[test]
    fn a_turn_just_begun_is_not_told_as_stalled() {
        let (mut scene, lead, helper) = office();
        scene.agents.remove(&helper);
        scene.agents.get_mut(&lead).unwrap().state = running(None);
        let begun = TaskView {
            state_since: Some(min(52) - Duration::from_secs(1)),
            ..wrote(0)
        };
        assert!(keys(&scene, &[(lead, begun.clone())], 52).is_empty());
        let told = keys(&scene, &[(lead, begun)], 72);
        let key = format!("stalled{}", secs(min(0)));
        assert_eq!(told, [key], "keyed by the transcript's write");
    }

    /// After a restart the slot's clock is the replay's, which says every
    /// task just began: capped by it, a task already hung was told twenty
    /// minutes late, and with the office reinstalled on every merge, often
    /// never. With no trusted clock the transcript alone decides; a slot's
    /// own clock still holds a turn just begun back.
    #[test]
    fn a_task_hung_across_a_restart_is_told_without_the_slot_clock() {
        let (mut scene, lead, helper) = office();
        scene.agents.remove(&helper);
        let slot = scene.agents.get_mut(&lead).unwrap();
        slot.state = running(None);
        // What the replay leaves: the slot reads as begun at the restart.
        slot.state_started_at = min(70);
        let told = keys(&scene, &[(lead, wrote(50))], 71);
        assert_eq!(told, [format!("stalled{}", secs(min(50)))]);
        let begun = TaskView {
            state_since: Some(min(71) - Duration::from_secs(1)),
            ..wrote(50)
        };
        assert!(keys(&scene, &[(lead, begun)], 71).is_empty());
    }

    /// The night the kitchen task hung, its PM was idle behind a subagent that
    /// waited on a test that never ended, so it looked like any finished one.
    #[test]
    fn a_task_hung_behind_an_idle_pm_is_told_of() {
        let (mut scene, lead, helper) = office();
        scene.agents.remove(&helper);
        scene.agents.get_mut(&lead).unwrap().state = ActivityState::Idle;
        let waits = TaskView {
            helpers_wait: Some(min(30)),
            ..wrote(30)
        };
        assert!(keys(&scene, &[(lead, waits.clone())], 49).is_empty());
        let told = keys(&scene, &[(lead, waits.clone())], 50);
        assert_eq!(told.len(), 1);
        assert!(told[0].starts_with("stalled"));
        // Past the hour after which the office stops drawing it.
        let late = keys(&scene, &[(lead, waits.clone())], 125);
        assert!(late.contains(&"over1".to_owned()), "{late:?}");
        assert!(
            keys(&scene, &[(lead, waits)], 30 + 4 * 60).is_empty(),
            "work killed with its host is not told of for ever"
        );
        let later = TaskView {
            helpers_wait: Some(min(30)),
            ..wrote(300)
        };
        assert!(
            keys(&scene, &[(lead, later)], 330).is_empty(),
            "nor again after each later turn"
        );
    }

    /// An alarm for work that is done, or that already waits on its owner,
    /// teaches them to ignore the next one.
    #[test]
    fn finished_or_waiting_work_and_a_dev_server_are_left_alone() {
        let (mut scene, lead, helper) = office();
        let mut told = |state: ActivityState, helper_state, view: TaskView| {
            scene.agents.get_mut(&lead).unwrap().state = state;
            scene.agents.get_mut(&helper).unwrap().state = helper_state;
            keys(&scene, &[(lead, view)], 150)
        };
        let asks = || ActivityState::RequiresAction { reason: None };
        let idle = ActivityState::Idle;
        let server = TaskView {
            background: true,
            ..wrote(100)
        };
        assert!(
            told(idle.clone(), idle.clone(), wrote(100)).is_empty(),
            "done"
        );
        assert!(told(asks(), idle.clone(), wrote(100)).is_empty(), "asks");
        assert!(
            told(running(None), asks(), wrote(100)).is_empty(),
            "helper asks"
        );
        assert!(
            told(running(Some(panel::ON_TODO)), idle.clone(), wrote(100)).is_empty(),
            "only its plan is open"
        );
        let drawn = running(Some(panel::ON_BACKGROUND));
        assert!(told(drawn.clone(), idle.clone(), server.clone()).is_empty());
        // Opened but not answered, the office draws these as working.
        for state in [
            idle.clone(),
            drawn.clone(),
            running(Some(panel::ON_HELPERS)),
        ] {
            let question = TaskView {
                asks: true,
                helpers_wait: Some(min(100)),
                ..server.clone()
            };
            assert!(told(state, idle.clone(), question).is_empty(), "asked");
        }
        let role = TaskView {
            role: Some(Role::Pm),
            ..server
        };
        assert_eq!(
            told(drawn, idle, role).len(),
            2,
            "a role's command is its task"
        );
    }
}
