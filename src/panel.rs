//! The always-on task list beside the office: one card per agent, its
//! subagents under it, grouped by what each needs from you — waiting on you
//! first — and each group named after where its agents are in the office.

use std::collections::HashMap;
use std::time::SystemTime;

use pixtuoid_core::sprite::Rgb;
use pixtuoid_core::{ActivityState, AgentId, AgentSlot, SceneState, ToolKind, ToolUse};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Widget};

use crate::tasks::{TaskView, TaskViews, ago};
use crate::text::{one_line, truncate_cells};

const DIM: Color = Color::Rgb(0x8a, 0x8f, 0x98);
const TEXT: Color = Color::Rgb(0xe6, 0xe6, 0xe6);
const TASK: Color = Color::Rgb(0xff, 0xe8, 0xa3);
/// Waiting and working in the office's own badge colours (the harbour
/// theme's), so a card and its figure's name read as the same state.
pub const WAIT: Color = Color::Rgb(0xe0, 0xaf, 0x68);
const WORK: Color = Color::Rgb(0x9e, 0xce, 0x6a);
const STUCK: Color = Color::Rgb(0xf7, 0x76, 0x8e);
/// Done and waiting to be read: a cool ice blue, where the task text's pale
/// yellow sat beside the waiting amber and read as one more wait.
pub const DONE: Color = Color::Rgb(0xa6, 0xd8, 0xff);
const SELECTED_BG: Color = Color::Rgb(0x2a, 0x2f, 0x3a);
/// The panel's own background, which a faded card's colours sink toward.
const PANEL_BG: Color = Color::Rgb(0x16, 0x18, 0x1d);
/// A card waiting on you sits on a solid warm ground: it is the one to act on.
const WAIT_BG: Color = Color::Rgb(0x4a, 0x30, 0x1e);
const WAIT_HOVER_BG: Color = Color::Rgb(0x52, 0x37, 0x24);
const WAIT_SELECTED_BG: Color = Color::Rgb(0x5e, 0x3e, 0x28);
/// Secondary text on that warm ground, where [`DIM`] fell to 3.7:1.
const DIM_ON_WAIT: Color = Color::Rgb(0xb8, 0xbc, 0xc4);
/// A worker with a post: a neutral avatar, its chip says who it is.
const ROLE_AVATAR: Color = Color::Rgb(0x6b, 0x71, 0x7e);
/// The card under the pointer, which a click selects.
const HOVER_BG: Color = Color::Rgb(0x1f, 0x23, 0x2b);
/// A role or host chip under the pointer.
const CHIP_HOVER_BG: Color = Color::Rgb(0x38, 0x40, 0x4f);
/// How far an idle card's colours sink into the panel: it needs nothing,
/// but its dim text must still read (past this it fell near 2:1).
const IDLE_FADE: f32 = 0.35;
/// Text on a coloured chip or avatar.
const CHIP_INK: Color = Color::Rgb(0x16, 0x18, 0x1d);

#[derive(Debug, Default)]
pub struct PanelState {
    pub selected: Option<AgentId>,
    pub expanded: bool,
    /// When you last opened each session from here, or looked at it in the
    /// desktop app ([`crate::desktop::mark_read`]): what it had done by then
    /// is read.
    pub seen: HashMap<AgentId, SystemTime>,
    /// The first row of cards shown: the wheel moves it, and a new
    /// selection moves it as far as it takes to show that card.
    pub scroll: usize,
    /// The last drawn list's bound, so easing stops at its last row too.
    pub(crate) scroll_max: Option<usize>,
    /// Bring the selected card into view on the next draw. Only when the
    /// selection or its size changes, so the wheel can scroll away from it.
    pub reveal: bool,
    /// The card under the pointer.
    pub hovered: Option<AgentId>,
    /// The role chip under the pointer, lit like a card before it is clicked.
    pub hovered_role: Option<crate::roles::Role>,
    /// The host chip under the pointer.
    pub hovered_host: Option<crate::roles::Backend>,
    /// Task lines are summarized: a raw one is then marked as not yet.
    pub summaries: bool,
    /// Claude Code's hooks are in, as of the start.
    pub hooks: bool,
    /// The office's roles are installed as agents, as of the start.
    pub roles: bool,
    /// The role bar's hosts: the one a click dispatches into, and whether the
    /// other one could take a dispatch too. `None` leaves the bar out.
    /// What the role bar shows: the hosts it offers, the one a click would
    /// dispatch into, and the repository.
    pub bar: Option<crate::core::DispatchBar>,
}

impl PanelState {
    /// Scroll the cards by `rows`, down when positive; the draw keeps it
    /// within the cards.
    pub fn scroll_by(&mut self, rows: isize) {
        let next = self.scroll.saturating_add_signed(rows);
        self.scroll = self.scroll_max.map_or(next, |max| next.min(max));
        self.reveal = false;
    }
}

/// The item of a session drawn working while its subagents run
/// ([`crate::core::working_through_helpers`]): its own turn is over, so it
/// is waiting on them, not thinking.
pub const ON_HELPERS: &str = "agent-office:on-helpers";
/// The item of a session whose model turn ended while its background task runs.
pub const ON_BACKGROUND: &str = "agent-office:on-background";
/// The item of a session whose model turn ended while its plan still has the
/// current item in progress.
pub const ON_TODO: &str = "agent-office:on-todo";

/// Whether `slot` is idle without ever having run a turn: opened and not yet
/// given anything to do, so it has no result to read. Its transcript holds
/// no prompt, no reply and no outcome (the reply is read too, as a long
/// transcript's first read can start past its prompt).
pub fn never_ran(slot: &AgentSlot, view: Option<&TaskView>) -> bool {
    matches!(slot.state, ActivityState::Idle)
        && view.is_none_or(|v| v.prompt.is_none() && v.reply.is_none() && v.outcome.is_none())
}

/// Whether `slot` is idle and was opened since it went idle: its result is
/// read, so it no longer waits in the pantry to be looked at.
pub fn read_since_idle(slot: &AgentSlot, seen: &HashMap<AgentId, SystemTime>) -> bool {
    matches!(slot.state, ActivityState::Idle)
        && seen
            .get(&slot.agent_id)
            .is_some_and(|&at| at >= slot.state_started_at)
}

/// What a session waiting on you waits for, the more urgent first: the
/// order it lines up for your office in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Wait {
    /// A prompt: a permission, a dialog. It holds the session mid-turn.
    Prompt,
    /// Its turn is done and ended on a question to you (a 「问：」 paragraph,
    /// or the outcome's 「问：」).
    Reply,
}

/// What `slot` waits on you for, if anything. `read` says it was opened
/// since it went idle ([`read_since_idle`]): its question was seen, so it no
/// longer lines up for it.
pub fn waits_on_you(slot: &AgentSlot, view: Option<&TaskView>, read: bool) -> Option<Wait> {
    match slot.state {
        _ if slot.exiting_at.is_some() => None,
        ActivityState::RequiresAction { .. } => Some(Wait::Prompt),
        ActivityState::Idle
            if !read && view.is_some_and(|v| v.needs_task || v.asks || v.summary_asks()) =>
        {
            Some(Wait::Reply)
        }
        _ => None,
    }
}

/// What a session needs from you, which is also where it is in the office.
/// Declared in the order the panel lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// Waiting on a prompt or question: answer it.
    Waiting,
    /// Working but stuck: have a look.
    Stuck,
    /// Done a while ago at most, in your office: read what it did.
    Done,
    /// Working.
    Working,
    /// Read, or idle a long while: resting in the pantry or on the rooftop.
    Idle,
}

impl Group {
    /// `read` says it was opened since it went idle ([`read_since_idle`]).
    pub fn of(slot: &AgentSlot, view: Option<&TaskView>, now: SystemTime, read: bool) -> Self {
        if crate::tasks::stuck_at_work(slot, view).is_some() {
            return Self::Stuck;
        }
        if waits_on_you(slot, view, read).is_some() {
            return Self::Waiting;
        }
        // Nothing to read in either, so neither waits in your office.
        if read || never_ran(slot, view) {
            return Self::Idle;
        }
        match slot.state {
            ActivityState::RequiresAction { .. } => Self::Waiting,
            ActivityState::Running { .. } => Self::Working,
            // The office's own threshold, so the card and the figure agree.
            // agent-office: a turn that stopped without finishing has nothing
            // to read, so it rests as an idle session does.
            ActivityState::Idle
                if now
                    .duration_since(slot.state_started_at)
                    .unwrap_or_default()
                    .as_millis()
                    < u128::from(pixtuoid_scene::waiting::DONE_WAITS_MS)
                    && !slot.aborted_idle() =>
            {
                Self::Done
            }
            ActivityState::Idle => Self::Idle,
        }
    }

    /// The group's header: what it needs from you. Where its agents are is
    /// left out: they walk there, and a room named over someone still at
    /// their desk sent you looking in the wrong place.
    pub fn title(self) -> &'static str {
        match self {
            Self::Waiting => crate::i18n::t("等你", "Waiting"),
            Self::Stuck => crate::i18n::t("卡住", "Stuck"),
            Self::Done => crate::i18n::t("做完待看", "Done, to read"),
            Self::Working => crate::i18n::t("干活", "Working"),
            Self::Idle => crate::i18n::t("闲着", "Idle"),
        }
    }

    /// The word the panel's header counts this group by.
    fn tally_word(self) -> &'static str {
        match self {
            Self::Done => crate::i18n::t("待看", "To read"),
            g => g.title(),
        }
    }

    /// Its colour, the same on the panel's header and cards and on its
    /// agents' name badges in the office.
    pub fn color(self) -> Color {
        match self {
            Self::Waiting => WAIT,
            Self::Stuck => STUCK,
            Self::Done => DONE,
            Self::Working => WORK,
            Self::Idle => DIM,
        }
    }
}

/// The panel's header: how many sessions need what of you, in the order the
/// groups are listed, and the working and idle after. A group with no one in
/// it is left out; with no one needing you it says so first, so a glance
/// answers "do I have anything to do" without reading the cards.
/// Within `room` cells: past it, the groups that need nothing from you go
/// first, whole, rather than the last count being cut mid-word ("3 Worki").
fn header_spans(roots: &[Group], waiting: usize, room: usize) -> Vec<Span<'static>> {
    let full = header_spans_of(roots, waiting, true);
    if full
        .iter()
        .map(|s| crate::text::cells(&s.content) as usize)
        .sum::<usize>()
        <= room
    {
        return full;
    }
    header_spans_of(roots, waiting, false)
}

fn header_spans_of(roots: &[Group], waiting: usize, all: bool) -> Vec<Span<'static>> {
    let count = |g: Group| match g {
        // The footer's and the Dock's count, a subagent's prompt included.
        Group::Waiting => waiting,
        g => roots.iter().filter(|&&r| r == g).count(),
    };
    let bold = |c: Color| Style::default().fg(c).add_modifier(Modifier::BOLD);
    let mut spans = vec![Span::raw(" ")];
    let needs = [Group::Waiting, Group::Stuck, Group::Done];
    if needs.iter().all(|&g| count(g) == 0) {
        spans.push(Span::styled(
            crate::i18n::t("暂时不用你", "Nothing needs you"),
            bold(TEXT),
        ));
    }
    let rest: &[Group] = if all {
        &[Group::Working, Group::Idle]
    } else {
        &[]
    };
    for g in needs.into_iter().chain(rest.iter().copied()) {
        let n = count(g);
        if n == 0 {
            continue;
        }
        if spans.len() > 1 {
            spans.push(Span::styled(" · ", Style::default().fg(DIM)));
        }
        let style = if needs.contains(&g) {
            bold(g.color())
        } else {
            Style::default().fg(g.color())
        };
        spans.push(Span::styled(format!("{n} {}", g.tally_word()), style));
    }
    spans.push(Span::raw(" "));
    spans
}

/// The agents in display order: roots grouped by [`Group`], those waiting on
/// you prompts first, each kind in the order it started waiting (the
/// office's waiting line), the rest oldest first; each followed by its
/// subagents.
pub fn order(
    scene: &SceneState,
    views: &TaskViews,
    now: SystemTime,
    seen: &HashMap<AgentId, SystemTime>,
) -> Vec<(AgentId, u8)> {
    let cc: Vec<&AgentSlot> = scene
        .agents
        .values()
        .filter(|s| crate::pipeline::is_shown_source(&s.source))
        .collect();
    let is_shown = |id: &AgentId| cc.iter().any(|s| s.agent_id == *id);
    let mut roots: Vec<&AgentSlot> = cc
        .iter()
        .copied()
        .filter(|s| !s.parent_id.as_ref().is_some_and(is_shown))
        .collect();
    roots.sort_by_key(|s| {
        let view = views.get(&s.agent_id);
        let read = read_since_idle(s, seen);
        let g = Group::of(s, view, now, read);
        // Waiting and done in the order they line up for your office.
        let (wait, since) = match g {
            Group::Waiting => (waits_on_you(s, view, read), s.state_started_at),
            Group::Done => (None, s.state_started_at),
            _ => (None, s.created_at),
        };
        (g, wait, since)
    });
    let mut out = Vec::new();
    for r in roots {
        push_tree(&cc, r, 0, &mut out);
    }
    out
}

/// The sessions in `order` waiting on you ([`waits_on_you`]): the one count
/// the panel's title, the footer and the Dock's badge show, so no two of
/// them disagree.
pub fn waiting(
    scene: &SceneState,
    views: &TaskViews,
    order: &[(AgentId, u8)],
    seen: &HashMap<AgentId, SystemTime>,
) -> Vec<AgentId> {
    order
        .iter()
        .filter_map(|(id, _)| scene.agents.get(id))
        .filter(|s| waits_on_you(s, views.get(&s.agent_id), read_since_idle(s, seen)).is_some())
        .map(|s| s.agent_id)
        .collect()
}

/// Who sits in your office's guest chair, or with the chair empty, who will
/// take it: `drawn` is the scene as the office draws it
/// ([`crate::core::as_seen`]), judged by the office's own line
/// ([`pixtuoid_scene::waiting`]), so the two cannot disagree. Sessions only:
/// a sub-agent does not queue there.
pub fn guest_chair(drawn: &SceneState, now: SystemTime) -> Option<AgentId> {
    let line = pixtuoid_scene::waiting::line(
        drawn
            .agents
            .values()
            .filter(|s| crate::pipeline::is_shown_source(&s.source)),
        now,
    );
    line.iter()
        .find(|s| pixtuoid_scene::waiting::lines_up(s, now))
        .or(line.first())
        .map(|s| s.agent_id)
}

/// The session to deal with next, what `n` and a banner's click open: the
/// one in the guest chair, unless a sub-agent waits on a prompt, which the
/// banner and the badge count but the office does not seat. That one goes
/// first when the chair holds no prompt, or a younger one.
pub fn next_waiting(
    scene: &SceneState,
    views: &TaskViews,
    now: SystemTime,
    seen: &HashMap<AgentId, SystemTime>,
) -> Option<AgentId> {
    let drawn = crate::core::as_seen(&std::sync::Arc::new(scene.clone()), views, seen, false, now);
    let shown = |id: &AgentId| {
        drawn
            .agents
            .get(id)
            .is_some_and(|s| crate::pipeline::is_shown_source(&s.source))
    };
    let prompt = |s: &AgentSlot| {
        pixtuoid_scene::waiting::need(s, now) == Some(pixtuoid_scene::waiting::Need::Approval)
    };
    let sub = drawn
        .agents
        .values()
        .filter(|s| crate::pipeline::is_shown_source(&s.source))
        .filter(|s| s.parent_id.as_ref().is_some_and(shown))
        .filter(|s| prompt(s))
        .min_by_key(|s| (s.state_started_at, s.agent_id));
    let guest = guest_chair(&drawn, now).and_then(|id| drawn.agents.get(&id));
    match (guest, sub) {
        (Some(g), Some(s)) if prompt(g) && g.state_started_at <= s.state_started_at => {
            Some(g.agent_id)
        }
        (_, Some(s)) => Some(s.agent_id),
        (g, None) => g.map(|g| g.agent_id),
    }
}

/// `slot` then its subagents, theirs under them, oldest first at each level.
fn push_tree(cc: &[&AgentSlot], slot: &AgentSlot, depth: u8, out: &mut Vec<(AgentId, u8)>) {
    // A parent cycle in corrupt state must not recurse forever.
    if out.iter().any(|(id, _)| *id == slot.agent_id) {
        return;
    }
    out.push((slot.agent_id, depth));
    let mut kids: Vec<&AgentSlot> = cc
        .iter()
        .copied()
        .filter(|s| s.parent_id == Some(slot.agent_id))
        .collect();
    kids.sort_by_key(|s| s.created_at);
    for k in kids {
        push_tree(cc, k, depth.saturating_add(1), out);
    }
}

/// `order` as the panel lists it: in each tree, the subagents that are done
/// (and whose own subagents are) fold into a line on the root's card, so a
/// fan-out of a dozen finished helpers no longer buries the list. A tree
/// opens while you look into it: its root selected and expanded, or one of
/// its subagents selected. Returns the shown rows and how many each root
/// folded.
pub fn fold(
    order: &[(AgentId, u8)],
    scene: &SceneState,
    views: &TaskViews,
    now: SystemTime,
    seen: &HashMap<AgentId, SystemTime>,
    selected: Option<AgentId>,
    expanded: bool,
) -> (Vec<(AgentId, u8)>, HashMap<AgentId, usize>) {
    let settled = |id: &AgentId| {
        scene.agents.get(id).is_some_and(|s| {
            matches!(
                Group::of(s, views.get(id), now, read_since_idle(s, seen)),
                Group::Done | Group::Idle
            )
        })
    };
    let mut shown = Vec::with_capacity(order.len());
    let mut folded = HashMap::new();
    let mut start = 0;
    while start < order.len() {
        let end = order[start + 1..]
            .iter()
            .position(|(_, d)| *d == 0)
            .map_or(order.len(), |p| start + 1 + p);
        let tree = &order[start..end];
        let root = tree[0].0;
        let open = selected
            .is_some_and(|s| tree.iter().any(|(id, _)| *id == s) && (expanded || s != root));
        let hidden: Vec<bool> = (0..tree.len())
            .map(|i| {
                let d = tree[i].1;
                d > 0
                    && tree[i..]
                        .iter()
                        .enumerate()
                        .take_while(|(j, (_, dj))| *j == 0 || *dj > d)
                        .all(|(_, (id, _))| settled(id))
            })
            .collect();
        let n = hidden.iter().filter(|&&h| h).count();
        // One folded card saves no row: its fold line would take its place.
        if open || n < 2 {
            shown.extend_from_slice(tree);
        } else {
            folded.insert(root, n);
            shown.extend(
                tree.iter()
                    .zip(&hidden)
                    .filter(|(_, h)| !**h)
                    .map(|(r, _)| *r),
            );
        }
        start = end;
    }
    (shown, folded)
}

/// Move the selection `delta` rows through `order`, starting at the top.
pub fn step(order: &[(AgentId, u8)], cur: Option<AgentId>, delta: isize) -> Option<AgentId> {
    if order.is_empty() {
        return None;
    }
    let i = cur
        .and_then(|c| order.iter().position(|(id, _)| *id == c))
        .map_or(0, |i| {
            (i as isize + delta).clamp(0, order.len() as isize - 1) as usize
        });
    Some(order[i].0)
}

/// The first letter of the repository a label names (`cc·repo`), as an
/// avatar shows it.
fn avatar_initial(label: &str) -> char {
    let repo = label.split_once('·').map_or(label, |(_, r)| r);
    repo.chars()
        .find(|c| c.is_alphanumeric())
        .map_or('?', |c| c.to_uppercase().next().unwrap_or(c))
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c.r, c.g, c.b)
}

/// `read` says it was opened since it went idle ([`read_since_idle`]).
pub(crate) fn status(
    slot: &AgentSlot,
    view: Option<&TaskView>,
    read: bool,
    now: SystemTime,
) -> (String, Color) {
    if slot.exiting_at.is_some() {
        return (crate::i18n::t("离开中", "leaving").into(), DIM);
    }
    // Waiting on the user says what to do; a stuck verdict is for one working.
    if let Some(s) = crate::tasks::stuck_at_work(slot, view) {
        return (format!("{STUCK_MARK} {}", s.describe()), STUCK);
    }
    match &slot.state {
        ActivityState::RequiresAction { .. } => (
            crate::i18n::t("! 等你确认", "! needs approval").into(),
            WAIT,
        ),
        ActivityState::Running { item } => {
            let what = match (item, view.and_then(|v| v.phase)) {
                (Some(i), _) if i.detail.as_deref() == Some(ON_HELPERS) => {
                    crate::i18n::t("… 等子代理", "… on helpers").to_owned()
                }
                (Some(i), _) if i.detail.as_deref() == Some(ON_BACKGROUND) => {
                    crate::i18n::t("… 等后台任务", "… on background").to_owned()
                }
                (Some(i), _) if i.detail.as_deref() == Some(ON_TODO) => {
                    crate::i18n::t("… 待办未完", "… on its plan").to_owned()
                }
                (Some(_), Some(p)) => format!("▸ {}", p.label()),
                (Some(_), None) => crate::i18n::t("▸ 工作中", "▸ working").to_owned(),
                (None, _) => crate::i18n::t("… 思考中", "… thinking").to_owned(),
            };
            let took = view
                .and_then(|v| v.turn_started)
                .and_then(|t| turn_took(t, now));
            match took {
                Some(took) => (format!("{what} {took}"), WORK),
                None => (what, WORK),
            }
        }
        // Opened or not, the question stays unanswered until you reply.
        ActivityState::Idle if waits_on_you(slot, view, false) == Some(Wait::Reply) => {
            // Short on the chip: "Waiting for your reply" left the card's
            // name two letters ("mobil…").
            let what = if view.is_some_and(|v| v.needs_task) {
                crate::i18n::t("等你写任务", "needs task")
            } else {
                crate::i18n::t("等你回复", "your reply")
            };
            (format!("? {what} {}", ago(slot.state_started_at)), WAIT)
        }
        // Read, it is up on the rooftop however short its idle stretch: the
        // card says why, or "空闲 7m" up there reads as a bug.
        ActivityState::Idle if read => (
            crate::tr!(
                "✓ 已看 · 空闲 {}",
                "✓ read · idle {}",
                ago(slot.state_started_at)
            ),
            DIM,
        ),
        // In the pantry to be read: its chip says done, in its group's
        // colour, not idle under a header that says to read it.
        ActivityState::Idle if Group::of(slot, view, now, read) == Group::Done => (
            crate::tr!("✓ 做完 {}", "✓ done {}", ago(slot.state_started_at)),
            DONE,
        ),
        ActivityState::Idle => (
            crate::tr!("· 空闲 {}", "· idle {}", ago(slot.state_started_at)),
            DIM,
        ),
    }
}

/// How long a turn that began at `started` has run, from a minute on: under
/// that every turn is short, and a ticking count would only be noise.
fn turn_took(started: SystemTime, now: SystemTime) -> Option<String> {
    let s = now.duration_since(started).ok()?.as_secs();
    match s {
        0..60 => None,
        60..3600 => Some(format!("{}m", s / 60)),
        _ => Some(format!("{}h{:02}m", s / 3600, s % 3600 / 60)),
    }
}

/// What one of `parent`'s subagents is on, newest first: its task, after its
/// post when it has one. The parent's own call says only that it handed
/// work out, which its chip already does.
pub fn delegated(scene: &SceneState, views: &TaskViews, parent: AgentId) -> Option<String> {
    let kid = scene
        .agents
        .values()
        .filter(|s| s.parent_id == Some(parent) && s.exiting_at.is_none())
        .filter(|s| !matches!(s.state, ActivityState::Idle))
        .filter(|s| views.get(&s.agent_id).is_some_and(|v| v.line.is_some()))
        .max_by_key(|s| s.created_at)?;
    let v = &views[&kid.agent_id];
    let line = v.line.as_deref()?;
    Some(match v.role {
        Some(r) => format!("{} · {line}", r.name()),
        None => line.to_owned(),
    })
}

/// The card's second line. `delegated` is what its running subagent is on
/// ([`delegated`]), shown while it hands work out.
fn doing(
    slot: &AgentSlot,
    view: Option<&TaskView>,
    delegated: Option<&str>,
) -> Option<(String, Color)> {
    match &slot.state {
        ActivityState::Running { .. }
            if view
                .is_some_and(|v| v.role == Some(crate::roles::Role::Pm) && !v.todos.is_empty()) =>
        {
            view.map(|v| (plan_line(&v.todos), TEXT))
        }
        // Its detail is pixtuoid's English "Delegating", saying again what
        // the chip's 分派中 says.
        ActivityState::Running {
            item:
                Some(ToolUse {
                    kind: ToolKind::Task,
                    ..
                }),
        } => delegated.map(|d| (one_line(d), TEXT)),
        ActivityState::Running {
            item: Some(ToolUse {
                detail: Some(d), ..
            }),
        } if &**d == ON_BACKGROUND => view
            .and_then(|v| v.recent_tools.last())
            .map(|tool| (one_line(tool), TEXT)),
        ActivityState::Running {
            item: Some(ToolUse {
                detail: Some(d), ..
            }),
        } if &**d == ON_TODO => view
            .and_then(|v| v.todo.as_deref())
            .map(|todo| (one_line(todo), TEXT)),
        ActivityState::Running {
            item: Some(ToolUse {
                detail: Some(d), ..
            }),
        } => Some((one_line(d), TEXT)),
        ActivityState::RequiresAction { reason } => {
            let last_tool = view.and_then(|v| v.recent_tools.last());
            let wait = waiting_on(reason.as_deref(), last_tool.map(String::as_str));
            // A turn that ended on a question waits for your reply: the
            // outcome says what it asked.
            match view.and_then(|v| v.outcome.as_deref()) {
                Some(o) if wait == reply_wait() => {
                    Some((crate::tr!("{wait}：{o}", "{wait}: {o}"), WAIT))
                }
                _ => Some((wait, WAIT)),
            }
        }
        // Done: what it came to, so you know which to read first.
        ActivityState::Idle if slot.exiting_at.is_none() => {
            let v = view?;
            let o = v.outcome.clone()?;
            let color = if !v.outcome_summarized {
                DIM
            } else if crate::i18n::is_ask(&o) {
                WAIT
            } else {
                TEXT
            };
            Some((o, color))
        }
        _ => None,
    }
}

/// How far a plan is along: its done items of all of them.
pub fn plan_count(todos: &[(crate::tasks::extract::TodoState, String)]) -> String {
    let done = todos
        .iter()
        .filter(|(s, _)| *s == crate::tasks::extract::TodoState::Done)
        .count();
    crate::tr!("计划 {}/{}", "Plan {}/{}", done, todos.len())
}

/// A PM's plan in a line: how far along, then who is on what now. Its
/// own tool calls are only the handing out; this is the work.
fn plan_line(todos: &[(crate::tasks::extract::TodoState, String)]) -> String {
    let doing: Vec<String> = todos
        .iter()
        .filter(|(s, _)| *s == crate::tasks::extract::TodoState::Doing)
        // "前端：加输入框" names its post first; that is what fits.
        .map(|(_, what)| {
            let who = what.split(['：', ':']).next().unwrap_or(what).trim();
            format!("{}▸", truncate_cells(who, 8))
        })
        .collect();
    if doing.is_empty() {
        plan_count(todos)
    } else {
        format!("{} · {}", plan_count(todos), doing.join(" "))
    }
}

/// Dispatched in a role with no task: it waits for you to give it one.
pub fn needs_task() -> &'static str {
    crate::i18n::t("等你写任务", "Needs a task")
}

/// What an agent's head says while it waits on you, fitted to `max` cells:
/// the question it asked, or the call it needs approved, as its card says.
/// `None` when it waits on nothing, and its task shows instead: the task
/// over a head in your office left you to open the panel to see why.
pub fn head_wait(
    slot: &AgentSlot,
    view: Option<&TaskView>,
    read: bool,
    max: u16,
) -> Option<String> {
    let question = || {
        view?
            .outcome
            .as_deref()
            .map(|o| one_line(crate::i18n::strip_ask(o).unwrap_or(o)))
    };
    let text = match waits_on_you(slot, view, read)? {
        Wait::Reply if view.is_some_and(|v| v.needs_task) => needs_task().to_owned(),
        Wait::Reply => question()?,
        Wait::Prompt => {
            let ActivityState::RequiresAction { reason } = &slot.state else {
                return None;
            };
            let last = view.and_then(|v| v.recent_tools.last()).map(String::as_str);
            let wait = waiting_on(reason.as_deref(), last);
            match last {
                _ if wait == reply_wait() => question().unwrap_or(wait),
                // The head has no room for 等你批准： (standing in the
                // office already says it waits), nor for a path: a
                // file's name is what it holds.
                Some(t) if wait.ends_with(t) => {
                    let t = match t.split_once(": ") {
                        Some((tool, path)) if path.contains('/') && !path.contains(' ') => {
                            format!("{tool}: {}", path.rsplit('/').next().unwrap_or(path))
                        }
                        _ => t.to_owned(),
                    };
                    return Some(crate::text::fit_tool_line(&t, &slot.cwd, max));
                }
                _ => wait,
            }
        }
    };
    Some(truncate_cells(&text, max))
}

/// The agent finished its turn and waits on your answer.
fn reply_wait() -> &'static str {
    crate::i18n::t("等你回复", "Waiting for your reply")
}

/// What the agent waits on, in words. pixtuoid's reason is `"permission"`
/// for a PermissionRequest hook and Claude's own English line for a
/// Notification; the call awaiting approval is already the transcript's last.
fn waiting_on(reason: Option<&str>, last_tool: Option<&str>) -> String {
    match reason {
        Some("permission") | None => match last_tool {
            Some(t) => crate::tr!("等你批准：{t}", "Approve: {t}"),
            None => crate::i18n::t("等你批准工具调用", "Waiting for you to approve a tool call")
                .to_owned(),
        },
        Some(r) if r.contains("waiting for your input") => reply_wait().to_owned(),
        Some(r) if r.contains("needs your permission") => match last_tool {
            Some(t) => crate::tr!("等你批准：{t}", "Approve: {t}"),
            None => one_line(r),
        },
        Some(r) => one_line(r),
    }
}

/// `text` broken into lines of at most `w` cells.
fn wrap(text: &str, w: u16) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let mut out = Vec::new();
    let mut line = String::new();
    let mut used = 0u16;
    for c in text.chars() {
        let cw = c.width().unwrap_or(0) as u16;
        if used + cw > w && !line.is_empty() {
            out.push(std::mem::take(&mut line));
            used = 0;
        }
        line.push(c);
        used += cw;
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// [`wrap`] at spaces where it can: a command split mid-word reads as two.
/// A word wider than `w` (or a run of CJK, which has no spaces) is still
/// cut by cells.
fn wrap_words(text: &str, w: u16) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        let candidate = if line.is_empty() {
            word.to_owned()
        } else {
            format!("{line} {word}")
        };
        if crate::text::cells(&candidate) <= w {
            line = candidate;
            continue;
        }
        if !line.is_empty() {
            out.push(std::mem::take(&mut line));
        }
        let mut parts = wrap(word, w);
        line = parts.pop().unwrap_or_default();
        out.extend(parts);
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

/// What a stuck agent is marked with, on its chip and by its badge in the
/// office alike, so the two read as one state.
pub const STUCK_MARK: &str = "⚠";

struct Card {
    id: AgentId,
    lines: Vec<Line<'static>>,
    /// Its root's group, which sets how heavy the card looks.
    group: Group,
    /// Lines before the card's own: its group's header, a blank.
    lead: usize,
    /// The cell its avatar starts at on its first line.
    avatar_x: u16,
}

/// Cells an avatar takes.
pub const AVATAR_CELLS: u16 = 3;

/// What a drawn panel holds beyond its cells, for the window to finish.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drawn {
    /// Which agent's card each drawn row belongs to, for a pointer to select by.
    pub rows: Vec<(u16, AgentId)>,
    /// Each drawn avatar: its row and first cell, whose head it shows, and
    /// whether its card is faded.
    pub avatars: Vec<(u16, u16, AgentId, bool)>,
    /// The rows (first, last) of each card marked with a bar: done, waiting
    /// for you to read it.
    pub outlines: Vec<(u16, u16)>,
    /// The selected card's first and last visible rows, for its focus bar.
    pub selected: Option<(u16, u16)>,
    /// The role bar's chips: row, first cell, cells across, and the post a
    /// click on it dispatches.
    pub roles: Vec<(u16, u16, u16, crate::roles::Role)>,
    /// The bar's `⇄ other host`, which switches where the next click sends.
    pub hosts: Vec<(u16, u16, u16, crate::roles::Backend)>,
}

/// `c` sunk `t` of the way into the panel's background.
fn fade(c: Color, t: f32) -> Color {
    let (Color::Rgb(r, g, b), Color::Rgb(br, bg, bb)) = (c, PANEL_BG) else {
        return c;
    };
    let mix = |a: u8, z: u8| (f32::from(a) + (f32::from(z) - f32::from(a)) * t).round() as u8;
    Color::Rgb(mix(r, br), mix(g, bg), mix(b, bb))
}

/// `line` with every colour faded ([`fade`]).
fn faded(line: Line<'static>) -> Line<'static> {
    let spans = line
        .spans
        .into_iter()
        .map(|mut s| {
            s.style.fg = Some(fade(s.style.fg.unwrap_or(TEXT), IDLE_FADE));
            s.style.bg = s.style.bg.map(|b| fade(b, IDLE_FADE));
            s
        })
        .collect::<Vec<_>>();
    Line::from(spans)
}

/// How a card is drawn beyond its agent: what its badge calls it, its
/// repository's colour, and the panel's state for it.
struct CardLook<'a> {
    name: &'a str,
    ink: Option<Rgb>,
    selected: bool,
    expanded: bool,
    read: bool,
    summaries: bool,
    /// What its running subagent is on ([`delegated`]).
    delegated: Option<String>,
}

fn card(
    slot: &AgentSlot,
    depth: u8,
    view: Option<&TaskView>,
    look: &CardLook<'_>,
    w: u16,
) -> Vec<Line<'static>> {
    let CardLook {
        ink,
        expanded,
        read,
        ..
    } = *look;
    let nest = "  ".repeat(usize::from(depth.saturating_sub(1)));
    let indent = if depth == 0 {
        String::new()
    } else {
        format!("{nest}  └ ")
    };
    let pad = if depth == 0 {
        "  ".to_owned()
    } else {
        format!("{nest}      ")
    };
    let pad = pad.as_str();
    let body_w = w.saturating_sub(pad.len() as u16);
    let (st, st_color) = status(slot, view, read, SystemTime::now());
    let role = view.and_then(|v| v.role).map(crate::roles::Role::post);
    // A worker with a post is told apart by its chip: a coloured avatar
    // beside it read as a second role.
    let marker = if role.is_some() {
        ROLE_AVATAR
    } else {
        ink.map_or(DIM, rgb)
    };
    // A role's chip says what an `office-*` type would.
    let name = match view.and_then(|v| v.agent_type.as_deref()) {
        Some(t) if depth > 0 && role.is_none() && !look.name.contains(t) => {
            format!("{t} {}", look.name)
        }
        _ => look.name.to_owned(),
    };
    // The selected card says whether Enter opens or folds it.
    let name = match (look.selected, expanded) {
        (true, true) => format!("▾ {name}"),
        (true, false) => format!("▸ {name}"),
        _ => name,
    };
    let chip = format!(" {st} ");
    let avatar = format!(" {} ", avatar_initial(&slot.label));
    let role_chip = role.map(|p| format!("{} ", p.role.chip()));
    let name_w = w.saturating_sub(
        indent.chars().count() as u16
            + crate::text::cells(&avatar)
            + role_chip.as_deref().map_or(0, crate::text::cells)
            + 1
            + crate::text::cells(&chip)
            + 1,
    );
    let mut first = vec![
        Span::raw(indent.clone()),
        Span::styled(
            avatar,
            Style::default()
                .bg(marker)
                .fg(CHIP_INK)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if let (Some(p), Some(c)) = (role, role_chip) {
        first.push(Span::styled(
            c,
            Style::default()
                .bg(rgb(crate::roles::CHIP_BG))
                .fg(rgb(p.ink))
                .add_modifier(Modifier::BOLD),
        ));
    }
    // Status chips share the right edge: scanning a column of states no
    // longer means finding each one where its session name happened to end.
    // Keep a margin when the name leaves one, but never trade a whole letter
    // of an already tight subagent type and name for empty space.
    let margin = u16::from(crate::text::cells(&name) < name_w);
    let name_w = name_w.saturating_sub(margin);
    let shown_name = truncate_cells(&name, name_w);
    let before_chip = " ".repeat(usize::from(
        name_w.saturating_sub(crate::text::cells(&shown_name)) + 1,
    ));
    let after_chip = " ".repeat(usize::from(margin));
    let mut lines = vec![Line::from(
        first
            .into_iter()
            .chain([
                Span::raw(" "),
                Span::styled(
                    shown_name,
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ),
                Span::raw(before_chip),
                Span::styled(chip, Style::default().bg(st_color).fg(CHIP_INK)),
                Span::raw(after_chip),
            ])
            .collect::<Vec<_>>(),
    )];
    let task = view.and_then(|v| v.line.clone());
    let summarized = view.is_some_and(|v| v.summarized);
    let pending = view.is_some_and(|v| v.pending);
    let mut spans = vec![Span::raw(pad.to_owned())];
    match task {
        Some(t) if summarized => spans.push(Span::styled(
            truncate_cells(&t, body_w),
            Style::default().fg(TASK).add_modifier(Modifier::BOLD),
        )),
        Some(t) => {
            // With summaries off a raw line is all there is: no mark for it.
            let mark =
                (look.summaries && !pending).then(|| crate::i18n::t(" ·未总结", " ·unsummarized"));
            let room = 2 + mark.map_or(0, crate::text::cells);
            spans.push(Span::styled(
                truncate_cells(&t, body_w.saturating_sub(room)),
                Style::default().fg(DIM),
            ));
            if let Some(mark) = mark {
                spans.push(Span::styled(mark, Style::default().fg(DIM)));
            }
        }
        None => {
            let none = match (role, view.is_some_and(|v| v.needs_task)) {
                (Some(p), true) => crate::tr!("{} · 还没给任务", "{} · no task yet", p.role.name()),
                _ => crate::i18n::t("（还没有指令）", "(no prompt yet)").to_owned(),
            };
            spans.push(Span::styled(none, Style::default().fg(DIM)));
        }
    }
    if pending {
        spans.push(Span::styled(" …", Style::default().fg(DIM)));
    }
    lines.push(Line::from(spans));
    if let Some((d, c)) = doing(slot, view, look.delegated.as_deref()) {
        lines.push(Line::from(vec![
            Span::raw(pad.to_owned()),
            Span::styled(
                format!(
                    "↳ {}",
                    crate::text::fit_tool_line(&d, &slot.cwd, body_w.saturating_sub(2))
                ),
                Style::default().fg(c),
            ),
        ]));
    }
    if expanded && let Some(v) = view {
        if let Some(p) = &v.prompt {
            lines.push(Line::from(Span::styled(
                format!("{pad}{}", crate::i18n::t("指令", "Prompt")),
                Style::default().fg(DIM),
            )));
            for l in wrap(p, body_w).into_iter().take(6) {
                lines.push(Line::from(Span::styled(
                    format!("{pad}{l}"),
                    Style::default().fg(TEXT),
                )));
            }
        }
        if matches!(slot.state, ActivityState::Idle)
            && let Some(r) = &v.reply
        {
            lines.push(Line::from(Span::styled(
                format!("{pad}{}", crate::i18n::t("最后回复", "Last reply")),
                Style::default().fg(DIM),
            )));
            // The end of a long reply is where it concludes.
            let wrapped = wrap(r, body_w);
            for l in &wrapped[wrapped.len().saturating_sub(6)..] {
                lines.push(Line::from(Span::styled(
                    format!("{pad}{l}"),
                    Style::default().fg(TEXT),
                )));
            }
        }
        if let Some(t) = &v.todo {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{pad}{}", crate::i18n::t("待办 ", "Todo ")),
                    Style::default().fg(DIM),
                ),
                Span::styled(
                    truncate_cells(t, body_w.saturating_sub(5)),
                    Style::default().fg(TEXT),
                ),
            ]));
        }
        if !v.recent_tools.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("{pad}{}", crate::i18n::t("最近动作", "Recent actions")),
                Style::default().fg(DIM),
            )));
            for t in v.recent_tools.iter().rev() {
                lines.push(Line::from(Span::styled(
                    format!(
                        "{pad}· {}",
                        crate::text::fit_tool_line(t, &slot.cwd, body_w.saturating_sub(2))
                    ),
                    Style::default().fg(TEXT),
                )));
            }
        }
    }
    lines
}

/// An empty office says how to fill it: each step ticked when it is done,
/// the command to run when it is not. A bare "no sessions" left a first
/// run with nowhere to go.
fn empty_lines(state: &PanelState, width: u16) -> Vec<Line<'static>> {
    // Wrapped under its own text, so a command is never cut off the panel.
    let step = |done: bool, todo: String, ok: &str| {
        let (mark, text, color) = if done {
            ("✓", ok.to_owned(), DIM)
        } else {
            ("·", todo, TEXT)
        };
        wrap_words(&text, width.saturating_sub(2).max(8))
            .into_iter()
            .enumerate()
            .map(|(i, part)| {
                let lead = if i == 0 {
                    format!("{mark} ")
                } else {
                    "  ".to_owned()
                };
                Line::from(vec![
                    Span::styled(lead, Style::default().fg(if done { WORK } else { DIM })),
                    Span::styled(part, Style::default().fg(color)),
                ])
            })
            .collect::<Vec<_>>()
    };
    let dim = |t: &str| {
        vec![Line::from(Span::styled(
            t.to_owned(),
            Style::default().fg(DIM),
        ))]
    };
    let gap = || vec![Line::default()];
    [
        dim(crate::i18n::t(
            "还没有 agent 会话在运行",
            "No agent sessions running yet",
        )),
        gap(),
        step(
            state.hooks,
            crate::i18n::t(
                "接上 hooks：agent-office connect",
                "Connect hooks: agent-office connect",
            )
            .to_owned(),
            crate::i18n::t("hooks 已接上", "Hooks connected"),
        ),
        step(
            false,
            crate::i18n::t(
                "开一个 Claude Code 或 Codex 会话，小人会自己走进来",
                "Start a Claude Code or Codex session; its worker walks in",
            )
            .to_owned(),
            "",
        ),
        gap(),
        dim(crate::i18n::t("可选：", "Optional:")),
        step(
            state.summaries,
            crate::i18n::t(
                "一句话摘要：在 ~/.config/agent-office/env 配 AGENT_OFFICE_API_*",
                "One-line summaries: set AGENT_OFFICE_API_* in ~/.config/agent-office/env",
            )
            .to_owned(),
            crate::i18n::t("摘要已配置", "Summaries set up"),
        ),
        step(
            state.roles,
            crate::i18n::t(
                "角色派活：agent-office roles install",
                "Roles to dispatch: agent-office roles install",
            )
            .to_owned(),
            crate::i18n::t("角色已装好，按 p 派活", "Roles installed: p dispatches"),
        ),
    ]
    .concat()
}

/// Draw the panel: waiting cards on a warm ground, idle ones faded, and
/// where the window draws the rest ([`Drawn`]).
pub fn render(
    buf: &mut Buffer,
    area: Rect,
    scene: &SceneState,
    views: &TaskViews,
    inks: &HashMap<AgentId, Rgb>,
    state: &mut PanelState,
) -> Drawn {
    let now = SystemTime::now();
    let order = order(scene, views, now, &state.seen);
    let group_of = |s: &AgentSlot| {
        Group::of(
            s,
            views.get(&s.agent_id),
            now,
            read_since_idle(s, &state.seen),
        )
    };
    let names = pixtuoid_scene::badge::shown_names(scene.agents.values());
    // Counted as the footer and the Dock count: a question to you waits as a
    // prompt does.
    let waiting = waiting(scene, views, &order, &state.seen).len();
    let roots: Vec<Group> = order
        .iter()
        .filter(|(_, d)| *d == 0)
        .filter_map(|(id, _)| scene.agents.get(id))
        .map(&group_of)
        .collect();
    // The scroll mark takes the title row's right end when cards overflow.
    let room = usize::from(area.width).saturating_sub(1 + 4);
    let title = Line::from(header_spans(&roots, waiting, room));
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(Color::Rgb(0x3b, 0x40, 0x4c)))
        .title(title);
    let inner = block.inner(area);
    block.render(area, buf);
    let inner = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(1),
        y: inner.y + 1,
        height: inner.height.saturating_sub(1),
    };
    if order.is_empty() {
        state.scroll_max = Some(0);
        state.scroll = 0;
        for (i, line) in empty_lines(state, inner.width).into_iter().enumerate() {
            let y = inner.y + u16::try_from(i).unwrap_or(u16::MAX);
            if y >= inner.y + inner.height {
                break;
            }
            buf.set_line(inner.x, y, &line, inner.width);
        }
        return Drawn::default();
    }
    let (order, folded) = fold(
        &order,
        scene,
        views,
        now,
        &state.seen,
        state.selected,
        state.expanded,
    );
    let mut root_group = Group::Working;
    let cards: Vec<Card> = order
        .iter()
        .filter_map(|(id, depth)| {
            let slot = scene.agents.get(id)?;
            let sel = state.selected == Some(*id);
            let look = CardLook {
                name: names.get(id).map_or(&*slot.label, String::as_str),
                // The repository's colour, as its sitters' badges wear it in
                // the office.
                ink: pixtuoid_scene::badge::repo_hue(slot).or_else(|| inks.get(id).copied()),
                selected: sel,
                expanded: sel && state.expanded,
                read: read_since_idle(slot, &state.seen),
                summaries: state.summaries,
                delegated: delegated(scene, views, *id),
            };
            let mut lines = card(slot, *depth, views.get(id), &look, inner.width);
            // A subagent's card goes with its root's.
            if *depth == 0 {
                root_group = group_of(slot);
            }
            let group = root_group;
            if group == Group::Idle {
                // It needs nothing from you: its name and chip are enough,
                // and the busy cards above keep the room.
                if !sel {
                    lines.truncate(1);
                }
            }
            if let Some(n) = folded.get(id) {
                let text = crate::tr!(
                    "└ {} 个子代理已做完 · 回车展开",
                    "└ {} subagents done · Enter shows them",
                    n
                );
                lines.push(Line::from(Span::styled(
                    format!("  {}", truncate_cells(&text, inner.width.saturating_sub(2))),
                    Style::default().fg(DIM),
                )));
            }
            if group == Group::Idle {
                lines = lines.into_iter().map(faded).collect();
            }
            if group == Group::Waiting {
                lines = lines.into_iter().map(on_wait).collect();
            }
            let avatar_x = if *depth == 0 {
                0
            } else {
                crate::text::cells(&format!(
                    "{}  └ ",
                    "  ".repeat(usize::from(depth.saturating_sub(1)))
                ))
            };
            let before = lines.len();
            // A header over each group's first card, a blank line before
            // every other root.
            if *depth == 0 {
                let first = order
                    .iter()
                    .take_while(|(o, _)| o != id)
                    .filter(|(_, d)| *d == 0)
                    .filter_map(|(o, _)| scene.agents.get(o))
                    .all(|s| group_of(s) != group);
                if first {
                    let n = order
                        .iter()
                        .filter(|(_, d)| *d == 0)
                        .filter_map(|(o, _)| scene.agents.get(o))
                        .filter(|s| group_of(s) == group)
                        .count();
                    let heading = format!("● {} ({n}) ", group.title());
                    let rule = "─".repeat(usize::from(
                        inner.width.saturating_sub(crate::text::cells(&heading)),
                    ));
                    lines.insert(
                        0,
                        Line::from(vec![
                            Span::styled(
                                heading,
                                Style::default()
                                    .fg(Group::color(group))
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                rule,
                                Style::default().fg(fade(Group::color(group), 0.55)),
                            ),
                        ]),
                    );
                }
                if !std::ptr::eq(id, &order[0].0) {
                    lines.insert(0, Line::raw(""));
                }
            }
            let lead = lines.len() - before;
            Some(Card {
                id: *id,
                lines,
                group,
                lead,
                avatar_x,
            })
        })
        .collect();
    let mut sel_range = None;
    let mut y = 0usize;
    for c in &cards {
        if state.selected == Some(c.id) {
            sel_range = Some((y, y + c.lines.len()));
        }
        y += c.lines.len();
    }
    // The role bar keeps the bottom rows, so cards scroll in the rest: a
    // bar that came and went with the list would move under the pointer.
    let bar = state.bar.clone().filter(|_| inner.height > 6);
    let labels = bar.as_ref().and_then(|_| bar_labels(inner.width));
    let bar_rows = labels
        .as_ref()
        .map_or(0, |rows| u16::try_from(rows.len() + 1).unwrap_or(u16::MAX));
    let h = usize::from(inner.height).saturating_sub(usize::from(bar_rows));
    // A list that overflows may give its last row to the count of cards
    // below, so a card is revealed clear of it.
    let reveal_h = if y > h { h.saturating_sub(1) } else { h };
    // A newly selected card is brought wholly into view, its top kept in
    // view if it is taller than the panel.
    if std::mem::take(&mut state.reveal)
        && let Some((top, bottom)) = sel_range
    {
        if bottom > state.scroll + reveal_h {
            state.scroll = bottom.saturating_sub(reveal_h);
        }
        state.scroll = state.scroll.min(top);
    }
    // No scrolling past the last card, so the wheel never leaves the panel
    // blank and a shrinking list pulls its cards back into view.
    let scroll_max = y.saturating_sub(h);
    state.scroll_max = Some(scroll_max);
    state.scroll = state.scroll.min(scroll_max);
    let start = state.scroll;
    // The cards wholly under the window are counted on its last row: a lone
    // ▼ on the title row was all that said the list went on.
    let below = if y > start + h && h > 1 {
        let mut top = 0;
        cards
            .iter()
            .filter(|c| {
                let own = top + c.lead;
                top += c.lines.len();
                own >= start + h - 1
            })
            .count()
    } else {
        0
    };
    let card_h = if below > 0 { h - 1 } else { h };
    let mut row = 0usize;
    let mut drawn = Drawn::default();
    for c in &cards {
        let sel = state.selected == Some(c.id);
        let mut shown: Option<(u16, u16)> = None;
        for (i, line) in c.lines.iter().enumerate() {
            if row >= start && row - start < card_h {
                let y = inner.y + (row - start) as u16;
                let own = i >= c.lead;
                // A group's header and the blank over it are no card's: a
                // click there selects nothing, and no card's ground covers it.
                if own {
                    drawn.rows.push((y, c.id));
                }
                let hover = state.hovered == Some(c.id);
                let bg = match (own, c.group == Group::Waiting, sel) {
                    (false, _, _) => None,
                    (true, true, true) => Some(WAIT_SELECTED_BG),
                    (true, true, false) => Some(if hover { WAIT_HOVER_BG } else { WAIT_BG }),
                    (true, false, true) => Some(SELECTED_BG),
                    (true, false, false) => hover.then_some(HOVER_BG),
                };
                if let Some(bg) = bg {
                    buf.set_style(
                        Rect::new(inner.x, y, inner.width, 1),
                        Style::default().bg(bg),
                    );
                }
                buf.set_line(inner.x, y, line, inner.width);
                if i == c.lead {
                    drawn
                        .avatars
                        .push((y, inner.x + c.avatar_x, c.id, c.group == Group::Idle));
                }
                if own {
                    shown = Some(shown.map_or((y, y), |(top, _)| (top, y)));
                }
            }
            row += 1;
        }
        if let Some(rows) = shown {
            if sel {
                drawn.selected = Some(rows);
            }
            if c.group == Group::Done {
                drawn.outlines.push(rows);
            }
        }
    }
    if below > 0 {
        let more = format!("  +{below} ▼");
        buf.set_line(
            inner.x,
            inner.y + card_h as u16,
            &Line::from(Span::styled(more, Style::default().fg(DIM))),
            inner.width,
        );
    }
    // Cards past either edge, marked on the title row, which holds no card:
    // without a mark a long list looked like it ended at the window.
    let more = match (start > 0, y > start + h) {
        (true, true) => Some(" ▲▼ "),
        (true, false) => Some(" ▲ "),
        (false, true) => Some(" ▼ "),
        (false, false) => None,
    };
    if let Some(more) = more {
        let w = crate::text::cells(more);
        let x = inner.x + inner.width.saturating_sub(w);
        buf.set_string(x, area.y, more, Style::default().fg(TEXT).bg(SELECTED_BG));
    }
    if let (Some(bar), Some(labels)) = (&bar, &labels) {
        let top = inner.y + inner.height.saturating_sub(bar_rows);
        role_bar(
            inner.x,
            top,
            inner.width,
            bar,
            labels,
            state.hovered_role,
            state.hovered_host,
            buf,
            &mut drawn,
        );
    }
    drawn
}

/// Cells `text` takes in the panel: a CJK glyph is two wide here, unlike in
/// the office's badge font where every glyph is one art cell.
fn bar_cells(text: &str) -> u16 {
    text.chars()
        .map(|c| u16::try_from(unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)).unwrap_or(0))
        .sum()
}

/// The roster's posts packed into rows that fit `width`, full names only: a
/// glyph alone is not something to click without the picker's help. `None`
/// when even two rows cannot hold them — no bar beats a cut-off one.
fn bar_labels(width: u16) -> Option<Vec<Vec<(crate::roles::Role, &'static str)>>> {
    let names: Vec<(crate::roles::Role, &'static str)> = crate::roles::ROSTER
        .iter()
        .map(|p| (p.role, p.role.name()))
        .collect();
    let span = |row: &[(crate::roles::Role, &'static str)]| {
        row.iter().map(|(_, text)| bar_cells(text) + 1).sum::<u16>()
    };
    // Nine posts split 8/1 would read as one post that lost its neighbours,
    // so the split is the one that leaves the fuller row shortest.
    let mut best: Option<(u16, usize)> = None;
    for k in 1..names.len() {
        let widest = span(&names[..k]).max(span(&names[k..]));
        if widest <= width && best.is_none_or(|(w, _)| widest < w) {
            best = Some((widest, k));
        }
    }
    let (_, k) = best?;
    Some(vec![names[..k].to_vec(), names[k..].to_vec()])
}

/// Draw the role bar: the repository, one chip per host with the active one
/// lit, then one chip per post. Fills in each chip's row, first cell, cells
/// across and host or post, so a click can be matched to them.
///
/// The hosts are a list, not "this one and the other": adding Cursor to
/// [`crate::roles::Backend::ALL`] puts a third chip here with no new layout,
/// which a `⇄` that names one alternative could never do.
#[expect(
    clippy::too_many_arguments,
    reason = "one role bar's layout and drawing state"
)]
fn role_bar(
    x: u16,
    y: u16,
    width: u16,
    bar: &crate::core::DispatchBar,
    labels: &[Vec<(crate::roles::Role, &'static str)>],
    hovered_role: Option<crate::roles::Role>,
    hovered_host: Option<crate::roles::Backend>,
    buf: &mut Buffer,
    drawn: &mut Drawn,
) {
    // The repository leads: the directory comes from the worker rather than
    // the window, and it is what decides where the session lands.
    let head = truncate_cells(&format!("{} →", bar.repo), width / 3);
    buf.set_line(
        x,
        y,
        &Line::from(Span::styled(head.clone(), Style::default().fg(DIM))),
        width,
    );
    let mut col = bar_cells(&head) + 1;
    for &(host, ready) in &bar.hosts {
        let chip = format!(" {} ", host.short());
        let w = bar_cells(&chip);
        if col + w > width {
            break;
        }
        let style = if hovered_host == Some(host) {
            Style::default().fg(TEXT).bg(CHIP_HOVER_BG)
        } else {
            match (host == bar.active, ready) {
                (true, _) => Style::default().fg(TEXT).bg(rgb(crate::roles::CHIP_BG)),
                // Listed but not set up: still clickable, and clicking says why.
                (false, true) => Style::default().fg(DIM),
                (false, false) => Style::default().fg(fade(DIM, 0.5)),
            }
        };
        buf.set_string(x + col, y, &chip, style);
        drawn.hosts.push((y, x + col, w, host));
        col += w + 1;
    }

    let mut hits = Vec::new();
    for (i, row) in labels.iter().enumerate() {
        let row_y = y + 1 + u16::try_from(i).unwrap_or(0);
        let mut col = 0u16;
        for &(role, text) in row {
            let w = bar_cells(text);
            let ground = if hovered_role == Some(role) {
                CHIP_HOVER_BG
            } else {
                rgb(crate::roles::CHIP_BG)
            };
            let style = Style::default().fg(rgb(role.post().ink)).bg(ground);
            buf.set_string(x + col, row_y, text, style);
            hits.push((row_y, x + col, w, role));
            col += w + 1;
        }
    }
    drawn.roles = hits;
}

/// `line` with its dim text lifted to read on a waiting card's ground.
fn on_wait(line: Line<'static>) -> Line<'static> {
    let spans = line
        .spans
        .into_iter()
        .map(|mut s| {
            if s.style.fg == Some(DIM) {
                s.style.fg = Some(DIM_ON_WAIT);
            }
            s
        })
        .collect::<Vec<_>>();
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::CC_SOURCE;
    use pixtuoid_core::Reducer;
    use pixtuoid_core::source::{AgentEvent, Transport};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    /// The header answers "is there anything for me" at a glance: what needs
    /// you is counted by name, in its group's colour, and with nothing
    /// needing you it says so rather than leaving you to read every card.
    #[test]
    fn the_header_counts_what_needs_you_first() {
        let text = |sp: &[Span]| sp.iter().map(|s| s.content.as_ref()).collect::<String>();
        let roots = [
            Group::Done,
            Group::Working,
            Group::Stuck,
            Group::Done,
            Group::Idle,
        ];
        let spans = header_spans(&roots, 1, 80);
        assert_eq!(
            text(&spans).trim(),
            "1 等你 · 1 卡住 · 2 待看 · 1 干活 · 1 闲着"
        );
        let stuck = spans.iter().find(|s| s.content.contains("卡住")).unwrap();
        assert_eq!(stuck.style.fg, Some(STUCK));
        let calm = header_spans(&[Group::Working, Group::Working], 0, 80);
        assert_eq!(text(&calm).trim(), "暂时不用你 · 2 干活");
        // A narrow panel keeps what needs you whole and drops the rest.
        let narrow = header_spans(&roots, 1, 24);
        assert_eq!(text(&narrow).trim(), "1 等你 · 1 卡住 · 2 待看");
    }

    fn start(
        scene: &mut SceneState,
        r: &mut Reducer,
        sid: &str,
        parent: Option<AgentId>,
        at: SystemTime,
    ) -> AgentId {
        let id = AgentId::from_parts(CC_SOURCE, sid);
        r.apply(
            scene,
            AgentEvent::SessionStart {
                agent_id: id,
                source: CC_SOURCE.into(),
                session_id: sid.into(),
                cwd: PathBuf::from("/repo"),
                parent_id: parent,
            },
            at,
            Transport::Hook,
        );
        id
    }

    /// The office marks a stuck agent at its desk, and the card says so, only
    /// while it works: one waiting on you is waiting, not stuck, and saying
    /// "stuck" there would hide that it needs an answer.
    #[test]
    fn only_a_working_agent_is_marked_stuck() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let view = TaskView {
            stuck: Some(crate::tasks::Stuck::Failing(3)),
            ..TaskView::default()
        };
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::Running { item: None };
        assert!(crate::tasks::stuck_at_work(slot, Some(&view)).is_some());
        assert_eq!(status(slot, Some(&view), false, SystemTime::now()).1, STUCK);
        slot.state = ActivityState::RequiresAction { reason: None };
        assert!(crate::tasks::stuck_at_work(slot, Some(&view)).is_none());
        assert_eq!(status(slot, Some(&view), false, SystemTime::now()).1, WAIT);
        slot.state = ActivityState::Idle;
        assert!(crate::tasks::stuck_at_work(slot, Some(&view)).is_none());
    }

    #[test]
    fn subagents_sit_under_their_parent_and_selection_stays_in_bounds() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let b = start(&mut scene, &mut r, "b", None, t0 + Duration::from_secs(1));
        let a1 = start(
            &mut scene,
            &mut r,
            "agent-a1",
            Some(a),
            t0 + Duration::from_secs(2),
        );
        let o = order(
            &scene,
            &TaskViews::default(),
            t0 + Duration::from_secs(10),
            &HashMap::new(),
        );
        let ids: Vec<AgentId> = o.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![a, a1, b]);
        assert_eq!(o[1].1, 1);
        assert_eq!(step(&o, None, 1), Some(a));
        assert_eq!(step(&o, Some(b), 1), Some(b));
        assert_eq!(step(&o, Some(a1), -5), Some(a));

        let a11 = start(
            &mut scene,
            &mut r,
            "agent-a11",
            Some(a1),
            t0 + Duration::from_secs(3),
        );
        let o = order(
            &scene,
            &TaskViews::default(),
            t0 + Duration::from_secs(10),
            &HashMap::new(),
        );
        assert_eq!(
            o.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![a, a1, a11, b]
        );
        assert_eq!(
            o[2].1, 2,
            "a subagent's own subagent is listed, one level deeper"
        );
    }

    /// A workflow fanning out a dozen helpers made the list a page of
    /// finished cards: the done ones fold into their root's card, the ones
    /// still working stay in sight, and looking into the tree opens it.
    #[test]
    fn finished_subagents_fold_until_you_open_their_tree() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let subs: Vec<AgentId> = (1..=4u64)
            .map(|i| {
                let at = t0 + Duration::from_secs(i);
                start(&mut scene, &mut r, &format!("agent-s{i}"), Some(a), at)
            })
            .collect();
        let busy = subs[3];
        scene.agents.get_mut(&busy).unwrap().state = ActivityState::Running { item: None };
        // A done subagent with a working one under it must stay, or the
        // working one would hang under the wrong parent.
        let at = t0 + Duration::from_secs(9);
        let nested = start(&mut scene, &mut r, "agent-n", Some(subs[0]), at);
        scene.agents.get_mut(&nested).unwrap().state = ActivityState::Running { item: None };
        let views = TaskViews::default();
        let now = t0 + Duration::from_secs(10);
        let seen = HashMap::new();
        let o = order(&scene, &views, now, &seen);
        let ids = |rows: &[(AgentId, u8)]| rows.iter().map(|(id, _)| *id).collect::<Vec<_>>();

        let (shown, folded) = fold(&o, &scene, &views, now, &seen, None, false);
        assert_eq!(ids(&shown), vec![a, subs[0], nested, busy]);
        assert_eq!(folded.get(&a), Some(&2));
        let area = Rect::new(0, 0, 60, 40);
        let mut buf = Buffer::empty(area);
        let mut state = PanelState::default();
        let drawn = render(&mut buf, area, &scene, &views, &HashMap::new(), &mut state);
        // A wide glyph's second cell holds a space.
        let text: String = buf
            .content()
            .iter()
            .map(|c| c.symbol())
            .filter(|s| *s != " ")
            .collect();
        assert!(
            text.contains("2个子代理已做完"),
            "the fold says how many it hides: {text}"
        );
        assert!(
            !drawn
                .rows
                .iter()
                .any(|(_, id)| *id == subs[1] || *id == subs[2])
        );
        let next = step(&shown, Some(a), 1);
        assert_eq!(next, Some(subs[0]), "folded cards are stepped over");

        let (shown, _) = fold(&o, &scene, &views, now, &seen, Some(a), false);
        assert_eq!(shown.len(), 4, "selecting the root alone keeps it folded");
        let (shown, folded) = fold(&o, &scene, &views, now, &seen, Some(a), true);
        assert_eq!(shown, o, "expanding the root shows every subagent");
        assert!(folded.is_empty());
        let (shown, _) = fold(&o, &scene, &views, now, &seen, Some(subs[1]), false);
        assert_eq!(
            shown, o,
            "with one of its subagents selected the tree stays open"
        );
    }

    /// More sessions than fit must be reachable by the wheel, not only by
    /// selecting through them; a scroll past the end would blank the panel,
    /// and a selection that keeps snapping back would undo every scroll.
    #[test]
    fn the_wheel_scrolls_the_cards_and_a_selection_brings_its_card_back() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let ids: Vec<AgentId> = (0..8)
            .map(|i| {
                start(
                    &mut scene,
                    &mut r,
                    &format!("s{i}"),
                    None,
                    t0 + Duration::from_secs(i),
                )
            })
            .collect();
        let views = TaskViews::default();
        let area = Rect::new(0, 0, 40, 12);
        let mut state = PanelState::default();
        let draw = |state: &mut PanelState| {
            let mut buf = Buffer::empty(area);
            render(&mut buf, area, &scene, &views, &HashMap::new(), state)
        };
        let first_card = |rows: &[(u16, AgentId)]| rows.first().map(|(_, id)| *id);
        let draw = |state: &mut PanelState| draw(state).rows;
        let top = draw(&mut state);
        let shown_first = first_card(&top);
        assert!(
            ids.iter().any(|id| !top.iter().any(|(_, o)| o == id)),
            "the test needs more cards than the panel holds"
        );

        state.scroll_by(3);
        let scrolled = draw(&mut state);
        assert_eq!(state.scroll, 3);
        assert_ne!(scrolled, top, "the wheel moves the cards");

        state.scroll_by(1000);
        let bottom = draw(&mut state);
        assert!(state.scroll < 1000, "the scroll stops at the last card");
        assert_eq!(
            bottom.last().map(|(y, _)| *y),
            Some(area.height - 1),
            "scrolled to the end, the last row is still filled"
        );

        state.scroll_by(-1000);
        assert_eq!(first_card(&draw(&mut state)), shown_first);

        // Selecting an off-screen card brings it into view once ...
        let target = *ids
            .iter()
            .find(|id| !draw(&mut state).iter().any(|(_, o)| o == *id))
            .expect("some card starts off screen");
        state.selected = Some(target);
        state.reveal = true;
        assert!(draw(&mut state).iter().any(|(_, o)| *o == target));
        // ... and the wheel can then scroll away from it.
        state.scroll_by(-1000);
        assert!(!draw(&mut state).iter().any(|(_, o)| *o == target));
    }

    /// A list cut off at the window's bottom says how many cards are still
    /// below on its last row; a lone ▼ on the title row went unseen. Scrolled
    /// to the end, nothing is below and the row holds a card again.
    #[test]
    fn a_cut_off_list_counts_the_cards_below() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let ids: Vec<AgentId> = (0..8)
            .map(|i| {
                start(
                    &mut scene,
                    &mut r,
                    &format!("s{i}"),
                    None,
                    t0 + Duration::from_secs(i),
                )
            })
            .collect();
        let views = TaskViews::default();
        let area = Rect::new(0, 0, 40, 12);
        let mut state = PanelState::default();
        let mut buf = Buffer::empty(area);
        let drawn = render(&mut buf, area, &scene, &views, &HashMap::new(), &mut state);
        let row = |buf: &Buffer, y: u16| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        };
        let last = row(&buf, area.height - 1);
        let shown: std::collections::HashSet<AgentId> =
            drawn.rows.iter().map(|(_, id)| *id).collect();
        let below = ids.len() - shown.len();
        assert!(below > 0, "the test needs more cards than the panel holds");
        assert!(last.contains(&format!("+{below} ▼")), "{last:?}");
        assert!(
            !drawn.rows.iter().any(|(y, _)| *y == area.height - 1),
            "the count's row is no card's to click"
        );
        state.scroll_by(1000);
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &scene, &views, &HashMap::new(), &mut state);
        assert!(!row(&buf, area.height - 1).contains('+'));
    }

    /// A group's header belongs to no card: clicking it selected the card
    /// under it, and a selected card's ground spread over the header and the
    /// blank above it, so the selection looked a row taller than its card.
    #[test]
    fn a_selection_covers_its_card_and_not_its_groups_header() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let views = TaskViews::default();
        let area = Rect::new(0, 0, 40, 12);
        let mut state = PanelState {
            selected: Some(a),
            ..PanelState::default()
        };
        let mut buf = Buffer::empty(area);
        let drawn = render(&mut buf, area, &scene, &views, &HashMap::new(), &mut state);
        let first = drawn.rows.first().map(|(y, _)| *y).expect("a card");
        let header = first - 1;
        let header_text: String = (0..area.width)
            .map(|x| buf[(x, header)].symbol().to_owned())
            .collect();
        assert!(
            header_text.contains('('),
            "the row over the card is its header"
        );
        assert!(drawn.rows.iter().all(|(y, _)| *y != header), "no card's");
        assert_ne!(buf[(area.width - 1, header)].bg, SELECTED_BG);
        let body = drawn
            .rows
            .iter()
            .filter(|(_, id)| *id == a)
            .nth(1)
            .map(|(y, _)| *y)
            .expect("a card body row without its status chip");
        assert_eq!(buf[(area.width - 1, body)].bg, SELECTED_BG);
    }

    /// The most urgent cards must answer the pointer too, and moving across
    /// one must never make its existing selection look lost.
    #[test]
    fn a_waiting_card_hover_brightens_without_erasing_selection() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        scene.agents.get_mut(&a).unwrap().state = ActivityState::RequiresAction { reason: None };
        let views = TaskViews::default();
        let area = Rect::new(0, 0, 40, 12);
        let ground = |state: &mut PanelState| {
            let mut buf = Buffer::empty(area);
            let drawn = render(&mut buf, area, &scene, &views, &HashMap::new(), state);
            let (y, _) = drawn
                .rows
                .iter()
                .filter(|(_, id)| *id == a)
                .nth(1)
                .expect("a card body row without its status chip");
            buf[(area.width - 1, *y)].bg
        };
        let mut state = PanelState::default();
        assert_eq!(ground(&mut state), WAIT_BG);
        state.hovered = Some(a);
        assert_eq!(ground(&mut state), WAIT_HOVER_BG);
        state.selected = Some(a);
        assert_eq!(ground(&mut state), WAIT_SELECTED_BG);
    }

    /// A session idle on the rooftop needs nothing from you: its card is its
    /// name and state alone, leaving the room to the cards that do, until you
    /// select it.
    #[test]
    fn an_idle_card_is_one_line_until_selected() {
        let now = SystemTime::now();
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(
            &mut scene,
            &mut r,
            "a",
            None,
            now - Duration::from_secs(7200),
        );
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::Idle;
        slot.state_started_at = now - Duration::from_secs(3600);
        let views = TaskViews::default();
        let area = Rect::new(0, 0, 40, 12);
        let rows = |state: &mut PanelState| {
            let mut buf = Buffer::empty(area);
            render(&mut buf, area, &scene, &views, &HashMap::new(), state)
                .rows
                .iter()
                .filter(|(_, id)| *id == a)
                .count()
        };
        let mut state = PanelState::default();
        assert_eq!(rows(&mut state), 1);
        state.selected = Some(a);
        assert!(rows(&mut state) > 1, "selected, it shows its task");
    }

    /// The panel lists sessions by what they need from you, most urgent
    /// first, so the top of the panel is always the next thing to do; those
    /// waiting on you keep the order they started waiting, the order they
    /// stand in the office's waiting line.
    #[test]
    fn roots_group_by_what_they_need_from_you() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now = t0 + Duration::from_secs(3600);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let ids: Vec<AgentId> = ["idle", "work", "done", "stuck", "wait2", "wait1"]
            .iter()
            .enumerate()
            .map(|(i, sid)| {
                start(
                    &mut scene,
                    &mut r,
                    sid,
                    None,
                    t0 + Duration::from_secs(i as u64),
                )
            })
            .collect();
        let [idle, work, done, stuck, wait2, wait1] = ids[..] else {
            unreachable!()
        };
        let set = |scene: &mut SceneState, id, state, since: Duration| {
            let s = scene.agents.get_mut(&id).unwrap();
            s.state = state;
            s.state_started_at = now - since;
        };
        let run = || ActivityState::Running { item: None };
        let ask = || ActivityState::RequiresAction { reason: None };
        set(
            &mut scene,
            idle,
            ActivityState::Idle,
            Duration::from_secs(20 * 60),
        );
        set(
            &mut scene,
            done,
            ActivityState::Idle,
            Duration::from_secs(5 * 60),
        );
        set(&mut scene, work, run(), Duration::from_secs(60));
        set(&mut scene, stuck, run(), Duration::from_secs(60));
        set(&mut scene, wait2, ask(), Duration::from_secs(30));
        set(&mut scene, wait1, ask(), Duration::from_secs(90));
        let ran = TaskView {
            prompt: Some("修登录页".into()),
            ..TaskView::default()
        };
        let views: TaskViews = std::sync::Arc::new(
            [
                (
                    stuck,
                    TaskView {
                        stuck: Some(crate::tasks::Stuck::Failing(3)),
                        ..TaskView::default()
                    },
                ),
                (done, ran.clone()),
                (idle, ran),
            ]
            .into_iter()
            .collect(),
        );
        let o: Vec<AgentId> = order(&scene, &views, now, &HashMap::new())
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(o, vec![wait1, wait2, stuck, done, work, idle]);
        let group = |id| Group::of(&scene.agents[&id], views.get(&id), now, false);
        assert_eq!(
            group(done),
            Group::Done,
            "done under 15 min waits in your office to be read"
        );
        assert_eq!(
            group(idle),
            Group::Idle,
            "idle 15 min+ rests in the pantry or on the rooftop"
        );
    }

    /// A role dispatched with no task can only ask what to do. With
    /// summaries off nothing reads its reply as a question, and it used to
    /// land in the pantry as done, while it waited on you for its task.
    #[test]
    fn no_task_dispatch_waits_on_you() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now = t0 + Duration::from_secs(3600);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let id = start(&mut scene, &mut r, "ux", None, t0);
        let s = scene.agents.get_mut(&id).unwrap();
        s.state = ActivityState::Idle;
        s.state_started_at = now - Duration::from_secs(20);
        let view = TaskView {
            role: Some(crate::roles::Role::Ux),
            needs_task: true,
            // Summaries off: the raw reply, not the model's 「问：」.
            outcome: Some("这次要我看哪个页面或流程？".into()),
            outcome_summarized: false,
            ..TaskView::default()
        };
        let slot = &scene.agents[&id];
        assert_eq!(waits_on_you(slot, Some(&view), false), Some(Wait::Reply));
        assert_eq!(Group::of(slot, Some(&view), now, false), Group::Waiting);
        let (chip, color) = status(slot, Some(&view), false, now);
        assert!(chip.contains("等你写任务"), "{chip}");
        assert_eq!(color, WAIT);
        // Opened, you have seen what it asked, as with any question.
        assert_eq!(waits_on_you(slot, Some(&view), true), None);
    }

    /// Remote questions cannot depend on an optional service, nor on the
    /// language the office speaks: with no summary, and in either language, a
    /// `问：` paragraph lines its session up and says what it asks.
    #[test]
    fn a_question_paragraph_waits_on_you_without_a_summary() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let id = start(&mut scene, &mut r, "asks", None, t0);
        scene.agents.get_mut(&id).unwrap().state = ActivityState::Idle;
        let slot = &scene.agents[&id];
        let mut view = TaskView {
            prompt: Some("改按钮".into()),
            outcome: Some("问：红还是蓝？".into()),
            asks: true,
            ..TaskView::default()
        };
        for (lang, chip) in [
            (crate::i18n::Lang::Zh, "等你回复"),
            (crate::i18n::Lang::En, "your reply"),
        ] {
            crate::i18n::with(lang, || {
                assert_eq!(waits_on_you(slot, Some(&view), false), Some(Wait::Reply));
                assert!(status(slot, Some(&view), false, t0).0.contains(chip));
                let says = head_wait(slot, Some(&view), false, 40);
                assert_eq!(says.as_deref(), Some("红还是蓝？"));
            });
        }
        view.asks = false;
        assert_eq!(waits_on_you(slot, Some(&view), false), None);
    }

    /// A done session asking you a question needs you as much as a prompt
    /// does, so it waits with them, not in the pantry; but behind them, since
    /// a prompt holds its session mid-turn. Once opened, the question was
    /// seen, and it rests like any read session, leaving the unread result
    /// next in line.
    #[test]
    fn a_question_to_you_waits_behind_the_prompts() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now = t0 + Duration::from_secs(3600);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let [asked, prompt, done] =
            ["asked", "prompt", "done"].map(|sid| start(&mut scene, &mut r, sid, None, t0));
        for (id, state, ago) in [
            (asked, ActivityState::Idle, 600),
            (prompt, ActivityState::RequiresAction { reason: None }, 30),
            (done, ActivityState::Idle, 900 - 60),
        ] {
            let s = scene.agents.get_mut(&id).unwrap();
            s.state = state;
            s.state_started_at = now - Duration::from_secs(ago);
        }
        let outcome = |o: &str| TaskView {
            outcome: Some(o.into()),
            outcome_summarized: true,
            ..TaskView::default()
        };
        let views: TaskViews = std::sync::Arc::new(
            [
                (asked, outcome("问：要不要删旧接口")),
                (done, outcome("登录页已修好")),
            ]
            .into_iter()
            .collect(),
        );
        let none = HashMap::new();
        let o: Vec<AgentId> = order(&scene, &views, now, &none)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(o, vec![prompt, asked, done]);
        let group = |id| Group::of(&scene.agents[&id], views.get(&id), now, false);
        assert_eq!(group(asked), Group::Waiting);
        assert_eq!(
            group(done),
            Group::Done,
            "a plain result is still to read in your office"
        );
        // As the office draws it, which the guest chair and `n` both go by.
        let next = |scene: &SceneState, seen: &HashMap<AgentId, SystemTime>| {
            next_waiting(scene, &views, now, seen)
        };
        assert_eq!(next(&scene, &none), Some(prompt));
        // A prompt just raised has not walked over yet: what opens is the
        // question you see in the guest chair.
        let mut fresh = scene.clone();
        fresh.agents.get_mut(&prompt).unwrap().state_started_at = now - Duration::from_secs(5);
        assert_eq!(next(&fresh, &none), Some(asked));
        assert!(
            status(
                &scene.agents[&asked],
                views.get(&asked),
                false,
                SystemTime::now()
            )
            .0
            .contains("等你回复")
        );

        let opened = HashMap::from([(asked, now - Duration::from_secs(5))]);
        let slot = &scene.agents[&asked];
        assert_eq!(
            waits_on_you(slot, views.get(&asked), read_since_idle(slot, &opened)),
            None
        );
        let mut answered = scene.clone();
        answered.agents.remove(&prompt);
        assert_eq!(
            next(&answered, &opened),
            Some(done),
            "the question seen, the unread result is next"
        );
        assert_eq!(next(&answered, &none), Some(asked));
    }

    /// A running parent's only waiting child still needs an answer. The badge
    /// already counts it, so the next-waiting key must be able to reach it;
    /// adding roots must not put the child back behind an older reply or a
    /// younger prompt in another tree.
    #[test]
    fn a_waiting_subagent_is_next_in_the_global_waiting_order() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now = t0 + Duration::from_secs(3600);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let parent = start(&mut scene, &mut r, "parent", None, t0);
        let child = start(&mut scene, &mut r, "agent-child", Some(parent), t0);
        scene.agents.get_mut(&parent).unwrap().state = ActivityState::Running { item: None };
        let child_slot = scene.agents.get_mut(&child).unwrap();
        child_slot.state = ActivityState::RequiresAction { reason: None };
        child_slot.state_started_at = now - Duration::from_secs(60);
        let mut views = TaskViews::default();
        let seen = HashMap::new();
        let rows = order(&scene, &views, now, &seen);
        assert_eq!(waiting(&scene, &views, &rows, &seen), [child]);
        assert_eq!(next_waiting(&scene, &views, now, &seen), Some(child));

        // Prompts outrank replies across trees, not just among root sessions.
        let reply = start(&mut scene, &mut r, "reply", None, t0);
        let reply_slot = scene.agents.get_mut(&reply).unwrap();
        reply_slot.state = ActivityState::Idle;
        reply_slot.state_started_at = now - Duration::from_secs(600);
        views = std::sync::Arc::new(HashMap::from([(
            reply,
            TaskView {
                outcome: Some("问：可以合并吗？".into()),
                outcome_summarized: true,
                ..TaskView::default()
            },
        )]));
        assert_eq!(next_waiting(&scene, &views, now, &seen), Some(child));

        // Within prompts the oldest state_started_at wins globally too.
        let younger = start(&mut scene, &mut r, "younger", None, t0);
        let younger_slot = scene.agents.get_mut(&younger).unwrap();
        younger_slot.state = ActivityState::RequiresAction { reason: None };
        younger_slot.state_started_at = now - Duration::from_secs(30);
        assert_eq!(next_waiting(&scene, &views, now, &seen), Some(child));
    }

    /// `n` keeps to the guest chair while it holds the older prompt: a
    /// sub-agent's prompt goes first only when it has waited longer, or when
    /// the chair holds no prompt, so the office and `n` disagree only when a
    /// sub-agent the office does not seat has the better claim.
    #[test]
    fn n_takes_the_guest_chair_unless_a_sub_agent_waited_longer() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now = t0 + Duration::from_secs(3600);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let parent = start(&mut scene, &mut r, "parent", None, t0);
        let child = start(&mut scene, &mut r, "agent-child", Some(parent), t0);
        let root = start(&mut scene, &mut r, "root", None, t0);
        let set = |scene: &mut SceneState, id, state, ago: u64| {
            let s = scene.agents.get_mut(&id).unwrap();
            s.state = state;
            s.state_started_at = now - Duration::from_secs(ago);
        };
        let ask = || ActivityState::RequiresAction { reason: None };
        set(
            &mut scene,
            parent,
            ActivityState::Running { item: None },
            300,
        );
        set(&mut scene, child, ask(), 40);
        set(&mut scene, root, ask(), 90);
        let views = TaskViews::default();
        let seen = HashMap::new();
        assert_eq!(
            next_waiting(&scene, &views, now, &seen),
            Some(root),
            "the older prompt"
        );
        set(&mut scene, root, ask(), 30);
        assert_eq!(
            next_waiting(&scene, &views, now, &seen),
            Some(child),
            "the sub waited longer"
        );
        let ran = TaskView {
            prompt: Some("修登录页".into()),
            ..TaskView::default()
        };
        let views: TaskViews = std::sync::Arc::new(HashMap::from([(root, ran)]));
        set(&mut scene, root, ActivityState::Idle, 600);
        assert_eq!(
            next_waiting(&scene, &views, now, &seen),
            Some(child),
            "a result in the chair waits behind any prompt"
        );
    }

    /// A card leads with its repository's initial on the repository's colour
    /// (the colour its sitters' badges wear) and ends on its status as a chip
    /// in the status's colour, so a glance down the panel reads project and
    /// state without reading words.
    #[test]
    fn a_card_wears_its_repo_and_its_status() {
        assert_eq!(avatar_initial("cc·agent-office"), 'A');
        assert_eq!(avatar_initial("cc·_dotfiles"), 'D');
        assert_eq!(avatar_initial(""), '?');
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::RequiresAction { reason: None };
        let ink = Rgb { r: 1, g: 2, b: 3 };
        let look = CardLook {
            name: &slot.label,
            ink: Some(ink),
            selected: false,
            expanded: false,
            read: false,
            summaries: true,
            delegated: None,
        };
        let lines = card(slot, 0, None, &look, 40);
        let first = &lines[0].spans;
        let avatar = first
            .iter()
            .find(|s| s.style.bg == Some(rgb(ink)))
            .expect("an avatar");
        assert_eq!(
            avatar.content.trim(),
            avatar_initial(&slot.label).to_string()
        );
        let chip = first
            .iter()
            .find(|s| s.style.bg == Some(WAIT))
            .expect("a chip before the right margin");
        assert_eq!(chip.style.bg, Some(WAIT), "the status on its colour");
        assert!(chip.content.contains("等你确认"));
        assert_eq!(
            lines[0].width(),
            40,
            "a short name leaves its gap before the right-aligned status, not after it"
        );
    }

    /// The post is what tells two sessions of one repository apart at a
    /// glance: a role's card wears its chip, while a built-in subagent type
    /// is no post and still reads as before its name.
    #[test]
    fn a_role_card_wears_its_chip_and_explore_keeps_its_type() {
        use crate::roles::Role;
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let slot = scene.agents.get(&a).unwrap();
        let look = CardLook {
            name: "agent-office",
            ink: None,
            selected: false,
            expanded: false,
            read: false,
            summaries: true,
            delegated: None,
        };
        let qa = TaskView {
            role: Some(Role::Qa),
            agent_type: Some("office-qa".into()),
            ..TaskView::default()
        };
        let lines = card(slot, 1, Some(&qa), &look, 40);
        let first = &lines[0].spans;
        let chip = first
            .iter()
            .find(|s| s.style.fg == Some(rgb(Role::Qa.post().ink)))
            .expect("a role chip");
        // The role's ink is the text on a dark chip, not a block of colour
        // that outweighs the status beside it.
        assert_eq!(chip.style.bg, Some(rgb(crate::roles::CHIP_BG)));
        assert_eq!(chip.content.trim(), "测");
        assert!(!first.iter().any(|s| s.content.contains("office-qa")));
        let explore = TaskView {
            agent_type: Some("Explore".into()),
            ..TaskView::default()
        };
        let lines = card(slot, 1, Some(&explore), &look, 40);
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|s| s.content.contains("Explore agent-office"))
        );
    }

    /// A finished session waits in the pantry, under 做完待看, until you open
    /// it; opened, its result is read and it is simply idle. Opened while it
    /// still worked, what it went on to finish is unread.
    #[test]
    fn opening_a_finished_session_reads_it() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let now = t0 + Duration::from_secs(600);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::Idle;
        slot.state_started_at = now - Duration::from_secs(60);
        let slot = scene.agents[&a].clone();
        let view = TaskView {
            prompt: Some("修登录页".into()),
            ..TaskView::default()
        };
        let group = |seen: &HashMap<AgentId, SystemTime>| {
            Group::of(&slot, Some(&view), now, read_since_idle(&slot, seen))
        };
        assert_eq!(group(&HashMap::new()), Group::Done);
        let opened = HashMap::from([(a, now - Duration::from_secs(10))]);
        assert_eq!(group(&opened), Group::Idle, "read");
        // Read a minute after it finished, it is up on the rooftop: the card
        // must say it was read, or a 1-minute idle up there reads as a bug.
        assert!(
            status(&slot, Some(&view), true, now)
                .0
                .starts_with("✓ 已看 · 空闲 ")
        );
        // Unread, it is in your office under 做完待看: its chip says done, not
        // idle, which read as nothing to look at.
        assert!(
            status(&slot, Some(&view), false, now)
                .0
                .starts_with("✓ 做完 ")
        );
        let later = now + Duration::from_secs(20 * 60);
        assert!(
            status(&slot, Some(&view), false, later)
                .0
                .starts_with("· 空闲 ")
        );
        let while_working = HashMap::from([(a, now - Duration::from_secs(120))]);
        assert_eq!(
            group(&while_working),
            Group::Done,
            "finished after it was opened"
        );
    }

    /// A working card says how long its turn has run, so a session that has
    /// gone on far longer than its task should stands out without opening it.
    /// One waiting on you says what to do instead: its clock is yours.
    #[test]
    fn a_working_card_says_how_long_its_turn_has_run() {
        let now = SystemTime::now();
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, now);
        let view = TaskView {
            phase: Some(crate::tasks::Phase::Code),
            turn_started: Some(now - Duration::from_secs(12 * 60 + 30)),
            ..TaskView::default()
        };
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::Running {
            item: Some(ToolUse {
                tool_use_id: None,
                detail: None,
                kind: pixtuoid_core::state::ToolKind::Edit,
            }),
        };
        assert_eq!(
            status(slot, Some(&view), false, SystemTime::now()).0,
            "▸ 写码 12m"
        );
        slot.state = ActivityState::Running { item: None };
        assert_eq!(
            status(slot, Some(&view), false, SystemTime::now()).0,
            "… 思考中 12m"
        );
        slot.state = ActivityState::RequiresAction { reason: None };
        assert_eq!(
            status(slot, Some(&view), false, SystemTime::now()).0,
            "! 等你确认"
        );
        // No start known: the card says nothing rather than guess.
        slot.state = ActivityState::Running { item: None };
        assert_eq!(
            status(slot, Some(&TaskView::default()), false, SystemTime::now()).0,
            "… 思考中"
        );
    }

    /// A finished card says what the turn came to, so you can tell which to
    /// read first without opening each; a question for you stands out in the
    /// waiting colour, a raw reply reads dim, and a working card shows its
    /// current call instead.
    #[test]
    fn a_finished_card_says_what_the_turn_came_to() {
        let now = SystemTime::now();
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, now);
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::Idle;
        let done = |o: &str, summarized: bool| TaskView {
            outcome: Some(o.into()),
            outcome_summarized: summarized,
            ..TaskView::default()
        };
        assert_eq!(
            doing(slot, Some(&done("登录页已修好", true)), None),
            Some(("登录页已修好".into(), TEXT))
        );
        assert_eq!(
            doing(slot, Some(&done("问：要不要删旧接口", true)), None).map(|d| d.1),
            Some(WAIT)
        );
        assert_eq!(
            doing(slot, Some(&done("已修好，补了测试", false)), None).map(|d| d.1),
            Some(DIM)
        );
        slot.state = ActivityState::Running { item: None };
        assert_eq!(doing(slot, Some(&done("登录页已修好", true)), None), None);
        // Claude's idle prompt moves it to 等你批; the question stays shown.
        slot.state = ActivityState::RequiresAction {
            reason: Some("Claude is waiting for your input".into()),
        };
        assert_eq!(
            doing(slot, Some(&done("问：要不要删旧接口", true)), None).map(|d| d.0),
            Some("等你回复：问：要不要删旧接口".into())
        );
    }

    /// A parent handing work out has "Delegating" as its call, pixtuoid's
    /// English, saying again what its 分派中 chip says. Its card says what
    /// the subagent is on instead, or nothing while that is not known.
    #[test]
    fn a_delegating_card_says_what_its_subagent_is_on() {
        use pixtuoid_core::ToolDetail;
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let p = start(&mut scene, &mut r, "p", None, t0);
        r.apply(
            &mut scene,
            AgentEvent::ToolUseStart {
                agent_id: p,
                tool_use_id: Some("t1".into()),
                detail: Some(ToolDetail::Task),
            },
            t0,
            Transport::Hook,
        );
        assert!(matches!(
            &scene.agents[&p].state,
            ActivityState::Running {
                item: Some(ToolUse {
                    kind: ToolKind::Task,
                    ..
                })
            }
        ));
        let mut views = HashMap::new();
        assert_eq!(
            delegated(&scene, &std::sync::Arc::new(views.clone()), p),
            None
        );
        assert_eq!(doing(&scene.agents[&p], None, None), None);
        let kid = start(
            &mut scene,
            &mut r,
            "kid",
            Some(p),
            t0 + Duration::from_secs(1),
        );
        scene.agents.get_mut(&kid).unwrap().state = ActivityState::Running { item: None };
        views.insert(
            kid,
            TaskView {
                line: Some("结算页加优惠券输入框".into()),
                role: Some(crate::roles::Role::Frontend),
                ..TaskView::default()
            },
        );
        let views = std::sync::Arc::new(views);
        let on = delegated(&scene, &views, p);
        assert_eq!(on.as_deref(), Some("前端 · 结算页加优惠券输入框"));
        let (line, _) = doing(&scene.agents[&p], None, on.as_deref()).expect("a line");
        assert!(!line.contains("Delegating"), "{line}");
        // Done, it is no longer what the parent waits on.
        scene.agents.get_mut(&kid).unwrap().state = ActivityState::Idle;
        assert_eq!(delegated(&scene, &views, p), None);
    }

    /// Over a head in your office the task said nothing of why it is
    /// there: the head says the question asked, or the call to approve, with
    /// its path made short enough to keep the file name.
    #[test]
    fn a_waiting_head_says_what_it_waits_on() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let a = start(&mut scene, &mut r, "a", None, t0);
        let slot = scene.agents.get_mut(&a).unwrap();
        slot.state = ActivityState::Idle;
        let asked = TaskView {
            line: Some("修登录页".into()),
            outcome: Some("问：要不要删旧接口".into()),
            outcome_summarized: true,
            ..TaskView::default()
        };
        assert_eq!(
            head_wait(slot, Some(&asked), false, 40).as_deref(),
            Some("要不要删旧接口")
        );
        // Opened, it is no longer waiting: the task shows again.
        assert_eq!(head_wait(slot, Some(&asked), true, 40), None);
        let tool = TaskView {
            recent_tools: vec![
                "Bash: ls".into(),
                "Edit: /repo/src/very/deep/login.rs".into(),
            ],
            ..TaskView::default()
        };
        slot.state = ActivityState::RequiresAction {
            reason: Some("permission".into()),
        };
        let head = head_wait(slot, Some(&tool), false, 14).expect("a head line");
        assert_eq!(head, "Edit: login.rs");
        assert!(crate::text::cells(&head) <= 14, "{head}");
        // Working, it waits on nothing.
        slot.state = ActivityState::Running { item: None };
        assert_eq!(head_wait(slot, Some(&tool), false, 14), None);
    }

    /// A PM's own calls are only the handing out; its card says how far
    /// the plan is and who is on what, wherever it sits, so the plan does
    /// not hang on a seat in the meeting room.
    #[test]
    fn a_pms_card_shows_its_plan_not_its_last_call() {
        use crate::tasks::extract::TodoState;
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        let id = start(&mut scene, &mut r, "pm", None, t0);
        let slot = scene.agents.get_mut(&id).unwrap();
        slot.state = ActivityState::Running { item: None };
        let view = TaskView {
            role: Some(crate::roles::Role::Pm),
            todos: vec![
                (TodoState::Done, "产品：写验收".into()),
                (TodoState::Doing, "前端：结算页加优惠券输入框".into()),
                (TodoState::Doing, "后端：优惠券接口".into()),
                (TodoState::Pending, "测试".into()),
            ],
            ..TaskView::default()
        };
        assert_eq!(
            doing(slot, Some(&view), None),
            Some(("计划 1/4 · 前端▸ 后端▸".into(), TEXT))
        );
    }

    /// A turn that ended on an open plan is drawn working via an internal
    /// marker. The card must name the item: the marker on the second line
    /// would read as a tool the session is calling.
    #[test]
    fn an_open_plan_card_names_the_item_not_the_marker() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(4);
        let mut r = Reducer::new();
        let id = start(&mut scene, &mut r, "open", None, now);
        let slot = scene.agents.get_mut(&id).unwrap();
        slot.state = ActivityState::Running {
            item: Some(ToolUse {
                tool_use_id: None,
                detail: Some(ON_TODO.into()),
                kind: pixtuoid_core::state::ToolKind::Other,
            }),
        };
        let view = TaskView {
            todo: Some("补回归测试".into()),
            ..TaskView::default()
        };
        let chip = status(slot, Some(&view), false, now).0;
        assert!(!chip.contains("做完"), "not done: {chip}");
        assert!(chip.contains("待办未完"), "still on the plan: {chip}");
        assert_eq!(
            doing(slot, Some(&view), None).map(|d| d.0),
            Some("补回归测试".into())
        );
    }

    /// An empty office is where a first run lands: it must say the next
    /// command to run, and stop saying it once that step is done.
    #[test]
    fn an_empty_office_lists_the_steps_still_to_take() {
        let text = |st: &PanelState| {
            empty_lines(st, 200)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let fresh = PanelState::default();
        assert!(text(&fresh).contains("agent-office connect"));
        assert!(text(&fresh).contains("agent-office roles install"));
        let set = PanelState {
            hooks: true,
            roles: true,
            summaries: true,
            ..PanelState::default()
        };
        assert!(!text(&set).contains("agent-office connect"));
        assert!(!text(&set).contains("roles install"));
        assert!(text(&set).contains("会话"), "how to get a worker in stays");
    }

    #[test]
    fn a_turn_counts_from_a_minute_and_in_hours_past_one() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let after = |s| turn_took(t0, t0 + Duration::from_secs(s));
        assert_eq!(after(59), None);
        assert_eq!(after(60).as_deref(), Some("1m"));
        assert_eq!(after(3599).as_deref(), Some("59m"));
        assert_eq!(after(3600 + 5 * 60).as_deref(), Some("1h05m"));
        // A clock that went backwards is no turn length at all.
        assert_eq!(turn_took(t0 + Duration::from_secs(5), t0), None);
    }

    #[test]
    fn a_wait_names_the_call_awaiting_approval() {
        assert_eq!(
            waiting_on(Some("permission"), Some("Bash rm -rf build")),
            "等你批准：Bash rm -rf build"
        );
        assert_eq!(waiting_on(Some("permission"), None), "等你批准工具调用");
        assert_eq!(
            waiting_on(Some("Claude is waiting for your input"), None),
            "等你回复"
        );
        assert_eq!(waiting_on(Some("Something else"), None), "Something else");
    }

    #[test]
    fn wrap_words_keeps_a_command_whole() {
        assert_eq!(
            wrap_words("Connect hooks: agent-office connect", 20),
            vec!["Connect hooks:", "agent-office connect"]
        );
        assert_eq!(
            wrap_words("一二三四五六七", 6),
            vec!["一二三", "四五六", "七"]
        );
    }

    #[test]
    fn wrap_breaks_cjk_by_cells() {
        let lines = wrap("一二三四五六七", 6);
        assert_eq!(lines, vec!["一二三", "四五六", "七"]);
    }

    /// The bar is the one place a post is chosen without reading a menu, so
    /// every chip has to be there in the roster's order, hit-testable, and
    /// the row above has to name the host the click will open — the same
    /// keys send to either CLI.
    #[test]
    fn the_role_bar_names_every_post_and_says_where_it_goes() {
        use crate::roles::Backend;
        let labels = bar_labels(46).expect("nine posts fit a 46-cell panel");
        assert_eq!(labels.len(), 2, "four and five to a row, not eight and one");
        assert!(labels[0].len().min(labels[1].len()) > 1, "no row of one");
        let area = Rect::new(0, 0, 46, 3);
        let mut buf = Buffer::empty(area);
        let mut drawn = Drawn::default();
        let bar = crate::core::DispatchBar {
            active: Backend::Dsh,
            repo: "shop".to_owned(),
            hosts: crate::roles::Backend::ALL
                .iter()
                .map(|host| (*host, true))
                .collect(),
        };
        role_bar(
            0, 0, area.width, &bar, &labels, None, None, &mut buf, &mut drawn,
        );
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("shop →"), "the repository leads: {text}");
        for host in crate::roles::Backend::ALL {
            assert!(text.contains(host.short()), "every host has a chip: {text}");
        }
        let roster: Vec<_> = crate::roles::ROSTER.iter().map(|p| p.role).collect();
        assert_eq!(
            drawn
                .roles
                .iter()
                .map(|(_, _, _, r)| *r)
                .collect::<Vec<_>>(),
            roster
        );
        for &(row, col, w, role) in &drawn.roles {
            assert!(row >= 1, "the host line keeps the first row");
            // A wide glyph's second cell holds a space.
            let chip: String = (col..col + w)
                .map(|i| buf[(i, row)].symbol())
                .filter(|s| *s != " ")
                .collect();
            assert_eq!(chip, role.name(), "the chip draws its own post");
        }
        for pair in drawn.roles.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            assert!(
                a.0 < b.0 || a.1 + a.2 <= b.1,
                "chips do not overlap: {a:?} {b:?}"
            );
        }
        // Every host is one click away on the host row, and no chip reaches
        // into the posts below it.
        assert_eq!(
            drawn
                .hosts
                .iter()
                .map(|(_, _, _, host)| *host)
                .collect::<Vec<_>>(),
            crate::roles::Backend::ALL.to_vec()
        );
        for &(row, col, w, host) in &drawn.hosts {
            assert_eq!(row, 0, "the hosts share the row above the posts");
            assert!(col + w <= area.width, "{host:?} fits in the panel");
            let chip: String = (col..col + w)
                .map(|i| buf[(i, 0)].symbol())
                .filter(|s| *s != " ")
                .collect();
            assert_eq!(chip, host.short(), "the chip names its host");
        }
        // These chips act immediately on a click, so their hover ground must
        // be visible before that click, just as it is on a card.
        let &(role_y, role_x, _, role) = &drawn.roles[2];
        let &(host_y, host_x, _, host) = &drawn.hosts[0];
        let mut hovered = Buffer::empty(area);
        role_bar(
            0,
            0,
            area.width,
            &bar,
            &labels,
            Some(role),
            Some(host),
            &mut hovered,
            &mut Drawn::default(),
        );
        assert_eq!(hovered[(role_x, role_y)].bg, CHIP_HOVER_BG);
        assert_eq!(hovered[(host_x, host_y)].bg, CHIP_HOVER_BG);
    }

    /// A panel too narrow to hold the roster in two rows keeps the bar out:
    /// half a roster you can still click is worse than the picker.
    #[test]
    fn a_panel_too_narrow_for_the_roster_has_no_bar() {
        assert!(bar_labels(46).is_some());
        assert!(bar_labels(18).is_none());
    }

    /// The bar keeps the panel's bottom rows: a bar that pushed cards under
    /// itself would hide the session you dispatched from, and one that came
    /// and went with the list would move under the pointer.
    #[test]
    fn the_role_bar_keeps_its_rows_and_cards_stay_above_them() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut scene = SceneState::uniform(8);
        let mut r = Reducer::new();
        for i in 0..8 {
            start(
                &mut scene,
                &mut r,
                &format!("b{i}"),
                None,
                t0 + Duration::from_secs(i),
            );
        }
        let views = TaskViews::default();
        let area = Rect::new(0, 0, 46, 16);
        let mut state = PanelState::default();
        let mut buf = Buffer::empty(area);
        let drawn = render(&mut buf, area, &scene, &views, &HashMap::new(), &mut state);
        assert!(drawn.roles.is_empty(), "no host to dispatch to, no bar");

        state.bar = Some(crate::core::DispatchBar {
            active: crate::roles::Backend::Claude,
            repo: "shop".to_owned(),
            hosts: crate::roles::Backend::ALL
                .iter()
                .map(|host| (*host, true))
                .collect(),
        });
        let mut buf = Buffer::empty(area);
        let drawn = render(&mut buf, area, &scene, &views, &HashMap::new(), &mut state);
        assert_eq!(drawn.roles.len(), crate::roles::ROSTER.len());
        assert_eq!(drawn.hosts.len(), crate::roles::Backend::ALL.len());
        let bar_top = drawn.roles.iter().map(|(y, _, _, _)| *y).min().unwrap();
        let bar_bottom = drawn.roles.iter().map(|(y, _, _, _)| *y).max().unwrap();
        assert_eq!(bar_top, area.height - 2, "the host line sits right above");
        assert_eq!(
            bar_bottom,
            area.height - 1,
            "and the chip rows end the panel"
        );
        let card_rows = drawn.rows.iter().map(|(y, _)| *y).max().unwrap();
        assert!(
            card_rows < bar_top - 1,
            "cards stop above the bar's host line"
        );
    }

    /// The host chips are the only way to switch, so a long repository name
    /// gives way rather than pushing them off the row.
    #[test]
    fn a_long_repository_name_leaves_room_for_every_host() {
        let area = Rect::new(0, 0, 46, 3);
        let mut buf = Buffer::empty(area);
        let mut drawn = Drawn::default();
        let bar = crate::core::DispatchBar {
            active: crate::roles::Backend::Claude,
            repo: "deepseek-harness-integration-26040d-b03f2774".to_owned(),
            hosts: crate::roles::Backend::ALL
                .iter()
                .map(|host| (*host, true))
                .collect(),
        };
        let labels = bar_labels(46).unwrap();
        role_bar(
            0, 0, area.width, &bar, &labels, None, None, &mut buf, &mut drawn,
        );
        assert_eq!(
            drawn.hosts.len(),
            crate::roles::Backend::ALL.len(),
            "every host still has a chip"
        );
        for &(_, col, w, _) in &drawn.hosts {
            assert!(col + w <= area.width, "and every chip is inside the panel");
        }
    }
}
