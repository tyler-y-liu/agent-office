use std::time::{Duration, SystemTime};

use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use pixtuoid_core::AgentId;
use pixtuoid_core::source::AgentEvent;
use pixtuoid_core::source::Source;
use pixtuoid_core::source::Transport;
use pixtuoid_core::source::codex::CodexSource;
use pixtuoid_core::source::jsonl::ChildEndUnclaims;

use crate::{fast_watch, write_lines};

#[tokio::test]
async fn in_flight_multi_turn_codex_child_revives_and_relinks_via_unclaim() {
    use pixtuoid_core::source::decoder::decode_hook_payload;
    use pixtuoid_core::state::reducer::{CHILD_END_GATE_TTL, EXIT_GRACE_WINDOW};
    use pixtuoid_core::{Reducer, SceneState};

    fast_watch();
    let dir = TempDir::new().unwrap();
    let sessions_root = dir.path().to_path_buf();
    let child_uuid = "0e000000-0000-7000-8000-0000000000e1";
    let rollout = sessions_root.join(format!("rollout-2026-06-11T10-00-00-{child_uuid}.jsonl"));
    let parent = AgentId::from_parts("codex", "parent-sess");
    let child = AgentId::from_parts("codex", child_uuid);

    let mut scene = SceneState::uniform(4);
    let mut r = Reducer::new();
    let apply_hook = |r: &mut Reducer, scene: &mut SceneState, payload: serde_json::Value| {
        for ev in decode_hook_payload(payload).expect("hook payload decodes") {
            r.apply(scene, ev, SystemTime::now(), Transport::Hook);
        }
    };

    apply_hook(
        &mut r,
        &mut scene,
        serde_json::json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "parent-sess",
            "_pixtuoid_source": "codex",
            "cwd": "/repo",
        }),
    );
    apply_hook(
        &mut r,
        &mut scene,
        serde_json::json!({
            "hook_event_name": "SubagentStart",
            "session_id": "parent-sess",
            "agent_id": child_uuid,
            "cwd": "/repo",
            "_pixtuoid_source": "codex",
        }),
    );
    assert_eq!(
        scene.agents.get(&child).map(|s| s.parent_id),
        Some(Some(parent)),
        "first life: the child registers with the parent link"
    );

    let unclaims = ChildEndUnclaims::new();
    let src = CodexSource {
        sessions_root,
        child_end_unclaims: Some(unclaims.clone()),
    };
    let (tx, mut rx) = mpsc::channel::<(Transport, AgentEvent)>(64);
    let watcher_task = tokio::spawn(async move { Box::new(src).run(tx).await });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let meta = serde_json::json!({
        "type": "session_meta",
        "payload": { "id": child_uuid, "cwd": "/repo" }
    });
    let work = serde_json::json!({
        "type": "event_msg",
        "payload": { "type": "task_started", "turn_id": "t1" }
    });
    write_lines(&rollout, &[meta, work.clone()]).await;
    let mut claimed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline && !claimed {
        if let Ok(Some((transport, ev))) =
            tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
        {
            claimed = matches!(
                &ev,
                AgentEvent::SessionStart { agent_id, .. } if *agent_id == child
            );
            r.apply(&mut scene, ev, SystemTime::now(), transport);
        }
    }
    assert!(claimed, "the watcher must claim the child's flat rollout");

    apply_hook(
        &mut r,
        &mut scene,
        serde_json::json!({
            "hook_event_name": "SubagentStop",
            "session_id": "parent-sess",
            "agent_id": child_uuid,
            "_pixtuoid_source": "codex",
        }),
    );
    unclaims.push(child);
    r.tick(
        &mut scene,
        SystemTime::now() + EXIT_GRACE_WINDOW + Duration::from_secs(1),
    );
    assert!(
        !scene.agents.contains_key(&child),
        "the child's first life is GC'd after the SubagentStop"
    );

    let mut relinked = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline && !relinked {
        let mut f = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .await
            .unwrap();
        f.write_all(format!("{work}\n").as_bytes()).await.unwrap();
        f.flush().await.unwrap();
        drop(f);
        let wait_until = tokio::time::Instant::now() + Duration::from_millis(300);
        while tokio::time::Instant::now() < wait_until {
            if let Ok(Some((transport, ev))) =
                tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                // Inside the end gate a transcript start of the child is its
                // echo (#244).
                let turn = SystemTime::now() + CHILD_END_GATE_TTL;
                r.apply(&mut scene, ev, turn, transport);
                relinked = scene.agents.get(&child).map(|s| s.parent_id) == Some(Some(parent));
                if relinked {
                    break;
                }
            }
        }
    }
    assert!(
        scene.agents.contains_key(&child),
        "turn N+1 must re-register the child through the released claim"
    );
    assert_eq!(
        scene.agents.get(&child).map(|s| s.parent_id),
        Some(Some(parent)),
        "the revived child must re-link to the remembered parent (the #249 \
         ledger), not register as an orphan"
    );
    watcher_task.abort();
}

/// agent-office: a CC subagent's lines, stamped now so a first sight reads
/// them as live.
fn cc_child_line(kind: &str, tool_use_id: &str) -> serde_json::Value {
    let ts = chrono_now();
    match kind {
        "work" => serde_json::json!({
            "type": "assistant", "timestamp": ts, "cwd": "/repo", "isSidechain": true,
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": tool_use_id, "name": "Read", "input": {"file_path": "/repo/a"}}
            ]}
        }),
        "hand_back" => serde_json::json!({
            "type": "user", "timestamp": ts, "cwd": "/repo", "isSidechain": true, "toolEndsTurn": true,
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": tool_use_id, "content": "done"}
            ]}
        }),
        _ => unreachable!(),
    }
}

fn chrono_now() -> String {
    // RFC 3339 in UTC, the shape CC writes, without a date crate.
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

async fn append_line(path: &std::path::Path, line: &serde_json::Value) {
    let mut f = tokio::fs::OpenOptions::new().append(true).open(path).await.unwrap();
    f.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    f.flush().await.unwrap();
}

/// agent-office: drain the watcher into the reducer at `at` until `done`
/// holds or `within` runs out. Returns whether `done` held.
async fn pump(
    rx: &mut mpsc::Receiver<(Transport, AgentEvent)>,
    r: &mut pixtuoid_core::Reducer,
    scene: &mut pixtuoid_core::SceneState,
    at: SystemTime,
    within: Duration,
    done: impl Fn(&pixtuoid_core::SceneState) -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some((tp, ev))) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            r.apply(scene, ev, at, tp);
        }
        if done(scene) {
            return true;
        }
    }
    done(scene)
}

const CC_PARENT: &str = "01000000-0000-7000-8000-0000000000cc";

fn cc_child_hook(at: SystemTime, r: &mut pixtuoid_core::Reducer, scene: &mut pixtuoid_core::SceneState) {
    for ev in pixtuoid_core::source::decoder::decode_hook_payload(serde_json::json!({
        "hook_event_name": "PreToolUse", "session_id": CC_PARENT, "agent_id": "a0000000000000003",
        "cwd": "/repo", "tool_name": "Read", "tool_use_id": "toolu_w2",
        "tool_input": {"file_path": "/repo/b"}, "_pixtuoid_source": "claude-code",
    }))
    .unwrap()
    {
        r.apply(scene, ev, at, Transport::Hook);
    }
}

/// agent-office: the real CC watcher on real files. A subagent's hand-back
/// line, appended live, walks it out within one watch pass — no SubagentStop
/// comes for it. Woken 6 s later, its transcript's re-registration is refused
/// as the dead life's echo (CHILD_END_GATE_TTL), but its PreToolUse hook
/// seats it again under its parent, and the claim the echo re-took keeps
/// feeding it: its next hand-back ends it again.
#[tokio::test]
async fn a_live_cc_hand_back_ends_the_subagent_and_a_hook_brings_it_back() {
    use pixtuoid_core::state::reducer::EXIT_GRACE_WINDOW;
    use pixtuoid_core::{Reducer, SceneState};
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let proj = root.join("-repo");
    let sub = proj.join(CC_PARENT).join("subagents");
    tokio::fs::create_dir_all(&sub).await.unwrap();
    let parent_file = proj.join(format!("{CC_PARENT}.jsonl"));
    let child_file = sub.join("agent-a0000000000000003.jsonl");
    let parent = AgentId::from_parts("claude-code", CC_PARENT);
    let child = AgentId::from_parts("claude-code", "agent-a0000000000000003");

    let (tx, mut rx) = mpsc::channel::<(Transport, AgentEvent)>(64);
    let watcher = crate::cc_watcher(root.clone());
    let handle = tokio::spawn(async move { watcher.run(tx).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut scene = SceneState::uniform(4);
    let mut r = Reducer::new();
    let t0 = SystemTime::now();
    write_lines(&parent_file, &[crate::cc_session_start_line(CC_PARENT, "/repo")]).await;
    write_lines(&child_file, &[cc_child_line("work", "toolu_1")]).await;
    let seated = |s: &SceneState| {
        s.agents.get(&parent).is_some()
            && s.agents.get(&child).is_some_and(|c| c.parent_id == Some(parent))
    };
    assert!(
        pump(&mut rx, &mut r, &mut scene, t0, Duration::from_secs(10), seated).await,
        "the working subagent is seated under its parent"
    );

    append_line(&child_file, &cc_child_line("hand_back", "toolu_1")).await;
    let appended = std::time::Instant::now();
    let walking = |s: &SceneState| s.agents.get(&child).is_some_and(|c| c.exiting_at.is_some());
    let hb = t0 + Duration::from_secs(1);
    assert!(
        pump(&mut rx, &mut r, &mut scene, hb, Duration::from_secs(10), walking).await,
        "the hand-back walks it out"
    );
    eprintln!("hand-back to walkout: {:?}", appended.elapsed());
    r.tick(&mut scene, hb + EXIT_GRACE_WINDOW + Duration::from_millis(100));
    assert!(!scene.agents.contains_key(&child));
    assert!(scene.agents.contains_key(&parent), "the parent stays");

    let wake = hb + Duration::from_secs(6);
    append_line(&child_file, &cc_child_line("work", "toolu_w2")).await;
    pump(&mut rx, &mut r, &mut scene, wake, Duration::from_secs(2), |_| false).await;
    assert!(
        !scene.agents.contains_key(&child),
        "the transcript alone does not re-seat it inside the end gate"
    );
    cc_child_hook(wake, &mut r, &mut scene);
    assert_eq!(
        scene.agents.get(&child).map(|c| c.parent_id),
        Some(Some(parent)),
        "its hook seats it again under its parent"
    );

    append_line(&child_file, &cc_child_line("hand_back", "toolu_w2")).await;
    assert!(
        pump(&mut rx, &mut r, &mut scene, wake + Duration::from_secs(10), Duration::from_secs(10), walking).await,
        "its second hand-back, on the re-taken claim, ends it again"
    );
    handle.abort();
}

/// agent-office: pins the boot replay. A subagent that handed back and was
/// woken before agent-office started is replayed from its transcript's start:
/// the hand-back in the middle ends it, and the lines after it land on no
/// slot, so it is not shown until its next hook, which seats it under its
/// parent.
#[tokio::test]
async fn a_boot_replay_through_a_mid_transcript_hand_back_hides_a_woken_subagent_until_its_hook() {
    use pixtuoid_core::state::reducer::EXIT_GRACE_WINDOW;
    use pixtuoid_core::{Reducer, SceneState};
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let proj = root.join("-repo");
    let sub = proj.join(CC_PARENT).join("subagents");
    tokio::fs::create_dir_all(&sub).await.unwrap();
    let parent_file = proj.join(format!("{CC_PARENT}.jsonl"));
    let child_file = sub.join("agent-a0000000000000003.jsonl");
    let parent = AgentId::from_parts("claude-code", CC_PARENT);
    let child = AgentId::from_parts("claude-code", "agent-a0000000000000003");
    write_lines(&parent_file, &[crate::cc_session_start_line(CC_PARENT, "/repo")]).await;
    write_lines(
        &child_file,
        &[
            cc_child_line("work", "toolu_1"),
            cc_child_line("hand_back", "toolu_1"),
            cc_child_line("work", "toolu_w2"),
        ],
    )
    .await;
    #[cfg(unix)]
    std::fs::File::open(&root).unwrap().sync_all().unwrap();

    let (tx, mut rx) = mpsc::channel::<(Transport, AgentEvent)>(64);
    let watcher = crate::cc_watcher(root.clone()).with_initial_window(Duration::from_secs(3600));
    let handle = tokio::spawn(async move { watcher.run(tx).await });
    let mut scene = SceneState::uniform(4);
    let mut r = Reducer::new();
    let boot = SystemTime::now();
    let replayed = |s: &SceneState| {
        s.agents.contains_key(&parent)
            && s.agents.get(&child).is_some_and(|c| c.exiting_at.is_some())
    };
    assert!(
        pump(&mut rx, &mut r, &mut scene, boot, Duration::from_secs(10), replayed).await,
        "the replay seats the subagent and its mid-file hand-back walks it out"
    );
    r.tick(&mut scene, boot + EXIT_GRACE_WINDOW + Duration::from_millis(100));
    assert!(!scene.agents.contains_key(&child), "the woken subagent is not shown");

    cc_child_hook(boot + Duration::from_secs(6), &mut r, &mut scene);
    assert_eq!(
        scene.agents.get(&child).map(|c| c.parent_id),
        Some(Some(parent)),
        "its next hook shows it under its parent"
    );
    handle.abort();
}
