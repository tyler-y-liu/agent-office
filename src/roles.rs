//! The office's roles: a software team's posts, installed as Claude Code
//! agent definitions (`~/.claude/agents/office-<id>.md`) so a session can be
//! one, or hand work to one, and recognised in transcripts so each worker
//! shows which post it holds.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use pixtuoid_core::sprite::Rgb;

use crate::control::Code;
use crate::store::Begun;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Pm,
    Product,
    Ux,
    Architect,
    Frontend,
    Backend,
    Qa,
    Devops,
    Reviewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Claude,
    Dsh,
    Cursor,
}

impl Backend {
    /// Case aside, so `--agent Cursor` is not refused for its capital.
    fn of_id(id: &str) -> Option<Self> {
        match id.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "dsh" => Some(Self::Dsh),
            "cursor" | "cursor-agent" => Some(Self::Cursor),
            _ => None,
        }
    }

    /// The host after this one in [`Self::ALL`], wrapping round.
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|b| *b == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// The first host after this one, going round once, that `ready` passes:
    /// what `h` in the picker switches to. A host not set up is skipped, so
    /// one key never lands on a host that would only answer with an error.
    pub fn next_ready(self, ready: impl Fn(Self) -> bool) -> Option<Self> {
        std::iter::successors(Some(self.next()), |h| Some(h.next()))
            .take(Self::ALL.len() - 1)
            .find(|h| ready(*h))
    }

    /// Its name as the picker and notes say it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Dsh => "DeepSeek Harness",
            Self::Cursor => "Cursor",
        }
    }

    /// Its name where room is short: the panel's host row carries one chip
    /// per host, so a third one has to fit beside the first two.
    pub fn short(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Dsh => "DSH",
            Self::Cursor => "Cursor",
        }
    }

    /// Every host a dispatch could go to, in the order the bar lists them.
    /// A new host is added here and in [`Self::short`], and the bar picks it
    /// up without another layout.
    pub const ALL: &'static [Self] = &[Self::Claude, Self::Dsh, Self::Cursor];
}

/// `AGENT_OFFICE_DISPATCH_HOST` as a host. `follow` (and anything unknown)
/// means "whichever host the picked worker came from", which is the default.
fn parse_host(value: &str) -> Option<Backend> {
    match value.trim().to_ascii_lowercase().as_str() {
        "follow" | "auto" | "" => None,
        other => Backend::of_id(other),
    }
}

pub struct Post {
    pub role: Role,
    pub id: &'static str,
    pub zh: &'static str,
    pub en: &'static str,
    /// The one character its chip shows in Chinese.
    pub glyph: &'static str,
    /// What its chip shows in English: a CJK glyph means nothing to an
    /// English reader.
    pub abbr: &'static str,
    pub ink: Rgb,
    template: &'static str,
    template_en: &'static str,
}

/// What a role's chip sits on, its ink the text: a block of the ink itself
/// outweighed the status chip beside it.
pub const CHIP_BG: Rgb = ink(0x25, 0x2a, 0x33);

// Inks stay clear of the status colours (working green, stuck red, done
// yellow, waiting orange), since a chip sits next to its status everywhere.
const fn ink(r: u8, g: u8, b: u8) -> Rgb {
    Rgb { r, g, b }
}

/// In the picker's order: digits 1–9 pick these, 0 the PM.
pub const ROSTER: &[Post] = &[
    Post {
        role: Role::Product,
        id: "product",
        zh: "产品",
        en: "Product",
        glyph: "产",
        abbr: "PD",
        ink: ink(0xe0, 0x8f, 0x5a),
        template: include_str!("../roles/office-product.md"),
        template_en: include_str!("../roles/en/office-product.md"),
    },
    Post {
        role: Role::Ux,
        id: "ux",
        zh: "设计",
        en: "Design",
        glyph: "设",
        abbr: "UX",
        ink: ink(0xee, 0x86, 0xd0),
        template: include_str!("../roles/office-ux.md"),
        template_en: include_str!("../roles/en/office-ux.md"),
    },
    Post {
        role: Role::Architect,
        id: "architect",
        zh: "架构",
        en: "Architect",
        glyph: "架",
        abbr: "AR",
        ink: ink(0x7f, 0x8c, 0xf0),
        template: include_str!("../roles/office-architect.md"),
        template_en: include_str!("../roles/en/office-architect.md"),
    },
    Post {
        role: Role::Frontend,
        id: "frontend",
        zh: "前端",
        en: "Frontend",
        glyph: "前",
        abbr: "FE",
        ink: ink(0x4f, 0xa8, 0xe8),
        template: include_str!("../roles/office-frontend.md"),
        template_en: include_str!("../roles/en/office-frontend.md"),
    },
    Post {
        role: Role::Backend,
        id: "backend",
        zh: "后端",
        en: "Backend",
        glyph: "后",
        abbr: "BE",
        ink: ink(0x3f, 0xa8, 0xb8),
        template: include_str!("../roles/office-backend.md"),
        template_en: include_str!("../roles/en/office-backend.md"),
    },
    Post {
        role: Role::Qa,
        id: "qa",
        zh: "测试",
        en: "QA",
        glyph: "测",
        abbr: "QA",
        ink: ink(0x5c, 0xc8, 0xd8),
        template: include_str!("../roles/office-qa.md"),
        template_en: include_str!("../roles/en/office-qa.md"),
    },
    Post {
        role: Role::Devops,
        id: "devops",
        zh: "运维",
        en: "DevOps",
        glyph: "运",
        abbr: "OPS",
        ink: ink(0xc9, 0xa2, 0x3a),
        template: include_str!("../roles/office-devops.md"),
        template_en: include_str!("../roles/en/office-devops.md"),
    },
    Post {
        role: Role::Reviewer,
        id: "reviewer",
        zh: "审查",
        en: "Reviewer",
        glyph: "审",
        abbr: "RV",
        ink: ink(0x8a, 0x9b, 0xb0),
        template: include_str!("../roles/office-reviewer.md"),
        template_en: include_str!("../roles/en/office-reviewer.md"),
    },
    Post {
        role: Role::Pm,
        id: "pm",
        zh: "项目经理",
        en: "PM",
        glyph: "管",
        abbr: "PM",
        ink: ink(0xc4, 0x9c, 0xf0),
        template: include_str!("../roles/office-pm.md"),
        template_en: include_str!("../roles/en/office-pm.md"),
    },
];

/// Agent names carry this before the role's id, so a user's own agents
/// never read as one of ours.
const PREFIX: &str = "office-";

/// What the ledger, events and receipts record for a session started with no
/// role. Never left empty: an empty role marks a copy, which drops off lists.
pub const PLAIN: &str = "plain";

impl Role {
    pub fn post(self) -> &'static Post {
        ROSTER
            .iter()
            .find(|p| p.role == self)
            .expect("every role is on the roster")
    }

    pub fn of_id(id: &str) -> Option<Self> {
        ROSTER.iter().find(|p| p.id == id).map(|p| p.role)
    }

    /// The role a subagent type names: `office-qa`, or a plugin's
    /// `plugin:office-qa`. Built-in types (Explore, Plan, general-purpose)
    /// are no role.
    pub fn of_agent_type(t: &str) -> Option<Self> {
        let name = t.rsplit(':').next().unwrap_or(t);
        Self::of_id(name.strip_prefix(PREFIX)?)
    }

    /// What its chip shows, in the UI's language.
    pub fn chip(self) -> &'static str {
        let post = self.post();
        crate::i18n::t(post.glyph, post.abbr)
    }

    /// Its post in the UI's language.
    pub fn name(self) -> &'static str {
        let post = self.post();
        crate::i18n::t(post.zh, post.en)
    }

    pub fn agent_name(self) -> String {
        format!("{PREFIX}{}", self.post().id)
    }
}

/// A prompt opening with `[office:<id>]` names the role its session is to
/// take; the rest of the prompt follows it. Only at the very start and only
/// for a known id, so a prompt quoting a marker mid-text, or a typo, is
/// nobody's role.
pub fn parse_marker(text: &str) -> Option<(Role, &str)> {
    let rest = text.trim_start().strip_prefix("[office:")?;
    let (id, rest) = rest.split_once(']')?;
    Some((Role::of_id(id)?, rest))
}

/// The line a dispatched prompt's task starts on, after the role's card:
/// Chinese, then English; the last is only read, as pasting a prompt can
/// turn its colon into this one.
const TASK_HEADS: [&str; 3] = ["任务：", "Task: ", "任务:"];
/// What a prompt dispatched without a task says in its place.
const NO_TASKS: [&str; 3] = [
    "还没定，先问我要做什么。",
    "Not set yet: ask me what to do first.",
    // Pasted, as in [`TASK_HEADS`].
    "还没定,先问我要做什么。",
];

fn task_head() -> &'static str {
    crate::i18n::t(TASK_HEADS[0], TASK_HEADS[1])
}

/// The task in what follows a marker: past the card when the prompt was
/// dispatched with one, else all of it; `None` when there is none yet.
/// Either language's head counts: a transcript outlives a change of
/// `AGENT_OFFICE_LANG`. The earliest one is the real head; a later one is
/// inside the task, e.g. a relayed reply in the other language.
pub fn task_of(rest: &str) -> Option<&str> {
    let task = TASK_HEADS
        .iter()
        .filter_map(|h| {
            let head = format!("\n{h}");
            rest.find(&*head).map(|i| (i, i + head.len()))
        })
        .min()
        .map_or(rest, |(_, end)| &rest[end..])
        .trim();
    (!task.is_empty() && !NO_TASKS.contains(&task)).then_some(task)
}

impl Post {
    /// Its agent file in the UI's language, so a role answers in the
    /// language its user reads.
    pub(crate) fn template(&self) -> &'static str {
        crate::i18n::t(self.template, self.template_en)
    }
}

pub(crate) fn frontmatter_end(template: &str) -> usize {
    template
        .strip_prefix("---\n")
        .and_then(|t| t.find("\n---\n"))
        .map_or(0, |i| i + "---\n".len() + "\n---\n".len())
}

/// The short part of a role's brief: what it does, without its checklist,
/// for a prompt to carry in full.
pub fn card(role: Role) -> &'static str {
    brief_head(role.post().template())
}

fn brief_head(t: &str) -> &str {
    let body = &t[frontmatter_end(t)..];
    body.split("\n## ").next().unwrap_or(body).trim()
}

/// [`card`] as a Cursor session reads it: the prompt is the only place a
/// Cursor PM learns how to delegate, so it must name Cursor's tool too.
pub fn cursor_card(role: Role) -> String {
    cursor_brief(role.post(), card(role))
}

/// What sits under our ownership mark: the text the hash in it covers.
const MARK: &str = "<!-- agent-office role=";

/// A role's file as installed for `host`: its template and our mark, with a
/// hash of the template so an edit by hand is told from a stale copy.
fn rendered(post: &Post, host: Backend) -> String {
    render(post, &host_template(post, host, post.template()))
}

/// `template` (one language's) as `host` reads it.
fn host_template(post: &Post, host: Backend, template: &str) -> String {
    match host {
        Backend::Cursor => cursor_template(post, template),
        Backend::Claude | Backend::Dsh => template.to_owned(),
    }
}

/// A role for Cursor's agents: its name and description, the model the
/// session runs, and the same brief. `tools:` goes, since Cursor reads no
/// tool list; a read-only role keeps that promise in its brief, as the
/// Claude one does with Bash in hand. Cursor's PM hands work on with the
/// Task tool, which takes the same `subagent_type`. The templates are built
/// in, so a test (not a runtime check) holds the rewrite to their wording.
fn cursor_template(post: &Post, template: &str) -> String {
    let end = frontmatter_end(template);
    let meta: Vec<&str> = template[..end]
        .lines()
        .filter(|l| l.starts_with("name:") || l.starts_with("description:"))
        .collect();
    let body = cursor_brief(post, &template[end..]);
    format!("---\n{}\nmodel: inherit\n---\n{body}", meta.join("\n"))
}

/// A role's brief as a Cursor session reads it: the PM's delegation goes
/// through the Task tool, every other role's is the same text.
fn cursor_brief(post: &Post, brief: &str) -> String {
    if post.role != Role::Pm {
        return brief.to_owned();
    }
    brief
        .replace("Agent 工具", "Task 工具")
        .replace("Agent tool", "Task tool")
}

fn render(post: &Post, template: &str) -> String {
    let body = template.trim_end();
    let sha = crate::tasks::memo::key(&[body]);
    format!("{body}\n{MARK}{} sha={sha} -->\n", post.id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Missing,
    /// Ours and as written: the current template, or an older one.
    Ours {
        current: bool,
    },
    /// Ours and current, but in the other language: `install` brings it
    /// over to the UI's, yet it is no older version.
    OtherLang,
    /// Ours but changed by hand since.
    Edited,
    /// A file of the same name that is not ours.
    Foreign,
}

fn state_of(post: &Post, host: Backend, text: Option<&str>) -> State {
    let Some(text) = text else {
        return State::Missing;
    };
    let Some(at) = text.rfind(MARK) else {
        return State::Foreign;
    };
    let body = text[..at].trim_end();
    let Some(end) = text[at..].find("-->").map(|i| at + i + "-->".len()) else {
        return State::Edited;
    };
    let sha = text[at..end]
        .split("sha=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next());
    // The mark hashes the template it came from, which is all the body was
    // unless someone changed it; anything added after the mark is the
    // user's too, and a rewrite or delete would lose it.
    if sha != Some(crate::tasks::memo::key(&[body]).as_str()) || !text[end..].trim().is_empty() {
        return State::Edited;
    }
    if text == rendered(post, host) {
        return State::Ours { current: true };
    }
    let other = crate::i18n::t(post.template_en, post.template);
    if text == render(post, &host_template(post, host, other)) {
        return State::OtherLang;
    }
    State::Ours { current: false }
}

/// Where `host` reads agent files from. DSH takes its roles as one plugin
/// instead ([`crate::dsh_roles`]), so it has no such directory.
pub fn agents_dir(host: Backend) -> Result<PathBuf> {
    match host {
        Backend::Claude => Ok(crate::tasks::claude_dir()
            .context("找不到 Claude 配置目录")?
            .join("agents")),
        Backend::Cursor => crate::cursor::agents_dir().context("找不到 Cursor 配置目录"),
        Backend::Dsh => anyhow::bail!("DSH 的角色装成插件，没有 agents 目录"),
    }
}

fn path_of(dir: &Path, post: &Post) -> PathBuf {
    dir.join(format!("{PREFIX}{}.md", post.id))
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("读 {} 失败", path.display())),
    }
}

pub fn status(dir: &Path, host: Backend) -> Result<Vec<(&'static Post, State)>> {
    ROSTER
        .iter()
        .map(|p| Ok((p, state_of(p, host, read(&path_of(dir, p))?.as_deref()))))
        .collect()
}

/// Claude Code reads these while running: a rename never shows one half
/// written; a symlinked file (dotfiles) is written through so the link
/// survives.
fn write(path: &Path, text: &str) -> Result<()> {
    let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let result = if linked {
        std::fs::write(path, text)
    } else {
        let tmp = path.with_extension("md.agent-office.tmp");
        std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path))
    };
    result.with_context(|| format!("写 {} 失败", path.display()))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub written: Vec<&'static str>,
    pub kept_edited: Vec<&'static str>,
    pub kept_foreign: Vec<&'static str>,
}

/// Write every role missing or out of date. One edited by hand is kept
/// unless `force`; a file of the same name that is not ours never is.
pub fn install(dir: &Path, host: Backend, force: bool) -> Result<Outcome> {
    std::fs::create_dir_all(dir).with_context(|| format!("建 {} 失败", dir.display()))?;
    let mut out = Outcome::default();
    for (post, state) in status(dir, host)? {
        match state {
            State::Ours { current: true } => continue,
            State::Foreign => {
                out.kept_foreign.push(post.id);
                continue;
            }
            State::Edited if !force => {
                out.kept_edited.push(post.id);
                continue;
            }
            _ => {}
        }
        write(&path_of(dir, post), &rendered(post, host))?;
        out.written.push(post.id);
    }
    Ok(out)
}

/// Delete our roles. One edited by hand is kept unless `force`; a file that
/// is not ours never goes.
pub fn remove(dir: &Path, host: Backend, force: bool) -> Result<Outcome> {
    let mut out = Outcome::default();
    for (post, state) in status(dir, host)? {
        match state {
            State::Missing => {}
            State::Foreign => out.kept_foreign.push(post.id),
            State::Edited if !force => out.kept_edited.push(post.id),
            _ => {
                let path = path_of(dir, post);
                std::fs::remove_file(&path)
                    .with_context(|| format!("删 {} 失败", path.display()))?;
                out.written.push(post.id);
            }
        }
    }
    Ok(out)
}

fn report(dir: &Path, verb: &str, out: &Outcome) {
    if out == &Outcome::default() {
        println!("没有要{verb}的");
    }
    if !out.written.is_empty() {
        println!("已{verb}：{}", out.written.join("、"));
    }
    if !out.kept_edited.is_empty() {
        println!(
            "改过的没动：{}（加 --force 覆盖）",
            out.kept_edited.join("、")
        );
    }
    if !out.kept_foreign.is_empty() {
        println!(
            "同名但不是 agent-office 写的，没动：{}",
            out.kept_foreign.join("、")
        );
    }
    println!("目录：{}", dir.display());
}

/// Pull the optional host out without disturbing the command's other words.
/// Omitting it keeps every pre-DSH invocation on Claude Code.
fn take_backend<'a>(args: &'a [&'a str]) -> Result<(Backend, Vec<&'a str>)> {
    let mut backend = Backend::Claude;
    let mut seen = false;
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.iter().copied();
    while let Some(arg) = it.next() {
        let id = if arg == "--agent" {
            Some(it.next().context("--agent 需要 claude、dsh 或 cursor")?)
        } else {
            arg.strip_prefix("--agent=")
        };
        if let Some(id) = id {
            anyhow::ensure!(!seen, "--agent 只能给一个");
            backend = Backend::of_id(id)
                .with_context(|| format!("不认识 agent {id}：可选 claude、dsh、cursor"))?;
            seen = true;
        } else {
            rest.push(arg);
        }
    }
    Ok((backend, rest))
}

/// `agent-office roles [install|remove] [--force] [--agent claude|dsh|cursor]`.
pub fn cli(args: &[&str]) -> Result<()> {
    let (backend, args) = take_backend(args)?;
    if backend == Backend::Dsh {
        return crate::dsh_roles::cli(&args);
    }
    let args: &[&str] = &args;
    let dir = agents_dir(backend)?;
    match args {
        [] => {
            for (post, state) in status(&dir, backend)? {
                let s = match state {
                    State::Missing => "没装",
                    State::Ours { current: true } => "已装",
                    State::Ours { current: false } => "已装（旧版，install 会升级）",
                    State::OtherLang => "已装（另一种语言的版本，install 会换成界面语言）",
                    State::Edited => "已装（改过）",
                    State::Foreign => "同名文件不是 agent-office 的",
                };
                println!("{:<17} {} {s}", post.role.agent_name(), post.zh);
            }
            println!("目录：{}", dir.display());
        }
        ["install", rest @ ..] if rest.iter().all(|a| *a == "--force") => {
            let out = install(&dir, backend, rest.contains(&"--force"))?;
            report(&dir, "写入", &out);
            println!(
                "{}",
                if backend == Backend::Cursor {
                    "新开的 cursor-agent 才看得到。项目里 .cursor/agents/ 下的同名文件会盖过这里的。"
                } else {
                    "新开的 Claude 会话才看得到。项目里 .claude/agents/ 下的同名文件会盖过这里的。"
                }
            );
        }
        ["remove", rest @ ..] if rest.iter().all(|a| *a == "--force") => {
            let out = remove(&dir, backend, rest.contains(&"--force"))?;
            report(&dir, "删除", &out);
        }
        _ => anyhow::bail!(
            "用法：agent-office roles [install|remove] [--force] [--agent claude|dsh|cursor]"
        ),
    }
    Ok(())
}

/// The doctor's line on `host`'s roles, and whether every one is in.
pub fn doctor_line(host: Backend) -> (bool, String) {
    let Ok(dir) = agents_dir(host) else {
        return (false, format!("找不到 {} 配置目录", host.short()));
    };
    let Ok(states) = status(&dir, host) else {
        return (false, format!("读不了 {}", dir.display()));
    };
    let count = |f: fn(&State) -> bool| states.iter().filter(|(_, s)| f(s)).count();
    let ours = count(|s| matches!(s, State::Ours { .. } | State::OtherLang | State::Edited));
    let edited = count(|s| *s == State::Edited);
    let stale = count(|s| *s == State::Ours { current: false });
    let mut line = format!("{ours}/{} 个已装在 {}", ROSTER.len(), dir.display());
    if edited > 0 {
        line += &format!("，{edited} 个改过");
    }
    let install = match host {
        Backend::Cursor => "agent-office roles install --agent cursor",
        _ => "agent-office roles install",
    };
    if stale > 0 {
        line += &format!("，{stale} 个是旧版（{install} 升级）");
    }
    if ours == 0 {
        line += &format!("；{install} 安装");
    }
    (
        ours == ROSTER.len(),
        line + "。项目级同名文件会盖过这里的，只对新开的会话生效",
    )
}

/// The prompt that starts a session in `role`: the marker the office reads
/// its post from, then the role's card when the session will not load the
/// agent itself (the desktop app takes no agent), then the task. Without a
/// task it says to ask for one, so a link sent as it is still makes sense.
pub fn prompt(role: Role, task: &str, with_card: bool) -> String {
    prompt_with(role, task, with_card.then(|| card(role)))
}

/// [`prompt`] for Cursor: the card it carries is [`cursor_card`].
pub fn cursor_prompt(role: Role, task: &str) -> String {
    prompt_with(role, task, Some(&cursor_card(role)))
}

/// How a session nobody sits in front of asks: a native question waits for a
/// click on the Mac, and only this marker reaches the page and Telegram. The
/// marker is the same in either language.
fn remote_rule() -> &'static str {
    crate::i18n::t(
        "远程任务：需要我决定时，不要调用原生提问工具；把完整问题和选项写在最后一段，以「问：」开头，然后结束本轮。问题没得到回答前，每次结束时都把同一段「问：」原样放在最后。",
        "Remote task: when you need me to decide something, do not call the native question tool. Write the whole question and its options as the last paragraph, starting with 问： and then end the turn. Until it is answered, end every turn with that same 问： paragraph, word for word.",
    )
}

/// `prompt` as `--submit` sends it. The rule stands before the task, where
/// [`task_of`] still finds the task alone.
fn remote_prompt(prompt: &str) -> String {
    let head = TASK_HEADS
        .iter()
        .filter_map(|h| prompt.find(&format!("\n{h}")));
    let at = head.min().map_or(prompt.len(), |i| i + 1);
    format!("{}{}\n\n{}", &prompt[..at], remote_rule(), &prompt[at..])
}

/// [`cursor_prompt`] for the Agents window, which starts a chat in the
/// repository picked there, not in `dir` (a relay's worktree is never one it
/// lists): the role is told where to work, so a pick of the main checkout or
/// of another repository does not put its edits there. Appended, as the
/// prompt must start with its `[office:…]` marker.
pub fn cursor_app_prompt(role: Role, task: &str, dir: &Path) -> String {
    let dir = dir.display();
    let line = crate::tr!(
        "工作目录：{dir}。不管这个会话开在哪个仓库，都在这个目录里读写和跑命令（先 cd 过去或用绝对路径）；访问不了它就什么都别改，停下来告诉我。",
        "Working directory: {dir}. Whatever repository this chat was opened in, read, write and run commands in this directory (cd there first or use absolute paths); if you cannot reach it, change nothing and stop to tell me."
    );
    format!("{}\n\n{line}", cursor_prompt(role, task))
}

fn prompt_with(role: Role, task: &str, card: Option<&str>) -> String {
    let post = role.post();
    let task = task.trim();
    let task = if task.is_empty() {
        crate::i18n::t(NO_TASKS[0], NO_TASKS[1])
    } else {
        task
    };
    let card = card.map_or_else(String::new, |c| format!("\n{c}\n"));
    let label = crate::i18n::t("角色：", "Role: ");
    format!(
        "[office:{}] {label}{}\n{card}\n{}{task}",
        post.id,
        role.name(),
        task_head()
    )
}

/// The card a relay picks up from: what the selected session came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// Its turn is over and its result unread.
    Done,
    Stuck,
}

/// Who to hand on to, best first: finished work goes to be tested and
/// reviewed; stuck work to its own trade and to the architect. Never the
/// session's own post for done work, which would only redo it.
pub fn next_posts(after: After, own: Option<Role>) -> Vec<Role> {
    let wanted = match after {
        After::Done => vec![Role::Qa, Role::Reviewer],
        After::Stuck => own
            .filter(|r| *r != Role::Pm)
            .into_iter()
            .chain([Role::Architect])
            .collect(),
    };
    let mut out: Vec<Role> = Vec::new();
    for r in wanted {
        if !out.contains(&r) && !(after == After::Done && Some(r) == own) {
            out.push(r);
        }
    }
    out
}

/// How much of the earlier session's task and last reply a relay carries: enough to
/// go on, short of crowding out the role's card.
const RELAY_REPLY_CHARS: usize = 2000;
/// Of that, how much comes from the start; the rest is the end, where a
/// hand-back puts what was not done and the risks.
const RELAY_HEAD_CHARS: usize = 300;

/// `text` within `RELAY_REPLY_CHARS`: its start and its end, saying how much
/// of the middle was left out, so the next post knows it is not all.
fn clip(text: &str) -> String {
    let n = text.chars().count();
    if n <= RELAY_REPLY_CHARS {
        return text.to_owned();
    }
    let tail = RELAY_REPLY_CHARS - RELAY_HEAD_CHARS;
    let head: String = text.chars().take(RELAY_HEAD_CHARS).collect();
    let end: String = text.chars().skip(n - tail).collect();
    let cut = n - RELAY_REPLY_CHARS;
    let mark = crate::tr!("…（中间省略 {} 字）…", "… ({} characters cut) …", cut);
    format!("{head}\n{mark}\n{end}")
}

/// The task a relay hands on: what the earlier session was asked, what it
/// came to (or where it stuck), and where its changes are, so the next
/// post starts from that instead of asking what to do.
pub fn relay_task(
    name: &str,
    after: After,
    task: Option<&str>,
    came_to: Option<&str>,
    stuck: Option<&str>,
    cwd: &Path,
) -> String {
    let mut out = crate::tr!(
        "接着「{}」的活往下做。\n",
        "Pick up where \"{}\" left off.\n",
        name
    );
    if let Some(t) = task.map(str::trim).filter(|t| !t.is_empty()) {
        let t = clip(t);
        out.push_str(&crate::tr!("它的任务：{}\n", "Its task: {}\n", t));
    }
    if let (After::Stuck, Some(why)) = (after, stuck) {
        out.push_str(&crate::tr!("它卡住了：{}\n", "It got stuck: {}\n", why));
    }
    if let Some(c) = came_to.map(str::trim).filter(|c| !c.is_empty()) {
        let c = clip(c);
        let head = match after {
            After::Done => crate::i18n::t("它的结论：", "What it came to: "),
            After::Stuck => crate::i18n::t("它最后说的：", "The last it said: "),
        };
        out.push_str(&format!("{head}{c}\n"));
    }
    out.push_str(&crate::tr!(
        "它的改动在：{}\n先看它改了什么（git status / git diff），再做你这个角色该做的。",
        "Its changes are in: {}\nLook at what it changed first (git status / git diff), then do your role's part.",
        cwd.display()
    ));
    out
}

/// The most a `claude://code/new` prompt may hold: the desktop app cuts
/// one longer to this many UTF-16 units, and a cut brief is worse than none.
const DESKTOP_PROMPT_MAX: usize = 14_336;

/// RFC 3986 percent-encoding of everything but the unreserved characters:
/// a `+` for a space would reach the app as a plus.
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The link that opens the desktop app's new session in `dir` with
/// `prompt` filled in for the user to send.
pub fn desktop_link(dir: &Path, prompt: &str) -> Result<String> {
    let units = prompt.encode_utf16().count();
    anyhow::ensure!(
        units <= DESKTOP_PROMPT_MAX,
        "任务太长（{units} 字符，桌面 app 最多 {DESKTOP_PROMPT_MAX}）：加 --terminal 在终端开"
    );
    Ok(format!(
        "claude://code/new?folder={}&q={}",
        encode(&dir.to_string_lossy()),
        encode(prompt)
    ))
}

/// The main checkout of the repository `dir` is in: a session dispatched
/// from a worktree's figure must not edit that worktree under its owner.
/// `dir` itself when it is in no repository.
pub fn repo_root(dir: &Path) -> PathBuf {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output();
    let common = match out {
        Ok(o) if o.status.success() => PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()),
        _ => return dir.to_path_buf(),
    };
    match common.file_name() {
        Some(n) if n == ".git" => common.parent().map_or(dir.to_path_buf(), Path::to_path_buf),
        // A bare repository has no checkout to send anyone to.
        _ => dir.to_path_buf(),
    }
}

/// What `agent-office dispatch` was asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Dispatch {
    /// `None` is `--plain`: no role card, the task is the whole prompt.
    pub role: Option<Role>,
    pub backend: Backend,
    pub dir: Option<PathBuf>,
    pub task: String,
    pub terminal: bool,
    /// Start the host and return JSON. The window's dispatch leaves this false.
    pub submit: bool,
    /// With `submit`: the same id never starts a second session.
    pub op_id: Option<String>,
}

/// What `--submit` with no task says. The bridge tells a CLI that knows
/// `--plain` by this answer to an empty plain dispatch.
pub(crate) const SUBMIT_NEEDS_TASK: &str = "--submit 要带任务";

/// Only Claude takes a plain task: cursor-agent reads its prompt from the
/// arguments, so a task like `- x`, `--version` or `logout` would run as an
/// option or a subcommand instead.
const PLAIN_CLAUDE_ONLY: &str = "直接对话目前只支持 Claude";

/// The role a receipt and the ledger record.
fn role_wire(role: Option<Role>) -> &'static str {
    role.map_or(PLAIN, |r| r.post().id)
}

fn roster_ids() -> String {
    ROSTER.iter().map(|p| p.id).collect::<Vec<_>>().join("、")
}

const DISPATCH_USAGE: &str = "用法：agent-office dispatch (--role <角色> | --auto | --plain) [--agent claude|dsh|cursor] [--dir <目录>] [--terminal | --submit [--op-id <UUID>]] [任务…]";

/// `dispatch`'s arguments: a role or `--auto` (the PM), and the words left
/// over are the task.
pub fn parse_dispatch(args: &[&str]) -> Result<Dispatch> {
    // After `--`, even a word shaped like one of our flags is task text.
    let options_end = args.iter().position(|a| *a == "--").unwrap_or(args.len());
    let task_tail: Vec<&str> = args[options_end..].iter().skip(1).copied().collect();
    let (backend, args) = take_backend(&args[..options_end])?;
    let (mut role, mut dir, mut terminal, mut submit, mut words) =
        (None, None, false, false, task_tail);
    let mut op_id = None;
    let mut plain = false;
    let one = "--role、--auto 和 --plain 只能选一个";
    let mut it = args.iter();
    while let Some(&a) = it.next() {
        match a {
            "--role" => {
                let id = it.next().context(DISPATCH_USAGE)?;
                let r = Role::of_id(id)
                    .with_context(|| format!("没有 {id} 这个角色，可选：{}", roster_ids()))?;
                anyhow::ensure!(role.is_none() && !plain, one);
                role = Some(r);
            }
            "--auto" => {
                anyhow::ensure!(role.is_none() && !plain, one);
                role = Some(Role::Pm);
            }
            "--plain" => {
                anyhow::ensure!(role.is_none() && !plain, one);
                plain = true;
            }
            "--dir" => dir = Some(PathBuf::from(it.next().context(DISPATCH_USAGE)?)),
            "--terminal" => {
                anyhow::ensure!(!submit, "--submit 和 --terminal 不能一起用");
                terminal = true;
            }
            "--submit" => {
                anyhow::ensure!(!terminal, "--submit 和 --terminal 不能一起用");
                submit = true;
            }
            "--op-id" => {
                let id = it.next().context(DISPATCH_USAGE)?;
                anyhow::ensure!(crate::store::is_uuid(id), "--op-id 不是 UUID：{id}");
                anyhow::ensure!(op_id.is_none(), "--op-id 只能写一次");
                op_id = Some(id.to_ascii_lowercase());
            }
            w => words.push(w),
        }
    }
    anyhow::ensure!(submit || op_id.is_none(), "--op-id 只能和 --submit 一起用");
    // Only the page starts a plain session, and only through `--submit`.
    anyhow::ensure!(submit || !plain, "--plain 只能和 --submit 一起用");
    if !plain {
        role = Some(role.with_context(|| format!("{DISPATCH_USAGE}\n角色：{}", roster_ids()))?);
    }
    let task = words.join(" ");
    // An empty `--submit` would start a host with nothing to do, and the
    // receipt could not say what was started. The prefill path still may.
    // The bridge's plain probe relies on this text: keep it as it is.
    if submit && task.trim().is_empty() {
        anyhow::bail!(SUBMIT_NEEDS_TASK);
    }
    if plain {
        // A plain prompt is sent as typed: one opening with a marker would be
        // read as that role, a PM's included, and held by its gate.
        anyhow::ensure!(
            !task.trim_start().starts_with("[office:"),
            "直接对话的任务不能以 [office: 开头"
        );
        anyhow::ensure!(backend == Backend::Claude, PLAIN_CLAUDE_ONLY);
    }
    Ok(Dispatch {
        role,
        backend,
        dir,
        task,
        terminal,
        submit,
        op_id,
    })
}

/// Why `role` cannot be dispatched yet, if it cannot: the PM hands work to
/// the other roles as agents, which must be installed; a terminal session
/// loads its own role as one.
pub fn not_ready(backend: Backend, role: Role, terminal: bool) -> Option<String> {
    if backend == Backend::Dsh {
        if terminal {
            return Some(
                crate::i18n::t(
                    "DSH 派活通过正在运行的 Host 创建会话，不支持 --terminal；去掉它再试",
                    "DSH dispatch creates a session through a running Host; omit --terminal",
                )
                .into(),
            );
        }
        return host_missing(Backend::Dsh);
    }
    if backend == Backend::Cursor {
        let missing = cursor_ready(
            terminal,
            crate::cursor::app_installed(),
            crate::cursor::bin().is_some(),
            crate::cursor::installed(),
        );
        if let Some(why) = missing {
            return Some(why);
        }
        let states = agents_dir(Backend::Cursor)
            .and_then(|dir| status(&dir, Backend::Cursor))
            .unwrap_or_default();
        return cursor_roles_missing(role, &states);
    }
    let dir = agents_dir(Backend::Claude).ok()?;
    let states = status(&dir, Backend::Claude).ok()?;
    let missing = |r: Role| {
        states
            .iter()
            .any(|(p, s)| p.role == r && *s == State::Missing)
    };
    let needed: Vec<Role> = if role == Role::Pm {
        ROSTER.iter().map(|p| p.role).collect()
    } else if terminal {
        vec![role]
    } else {
        Vec::new()
    };
    needed.into_iter().any(missing).then(|| {
        crate::i18n::t(
            "角色还没装：先运行 agent-office roles install",
            "roles not installed: run agent-office roles install first",
        )
        .to_owned()
    })
}

/// Why a Cursor dispatch as `role` cannot start, given the roles installed
/// for Cursor: the prompt carries any role's card, so only the PM, which
/// hands work to the others as Cursor agents, needs them all. Roles that
/// could not be read count as missing: a PM started without them could
/// only plan.
fn cursor_roles_missing(role: Role, states: &[(&'static Post, State)]) -> Option<String> {
    let all_in = states.len() == ROSTER.len() && states.iter().all(|(_, s)| *s != State::Missing);
    (role == Role::Pm && !all_in).then(|| {
        crate::i18n::t(
            "Cursor 角色还没装：先运行 agent-office roles install --agent cursor",
            "Cursor roles are not installed: run agent-office roles install --agent cursor first",
        )
        .to_owned()
    })
}

/// Why `host` could take no dispatch at all, if it could not: its connector
/// is down, or (Claude, DSH) no office role is installed for it. The picker
/// only offers a host that passes, so `h` never lands on one that would only
/// answer with an error once a role is picked.
pub fn host_missing(host: Backend) -> Option<String> {
    match host {
        Backend::Dsh => {
            if !crate::dsh::installed() {
                return Some(crate::i18n::t(
                    "DSH 事件插件还没接好：先运行 agent-office connect dsh，再重启 DSH",
                    "DSH events are not connected: run agent-office connect dsh and restart DSH",
                ).into());
            }
            (!crate::dsh_roles::installed()).then(|| {
                crate::i18n::t(
                    "DSH 角色还没装好：先运行 agent-office roles install --agent dsh，再重启 DSH",
                    "DSH roles are not installed: run agent-office roles install --agent dsh and restart DSH",
                ).into()
            })
        }
        Backend::Cursor => cursor_missing(
            crate::cursor::app_installed(),
            crate::cursor::bin().is_some(),
            crate::cursor::installed(),
        ),
        Backend::Claude => {
            let installed = agents_dir(Backend::Claude)
                .and_then(|dir| status(&dir, Backend::Claude))
                .is_ok_and(|rows| {
                    rows.iter()
                        .any(|(_, s)| !matches!(s, State::Missing | State::Foreign))
                });
            (!installed).then(|| {
                crate::i18n::t(
                    "Claude 角色还没装：先运行 agent-office roles install",
                    "Claude roles are not installed: run agent-office roles install",
                )
                .into()
            })
        }
    }
}

/// [`host_missing`] for Cursor, given whether its app, its CLI and the
/// office's hooks are there. A dispatch opens only the app's Agents window,
/// so the CLI alone does not make Cursor ready: offering it would end every
/// `p` in an error, or in the CLI the user did not ask for.
pub(crate) fn cursor_missing(app: bool, cli: bool, hooks: bool) -> Option<String> {
    if !app {
        return Some(
            if cli {
                crate::i18n::t(
                    "找不到 Cursor app：派活只开 Cursor app 的 Agents 窗口，只有 cursor-agent CLI 不够，先装好 Cursor app",
                    "the Cursor app is not installed: a dispatch opens only its Agents window, and the cursor-agent CLI alone is not enough; install the Cursor app first",
                )
            } else {
                crate::i18n::t(
                    "找不到 Cursor app：先装好 Cursor app",
                    "the Cursor app is not installed: install it first",
                )
            }
            .into(),
        );
    }
    cursor_hooks_missing(hooks)
}

/// What a Cursor dispatch is missing, by how it runs: `--terminal` execs
/// cursor-agent here and never opens the app, so only the CLI and hooks
/// count; every other dispatch opens only the app ([`cursor_missing`]).
pub(crate) fn cursor_ready(terminal: bool, app: bool, cli: bool, hooks: bool) -> Option<String> {
    if terminal {
        cursor_terminal_missing(app, cli, hooks)
    } else {
        cursor_missing(app, cli, hooks)
    }
}

/// [`cursor_ready`] for `--terminal`. Dropping `--terminal` is offered
/// only when the app is there to take the dispatch instead.
fn cursor_terminal_missing(app: bool, cli: bool, hooks: bool) -> Option<String> {
    if !cli {
        return Some(
            if app {
                crate::i18n::t(
                    "找不到 cursor-agent 命令：先装好 Cursor CLI，或去掉 --terminal 改开 Cursor app",
                    "cursor-agent not found: install the Cursor CLI, or drop --terminal to open the Cursor app",
                )
            } else {
                crate::i18n::t(
                    "找不到 cursor-agent 命令：先装好 Cursor CLI",
                    "cursor-agent not found: install the Cursor CLI first",
                )
            }
            .into(),
        );
    }
    cursor_hooks_missing(hooks)
}

fn cursor_hooks_missing(hooks: bool) -> Option<String> {
    (!hooks).then(|| {
        crate::i18n::t(
            "Cursor hooks 还没接好：先运行 agent-office connect cursor",
            "Cursor hooks are not connected: run agent-office connect cursor",
        )
        .into()
    })
}

/// The host a dispatch goes to: `AGENT_OFFICE_DISPATCH_HOST` when it names
/// one that can take it (by `ready`), else the host `following` names.
pub fn dispatch_host(following: Backend, ready: impl Fn(Backend) -> bool) -> Backend {
    let var = host_var();
    host_with(following, var.as_deref(), ready)
}

fn host_with(following: Backend, var: Option<&str>, ready: impl Fn(Backend) -> bool) -> Backend {
    match var.and_then(parse_host) {
        // A host asked for but not ready falls back to the worker's own,
        // rather than failing every `p` on a machine that never set it up.
        Some(host) if ready(host) => host,
        _ => following,
    }
}

/// `AGENT_OFFICE_DISPATCH_HOST` from the environment, else the env file: the
/// same order every other setting reads.
fn host_var() -> Option<String> {
    std::env::var("AGENT_OFFICE_DISPATCH_HOST")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            let file = std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(crate::tasks::client::ENV_FILE))
                .and_then(|p| std::fs::read_to_string(p).ok())?;
            crate::tasks::client::env_file_var(&file, "AGENT_OFFICE_DISPATCH_HOST")
        })
}

/// The repository a session opened in, as the panel and the note name it.
fn repo_name(dir: &Path) -> String {
    let name = dir.file_name().map_or_else(
        || dir.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    crate::text::truncate_cells(&name, 16)
}

/// A session id's first block: enough to tell two blank sessions apart in a
/// list, short enough for a footer note.
fn short_id(id: &str) -> &str {
    let id = id.strip_prefix("session-").unwrap_or(id);
    id.split('-').next().unwrap_or(id)
}

/// The arguments that start `claude` as `role` on `task`; the agent file
/// brings the brief, so the prompt carries only the marker and the task.
pub fn terminal_args(role: Role, task: &str) -> Vec<String> {
    vec![
        "--agent".into(),
        role.agent_name(),
        "-n".into(),
        session_name(role, task),
        prompt(role, task, false),
    ]
}

/// The `-n` name `terminal_args` already uses, shared with `--submit`.
fn session_name(role: Role, task: &str) -> String {
    let post = role.post();
    format!(
        "{}·{}",
        post.glyph,
        crate::text::truncate_cells(task.trim(), 24)
    )
}

/// Where `claude` is: on PATH, else where its installers put it, else the
/// newest Claude Code extension binary. A shell alias or function of the
/// same name is not seen from here.
pub(crate) fn claude_bin() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let known = [".claude/local/claude", ".local/bin/claude"]
        .into_iter()
        .filter_map(|rel| home.as_ref().map(|h| h.join(rel)))
        .chain(["/opt/homebrew/bin/claude", "/usr/local/bin/claude"].map(PathBuf::from))
        .collect::<Vec<_>>();
    let extensions = home
        .as_ref()
        .map(|h| vec![h.join(".vscode/extensions"), h.join(".cursor/extensions")])
        .unwrap_or_default();
    claude_bin_in(std::env::var_os("PATH").as_deref(), &known, &extensions)
}

fn claude_bin_in(
    path: Option<&std::ffi::OsStr>,
    known: &[PathBuf],
    extensions: &[PathBuf],
) -> Option<PathBuf> {
    let on_path = path
        .into_iter()
        .flat_map(std::env::split_paths)
        // A relative entry (`.`) would run a `claude` from whatever
        // directory the dispatch cd's into: the repository's, not ours.
        .filter(|d| d.is_absolute())
        .map(|d| d.join("claude"));
    on_path
        .chain(known.iter().cloned())
        .find(|p| p.is_file())
        .or_else(|| newest_extension_claude(extensions))
}

/// `anthropic.claude-code-*` directories, newest version first. `1.10` is
/// newer than `1.9`; a lexical sort would pick the older one.
fn newest_extension_claude(extensions: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(String, PathBuf)> = None;
    for root in extensions {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.starts_with("anthropic.claude-code-") {
                continue;
            }
            let bin = entry
                .path()
                .join("resources")
                .join("native-binary")
                .join("claude");
            if !bin.is_file() {
                continue;
            }
            let newer = best
                .as_ref()
                .is_none_or(|(prev, _)| cmp_ext_version(&name, prev).is_gt());
            if newer {
                best = Some((name, bin));
            }
        }
    }
    best.map(|(_, bin)| bin)
}

fn version_suffix(s: &str) -> &str {
    s.strip_prefix("anthropic.claude-code-").unwrap_or(s)
}

fn cmp_ext_version(a: &str, b: &str) -> std::cmp::Ordering {
    cmp_version(version_suffix(a), version_suffix(b))
}

fn cmp_version(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |s: &str| {
        s.split(|c: char| c == '.' || c == '-' || c == '_')
            .filter(|p| !p.is_empty())
            .map(|p| match p.parse::<u64>() {
                Ok(n) => (0u8, n, String::new()),
                Err(_) => (1u8, 0u64, p.to_owned()),
            })
            .collect::<Vec<_>>()
    };
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        match (pa.get(i), pb.get(i)) {
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x != y => return x.cmp(y),
            _ => {}
        }
    }
    std::cmp::Ordering::Equal
}

/// The office is not listening, so a `--submit` could not be reported.
const OFFICE_DOWN: &str = "agent-office 没在运行，派不了：先开着它，进度才能送出来";

fn listening(socket: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::net::UnixStream::connect(socket).is_ok();
    #[cfg(not(unix))]
    {
        let _ = socket;
        false
    }
}

/// Whether the window is running. A remote message needs it: nothing else
/// would report what comes of one.
pub(crate) fn office_up() -> bool {
    listening(&crate::hook::socket_path())
}

/// `--bg` session id: 16 bytes from `/dev/urandom`, version 4, RFC 4122 variant.
pub(crate) fn uuid_v4() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut file = std::fs::File::open("/dev/urandom")?;
    std::io::Read::read_exact(&mut file, &mut bytes)?;
    Ok(format_uuid_v4(bytes))
}

pub(crate) fn format_uuid_v4(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

#[cfg(test)]
fn is_uuid_v4(id: &str) -> bool {
    let b = id.as_bytes();
    if b.len() != 36 {
        return false;
    }
    let hyphens = [8usize, 13, 18, 23];
    b.iter().enumerate().all(|(i, c)| {
        hyphens.contains(&i) && *c == b'-' || !hyphens.contains(&i) && c.is_ascii_hexdigit()
    }) && b[14] == b'4'
        && matches!(b[19], b'8' | b'9' | b'a' | b'b')
}

fn host_wire(backend: Backend) -> &'static str {
    match backend {
        Backend::Claude => "claude",
        Backend::Dsh => "dsh",
        Backend::Cursor => "cursor",
    }
}

fn receipt_json(
    ok: bool,
    host: &str,
    role: &str,
    dir: &str,
    session_id: Option<String>,
    error: Option<String>,
) -> serde_json::Value {
    if ok {
        serde_json::json!({
            "ok": true,
            "host": host,
            "role": role,
            "dir": dir,
            "session_id": session_id.unwrap_or_default(),
            "text": "已开工",
        })
    } else {
        serde_json::json!({
            "ok": false,
            "host": host,
            "role": role,
            "dir": dir,
            "error": error.unwrap_or_default(),
        })
    }
}

/// Arguments for `claude --bg`. The agent file brings the card, so the prompt
/// is the marker and the task. No desktop link, no `--bare`, no `--print`.
/// No `--session-id` either: `--bg` picks the id itself and ignores one given.
/// A plain one (`role` `None`) gets neither agent nor marker: its prompt is
/// the task as typed.
pub(crate) fn claude_submit_args(role: Option<Role>, task: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["--bg".into()];
    if let Some(role) = role {
        args.extend(["--agent".into(), role.agent_name()]);
    }
    args.extend([
        "-n".into(),
        role.map_or_else(
            || crate::text::truncate_cells(task.trim(), 24),
            |r| session_name(r, task),
        ),
        "--permission-mode".into(),
        "bypassPermissions".into(),
        // It takes several values, so it needs the `=`, and the prompt the
        // `--`. A wake keeps it.
        "--disallowedTools=AskUserQuestion".into(),
        "--".into(),
        role.map_or_else(
            || task.to_owned(),
            |r| remote_prompt(&prompt(r, task, false)),
        ),
    ]);
    args
}

/// A background session started while the CLI is signed out sits blocked on
/// "Login expired" forever, and nobody is at the Mac to see it. Refuse first.
pub(crate) fn claude_signed_in(bin: &Path) -> Result<(), String> {
    let out = crate::claude_cli::run(bin, &["auth", "status"], None, SIGN_IN_RUN)
        .map_err(|e| format!("查不到 Claude CLI 有没有登录：{e}"))?;
    // Only a clear "no" refuses: an older CLI without `auth status`, or one
    // that answers in another shape, is let through as before.
    let status: serde_json::Value = serde_json::from_str(&out.stdout).unwrap_or_default();
    if status["loggedIn"].as_bool() != Some(false) {
        Ok(())
    } else {
        Err(format!(
            "Claude CLI 没登录，后台会话会卡在登录上：在 Mac 的终端里运行 {} auth login 登录一次",
            bin.display()
        ))
    }
}

const SIGN_IN_RUN: std::time::Duration = std::time::Duration::from_secs(10);
const START_RUN: std::time::Duration = std::time::Duration::from_secs(30);
const LIST_RUN: std::time::Duration = std::time::Duration::from_secs(5);

/// Why a dispatch did not end in a receipt for a running session.
#[derive(Debug)]
struct StartError {
    code: Code,
    error: String,
    /// Proven by where it failed, not by how: nothing was started.
    unsent: bool,
}

impl StartError {
    /// Something may be running, so dispatching again could start a second.
    fn unknown(error: impl Into<String>) -> Self {
        Self {
            code: Code::Unknown,
            error: error.into(),
            unsent: false,
        }
    }
}

/// Before anything was started.
impl From<String> for StartError {
    fn from(error: String) -> Self {
        Self {
            code: Code::HostDown,
            error,
            unsent: true,
        }
    }
}

/// The CLI refuses a directory nobody accepted the trust prompt in, before it
/// starts anything. Matched on its English text: a reworded message falls
/// back to the generic failure.
fn untrusted(stdout: &str, stderr: &str) -> bool {
    [stdout, stderr]
        .iter()
        .any(|s| s.contains("Workspace not trusted"))
}

/// Nothing ran, so the page can say "not dispatched" instead of sending the
/// owner to look for a session that never started; and the fix only works at
/// the Mac.
fn untrusted_error(dir: &Path) -> StartError {
    StartError {
        code: Code::HostDown,
        error: format!(
            "没有派出去：Claude 还没信任这个目录。在 Mac 终端里进 {} 运行一次 claude，接受信任提示后再派",
            dir.display()
        ),
        unsent: true,
    }
}

/// Run `claude <args>` in `dir` as a background session and return its full
/// session id.
fn start_bg(bin: &Path, dir: &Path, args: &[String]) -> Result<String, StartError> {
    use crate::claude_cli::{RunError, bg_session_id, bg_short_id, run};
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (stdout, stderr, status) = match run(bin, &args, Some(dir), START_RUN) {
        Ok(out) => (out.stdout, out.stderr, Some(out.status)),
        Err(e @ RunError::Spawn(_)) => return Err(e.to_string().into()),
        Err(RunError::TimedOut { stdout, stderr }) => (stdout, stderr, None),
        Err(e) => return Err(StartError::unknown(e.to_string())),
    };
    let short = match (bg_short_id(&stdout), status) {
        (Some(short), Some(status)) if status.success() => short,
        (Some(short), None) => short,
        (None, None) => {
            return Err(StartError::unknown(
                "claude 超时没有返回，不确定会话有没有开工。别重派：在 Mac 上用 claude agents 看看",
            ));
        }
        (None, Some(_)) if untrusted(&stdout, &stderr) => return Err(untrusted_error(dir)),
        (_, Some(status)) => {
            let err = last_line(&stderr);
            let code = status
                .code()
                .map_or_else(|| "未知".to_owned(), |c| c.to_string());
            return Err(StartError {
                code: Code::WakeFailed,
                error: if err.is_empty() {
                    format!("claude 以退出码 {code} 结束，没有给出会话 id")
                } else {
                    err
                },
                unsent: false,
            });
        }
    };
    // The list can lag the launch by a moment.
    let start = std::time::Instant::now();
    for _ in 0..10 {
        let list = run(bin, &["agents", "--json", "--all"], Some(dir), LIST_RUN);
        if let Some(id) = list.ok().and_then(|l| bg_session_id(&l.stdout, &short)) {
            return Ok(id);
        }
        if start.elapsed() > START_RUN {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    // The session is running; a retry would start a second one.
    Err(StartError::unknown(format!(
        "后台会话 {short} 已经开工，但查不到它的完整会话 id，办公室跟不上它的进度。别重派：在 Mac 上用 claude attach {short} 看它"
    )))
}

fn cursor_submit_plan(role: Role, task: &str) -> Result<(String, Vec<String>), String> {
    let id = uuid_v4().map_err(|e| format!("生成会话 id 失败：{e}"))?;
    let prompt = remote_prompt(&cursor_prompt(role, task));
    Ok((id.clone(), crate::cursor::submit_args(&id, &prompt)))
}

fn dsh_request_id(role: Role) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{}-{stamp}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        role.post().id,
    )
}

pub(crate) fn last_line(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    crate::text::truncate_cells(line, 200)
}

/// What a dispatch needs before it may start anything.
fn can_submit(backend: Backend) -> Result<Option<PathBuf>, String> {
    match backend {
        Backend::Claude => {
            let bin =
                claude_bin().ok_or_else(|| "找不到 claude 命令：装好 Claude Code".to_owned())?;
            if !crate::hook::installed() {
                return Err(
                    "Claude hooks 还没接上，办公室看不到这次会话：先运行 agent-office connect"
                        .into(),
                );
            }
            claude_signed_in(&bin)?;
            Ok(Some(bin))
        }
        Backend::Cursor => {
            let bin = crate::cursor::bin().ok_or_else(|| {
                crate::i18n::t(
                    "找不到 cursor-agent 命令：先装好 Cursor CLI",
                    "cursor-agent not found: install the Cursor CLI first",
                )
                .to_owned()
            })?;
            // `cursor::installed` is what `connect cursor` leaves behind. Without
            // it the office never sees the session, so a receipt would say the
            // work started while nothing can report progress.
            if !crate::cursor::installed() {
                return Err(
                    "Cursor 事件没接上，进度送不出来：先运行 agent-office connect cursor".into(),
                );
            }
            Ok(Some(bin))
        }
        // `dsh::installed` is the plugin `connect dsh` mounts. A missing Host
        // still goes through the bridge; this only stops a session the office
        // could not see.
        Backend::Dsh if !crate::dsh::installed() => {
            Err("DSH 事件插件没接好，进度送不出来：先运行 agent-office connect dsh".into())
        }
        Backend::Dsh => Ok(None),
    }
}

fn open_private_log(path: &Path) -> Result<std::fs::File, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Err(format!("没有 {} 这个目录", parent.display()));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts
        .open(path)
        .map_err(|e| format!("写 {} 失败：{e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("改 {} 权限失败：{e}", path.display()))?;
    }
    Ok(file)
}

pub(crate) fn wait_up_to(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= limit {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn submit_cursor(
    bin: &Path,
    role: Role,
    dir: &Path,
    task: &str,
    begun: Option<&mut Begun>,
) -> Result<String, StartError> {
    let (id, args) = cursor_submit_plan(role, task)?;
    let log_path = crate::store::cursor_log_path(&id);
    let log = open_private_log(&log_path)?;
    let err_log = log.try_clone().map_err(|e| format!("打开日志失败：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new(bin)
            .args(&args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(log))
            .stderr(std::process::Stdio::from(err_log))
            .process_group(0)
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", bin.display()))?;
        if let Some(begun) = begun {
            crate::control::record_cursor(&mut child, &id, 0, begun)
                .map_err(StartError::unknown)?;
        }
        // Still running after the startup window is success: the process got
        // past launch. A clean exit is too, because it did not fail. A
        // non-zero exit is the log's last line. The child is left running;
        // dropping it does not kill the new process group.
        match wait_up_to(&mut child, std::time::Duration::from_secs(10))
            .map_err(|e| StartError::unknown(format!("等待 cursor-agent 失败：{e}")))?
        {
            None => Ok(id),
            Some(status) if status.success() => Ok(id),
            Some(_) => {
                let err = last_line(&std::fs::read_to_string(&log_path).unwrap_or_default());
                Err(StartError {
                    code: Code::WakeFailed,
                    error: if err.is_empty() {
                        "cursor-agent 启动失败".into()
                    } else {
                        err
                    },
                    unsent: false,
                })
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (bin, args, log, err_log, dir, begun);
        Err("cursor --submit 只支持 macOS / Linux".to_owned().into())
    }
}

fn submit_dsh(role: Role, dir: &Path, task: &str) -> Result<String, StartError> {
    crate::dsh_bridge::dispatch(
        crate::dsh_bridge::DispatchRequest {
            id: dsh_request_id(role),
            role: role.post().id.into(),
            cwd: dir.to_path_buf(),
            prompt: remote_prompt(&prompt(role, task, false)),
            submit: true,
        },
        std::time::Duration::from_secs(10),
    )
    .map(|r| r.session_id)
    // It does not say which of its failures come before a Host took it.
    .map_err(|e| StartError::unknown(e.to_string()))
}

/// Start the session and put it on the ledger. Once it runs, every failure
/// has its id with it: without one, nobody could look at it or stop it.
fn submit(
    backend: Backend,
    role: Option<Role>,
    dir: &Path,
    task: &str,
    bin: Option<&Path>,
    begun: Option<&mut Begun>,
) -> Result<crate::store::LedgerRow, (StartError, Option<String>)> {
    let started = match (backend, bin, role) {
        (Backend::Claude, Some(bin), _) => start_bg(bin, dir, &claude_submit_args(role, task)),
        (Backend::Cursor, Some(bin), Some(role)) => submit_cursor(bin, role, dir, task, begun),
        (_, _, Some(role)) => submit_dsh(role, dir, task),
        // `parse_dispatch` already refuses this; nothing is started.
        (_, _, None) => Err(StartError::from(PLAIN_CLAUDE_ONLY.to_owned())),
    };
    let id = started.map_err(|e| (e, None))?;
    let (host, role) = (host_wire(backend), role_wire(role));
    let row = crate::store::LedgerRow::new(&id, host, role, &dir.display().to_string(), task);
    crate::store::Store::from_env()
        .append_ledger(row)
        .map_err(|e| {
            let error = format!("会话 {id} 已经开工，但写派活台账失败：{e}。不要重派");
            (StartError::unknown(error), Some(id))
        })
}

fn dispatch_submit(
    backend: Backend,
    role: Option<Role>,
    dir: &Path,
    task: &str,
    op_id: Option<&str>,
) -> Result<String> {
    use crate::store::{OpKind, OpStart, Store};
    let (host, role_id) = (host_wire(backend), role_wire(role));
    let dir_text = dir.display().to_string();
    let receipt = |done: Result<crate::store::LedgerRow, (StartError, Option<String>)>| match done {
        Ok(row) => {
            let mut line = receipt_json(true, host, role_id, &dir_text, Some(row.session_id), None);
            line["task"] = row.task_ref.into();
            if let Some(op_id) = op_id {
                line["op"] = "dispatch".into();
                line["op_id"] = op_id.into();
                line["replayed"] = false.into();
            }
            line
        }
        Err((e, session_id)) => {
            let mut line = submit_failure(host, role_id, &dir_text, e, op_id);
            if let Some(id) = session_id {
                line["session_id"] = id.into();
            }
            line
        }
    };
    let print = |line: serde_json::Value| {
        if line["ok"] == true {
            Ok(line.to_string())
        } else {
            Err(anyhow::Error::msg(line.to_string()))
        }
    };
    let refuse = |code, error: String| {
        let unsent = StartError {
            code,
            error,
            unsent: true,
        };
        print(receipt(Err((unsent, None))))
    };
    let ready = || {
        if !office_up() {
            return Err((Code::OfficeDown, OFFICE_DOWN.to_owned()));
        }
        folder_ready(dir).map_err(|e| (Code::BadRequest, e.to_string()))?;
        // Before the host starts: nothing would track the session it starts.
        Store::open().map_err(|e| (Code::Locked, format!("准备派活台账失败：{e}")))?;
        can_submit(backend).map_err(|e| (Code::HostDown, e))
    };
    let Some(op_id) = op_id else {
        return match ready() {
            Ok(bin) => print(receipt(submit(
                backend,
                role,
                dir,
                task,
                bin.as_deref(),
                None,
            ))),
            Err((code, error)) => refuse(code, error),
        };
    };
    let unclaimed = |error| {
        print(unclaimed(
            host,
            role_id,
            &dir_text,
            Code::Locked,
            error,
            Some(op_id),
        ))
    };
    let store = match Store::open() {
        Ok(store) => store,
        Err(e) => return unclaimed(format!("准备派活台账失败：{e}")),
    };
    let fp = crate::store::fingerprint(OpKind::Dispatch, host, role_id, &dir_text, "", task);
    // Asked first: a retry hears what became of it even while the office is
    // down, and never that nothing was started.
    let claimed = match store.start_op(op_id, OpKind::Dispatch, &fp) {
        Ok(OpStart::New(claimed)) => claimed,
        Ok(OpStart::Replayed(said) | OpStart::Queued(said)) => return print(said),
        Ok(other) => {
            let (code, error) = crate::control::not_started(&other);
            let error = StartError {
                code,
                error: error.into(),
                unsent: false,
            };
            return print(receipt(Err((error, None))));
        }
        Err(e) => return unclaimed(format!("拿不到操作锁，这次没有派：{e}")),
    };
    let bin = match ready() {
        Ok(bin) => bin,
        Err((code, error)) => return refuse(code, error),
    };
    let mut begun = match claimed.begin(None, None) {
        Ok(begun) => begun,
        Err(e) => {
            let error = format!("没有派，但操作日志写失败，这个操作 id 不能再用：{e}");
            return print(receipt(Err((StartError::unknown(error), None))));
        }
    };
    let done = submit(backend, role, dir, task, bin.as_deref(), Some(&mut begun));
    let line = receipt(done);
    match begun.end(line["session_id"].as_str(), Vec::new(), &line) {
        Ok(()) => print(line),
        Err(e) => {
            let id = line["session_id"].as_str();
            let error = format!(
                "{}，但结果没能记下来：{e}。不要重派",
                id.map_or_else(
                    || "派活已执行".to_owned(),
                    |id| format!("会话 {id} 已经开工")
                )
            );
            let id = id.map(str::to_owned);
            print(receipt(Err((StartError::unknown(error), id))))
        }
    }
}

/// A failed dispatch. Only a caller that gave an id is told how to go on:
/// the others get what they always got.
fn submit_failure(
    host: &str,
    role: &str,
    dir: &str,
    e: StartError,
    op_id: Option<&str>,
) -> serde_json::Value {
    let mut line = receipt_json(false, host, role, dir, None, Some(e.error));
    if let Some(op_id) = op_id {
        line["op"] = "dispatch".into();
        line["op_id"] = op_id.into();
        line["code"] = serde_json::json!(e.code);
        let retry = match e.code.retry() {
            _ if e.unsent => crate::control::Retry::NewOp,
            crate::control::Retry::NewOp => crate::control::Retry::Check,
            retry => retry,
        };
        line["retry"] = serde_json::json!(retry);
    }
    line
}

/// The same, before the id was claimed. This try started nothing, but it may
/// be the retry of one that did, and only a look that finds nothing under the
/// id rules that out.
fn unclaimed(
    host: &str,
    role: &str,
    dir: &str,
    code: Code,
    error: String,
    op_id: Option<&str>,
) -> serde_json::Value {
    let e = StartError {
        code,
        error,
        unsent: true,
    };
    let mut line = submit_failure(host, role, dir, e, op_id);
    let store = crate::store::Store::from_env();
    if crate::control::sent_before(&store, op_id) != Some(false) {
        line["retry"] = serde_json::json!(crate::control::Retry::Check);
    }
    line
}

/// Start a session as `role` on `task` in `dir`: in the selected host. DSH
/// creates through its running Host; Claude opens its desktop app or terminal.
/// `submit` starts the host in place and returns one JSON line; the window
/// passes false and keeps the prefill.
pub fn dispatch(
    backend: Backend,
    role: Role,
    dir: &Path,
    task: &str,
    terminal: bool,
    submit: bool,
) -> Result<String> {
    if submit {
        return dispatch_submit(backend, Some(role), dir, task, None);
    }
    folder_ready(dir)?;
    if let Some(why) = not_ready(backend, role, terminal) {
        anyhow::bail!(why);
    }
    if backend == Backend::Dsh {
        let id = dsh_request_id(role);
        // A task is submitted; an empty one stays a blank session to fill in.
        // The window's `submit` parameter is already false here.
        let send = !task.trim().is_empty();
        let result = crate::dsh_bridge::dispatch(
            crate::dsh_bridge::DispatchRequest {
                id,
                role: role.post().id.into(),
                cwd: dir.to_path_buf(),
                prompt: prompt(role, task, false),
                submit: send,
            },
            std::time::Duration::from_secs(10),
        )?;
        // The session is created behind the Harness window: without raising
        // it, a relay you cannot see is a relay you cannot check.
        crate::dsh::focus_app();
        // Where it went, in the terms a user can act on: the repository's
        // name picks the workspace in DSH, and the id's first block is what a
        // list of blank sessions can be told apart by.
        let (repo, id) = (repo_name(dir), short_id(&result.session_id));
        return Ok(if send {
            crate::tr!(
                "已在 DeepSeek Harness 创建并提交「{}」（{repo} · {id}）",
                "created and submitted a {} relay in DeepSeek Harness ({repo} · {id})",
                role.name(),
            )
            .to_owned()
        } else {
            crate::tr!(
                "已在 DeepSeek Harness 建好「{}」空白会话（{repo} · {id}）",
                "created a blank {} session in DeepSeek Harness ({repo} · {id})",
                role.name(),
            )
            .to_owned()
        });
    }
    if backend == Backend::Cursor {
        // cursor-agent starts no session as a named agent, so the prompt
        // brings the role's card; a fresh one asks for its task (NO_TASKS).
        if terminal {
            let prompt = cursor_prompt(role, task);
            let bin = crate::cursor::bin().context(crate::i18n::t(
                "找不到 cursor-agent 命令：先装好 Cursor CLI",
                "cursor-agent not found: install the Cursor CLI first",
            ))?;
            return exec_in(dir, &bin, &[prompt]);
        }
        // The Agents window lists repositories by their main checkout.
        let pick = repo_name(&repo_root(dir));
        let link =
            cursor_app_link(&cursor_app_prompt(role, task, dir)).map_err(anyhow::Error::msg)?;
        crate::cursor::open_in_app(&link)
            .map_err(|e| anyhow::anyhow!(cursor_app_failed(&e.to_string())))?;
        let then = if task.trim().is_empty() {
            crate::i18n::t("写好任务再发送", "add the task and send")
        } else {
            crate::i18n::t("任务已经写好，发送即可", "the task is written, just send")
        };
        return Ok(crate::tr!(
            "已在 Cursor Agents 窗口预填「{}」会话：点 Create Chat，仓库选 {pick}，{then}",
            "prefilled a {} chat in Cursor's Agents window: click Create Chat, pick {pick} as the repository, {then}",
            role.name(),
        ));
    }
    if terminal {
        let bin = claude_bin().context("找不到 claude 命令：装好 Claude Code 或去掉 --terminal")?;
        return exec_in(dir, &bin, &terminal_args(role, task));
    }
    let link = desktop_link(dir, &prompt(role, task, true))?;
    crate::jump::open_url_checked(&link).map_err(anyhow::Error::msg)?;
    Ok(format!(
        "已在 Claude 打开新会话（{}，{}），确认后发送",
        role.post().zh,
        dir.display()
    ))
}

/// The link a Cursor dispatch (not `--terminal`) sends to the app's Agents
/// window, or why it cannot go there. The app is the only place it goes
/// ([`not_ready`] has already checked it is installed): asked for the app,
/// the user must not get a `cursor-agent` CLI instead, so a prompt the app
/// cannot take fails with the reason and what to do.
fn cursor_app_link(prompt: &str) -> Result<String, String> {
    crate::cursor::app_link(prompt).map_err(|why| {
        crate::tr!(
            "{why}，没法放进 Cursor app：缩短任务或去掉这些内容再派",
            "{why}, so it cannot go to the Cursor app: shorten the task or drop that content and dispatch again"
        )
    })
}

/// Why the Agents window did not take a dispatch, with the way out: the
/// reason already says what to fix (the permission, the window), so this
/// only adds the retry.
fn cursor_app_failed(why: &str) -> String {
    crate::tr!(
        "没在 Cursor app 里开成：{why}。处理好再派",
        "could not open it in the Cursor app: {why}. Fix that and dispatch again"
    )
}

/// Replace this process with `bin args…` in `dir`: `--terminal` starts the
/// session in the terminal it was typed in.
fn exec_in(dir: &Path, bin: &Path, args: &[String]) -> Result<String> {
    std::env::set_current_dir(dir).with_context(|| format!("进不了 {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(bin).args(args).exec();
        Err(err).with_context(|| format!("启动 {} 失败", bin.display()))
    }
    #[cfg(not(unix))]
    anyhow::bail!("--terminal 只支持 macOS / Linux");
}

/// Kept apart from `dispatch` so a test can check it without the link ever
/// being opened. A relay's folder can be a worktree removed since; another
/// folder would put the work in the wrong repository, so none is guessed.
fn folder_ready(dir: &Path) -> Result<()> {
    anyhow::ensure!(
        dir.is_dir(),
        crate::tr!(
            "目录 {} 已经不在了（worktree 删了？），没有派",
            "folder {} is gone (worktree removed?); nothing dispatched",
            dir.display()
        )
    );
    Ok(())
}

/// `agent-office dispatch`.
fn resolve_dir(dir: Option<&Path>) -> Result<PathBuf, String> {
    match dir {
        Some(p) => p
            .canonicalize()
            .map_err(|_| format!("没有 {} 这个目录", p.display())),
        None => {
            let cwd = std::env::current_dir().map_err(|e| format!("读不到当前目录：{e}"))?;
            Ok(repo_root(&cwd))
        }
    }
}

/// Print one JSON receipt and stop. `exit` skips destructors, so stdout is
/// flushed first: a pipe is what Hermes reads, and a lost line is a lost receipt.
fn exit_submit(line: String) -> ! {
    println!("{line}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    std::process::exit(1);
}

pub fn dispatch_cli(args: &[&str]) -> Result<()> {
    let d = match parse_dispatch(args) {
        Ok(d) => d,
        Err(error) => {
            // Whoever gave an id waits for an answer on stdout, and takes
            // none to mean that it may have started.
            let options = || args.iter().take_while(|a| **a != "--");
            if options().any(|a| *a == "--op-id") {
                let e = StartError {
                    code: Code::BadRequest,
                    error: error.to_string(),
                    unsent: false,
                };
                let mut line = submit_failure("", "", "", e, Some(""));
                line["op_id"] = serde_json::json!(crate::control::named_op_id(args));
                println!("{line}");
            }
            return Err(error);
        }
    };
    if d.submit {
        let label = d
            .dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let dir = match resolve_dir(d.dir.as_deref()) {
            Ok(dir) => dir,
            Err(error) => {
                let (host, role) = (host_wire(d.backend), role_wire(d.role));
                let op_id = d.op_id.as_deref();
                let line = unclaimed(host, role, &label, Code::BadRequest, error, op_id);
                exit_submit(line.to_string())
            }
        };
        return match dispatch_submit(d.backend, d.role, &dir, &d.task, d.op_id.as_deref()) {
            Ok(line) => {
                println!("{line}");
                Ok(())
            }
            // The error is already the JSON receipt. Returning it would also
            // print it on stderr, and Hermes would not have a clean stdout.
            Err(e) => exit_submit(e.to_string()),
        };
    }
    // A directory named is taken as it is, a worktree included; run from
    // inside a worktree, the session goes to its repository instead.
    let role = d.role.context("--plain 只能和 --submit 一起用")?;
    let dir = match d.dir {
        Some(p) => p
            .canonicalize()
            .with_context(|| format!("没有 {} 这个目录", p.display()))?,
        None => repo_root(&std::env::current_dir()?),
    };
    println!(
        "{}",
        dispatch(d.backend, role, &dir, &d.task, d.terminal, false)?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agent-office-roles-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Claude Code calls an agent by its frontmatter name, and both the
    /// office's detection and a PM's `subagent_type` use `office-<id>`: a
    /// template named otherwise would install a role nobody can reach or
    /// recognise.
    use crate::i18n::{Lang, with};

    const LANGS: [Lang; 2] = [Lang::Zh, Lang::En];

    #[test]
    fn every_template_is_named_office_its_id_and_installs_with_our_mark() {
        for lang in LANGS {
            with(lang, || {
                for post in ROSTER {
                    let t = post.template();
                    let name = format!("\nname: office-{}\n", post.id);
                    assert!(t.starts_with("---\n"), "{} {lang:?}", post.id);
                    assert!(t.contains(&name), "{} {lang:?}", post.id);
                    assert!(t.contains("\ndescription: "), "{} {lang:?}", post.id);
                    assert_eq!(
                        state_of(
                            post,
                            Backend::Claude,
                            Some(&rendered(post, Backend::Claude))
                        ),
                        State::Ours { current: true },
                        "{} {lang:?}",
                        post.id
                    );
                    assert_eq!(
                        Role::of_agent_type(&post.role.agent_name()),
                        Some(post.role)
                    );
                }
            });
        }
    }

    /// The English file is a translation, not a different role: a reviewer
    /// or architect that could edit in one language but not the other
    /// would break the read-only promise for half the users, and a missing
    /// section would leave a PM checking hand-backs that lack it.
    #[test]
    fn both_languages_grant_the_same_tools_and_keep_the_same_sections() {
        let meta = |t: &'static str| -> Vec<&'static str> {
            t[..frontmatter_end(t)]
                .lines()
                .filter(|l| !l.starts_with("description:"))
                .collect()
        };
        let sections = |t: &str| t.matches("\n## ").count();
        for post in ROSTER {
            assert_eq!(meta(post.template), meta(post.template_en), "{}", post.id);
            assert_eq!(
                sections(post.template),
                sections(post.template_en),
                "{}",
                post.id
            );
        }
    }

    /// A dispatched prompt carries the card in full: it has to be the brief
    /// and not the checklist, and short enough not to eat the prompt's room.
    #[test]
    fn a_card_is_the_brief_without_frontmatter_or_checklist() {
        for (lang, opening) in [
            (Lang::Zh, "你是这间办公室的"),
            (Lang::En, "You are the office's"),
        ] {
            with(lang, || {
                for post in ROSTER {
                    let c = card(post.role);
                    assert!(!c.contains("name:"), "{} {lang:?}", post.id);
                    assert!(!c.contains("## "), "{} {lang:?}", post.id);
                    assert!(c.starts_with(opening), "{} {lang:?}", post.id);
                    assert!(c.lines().count() <= 10, "{} {lang:?}", post.id);
                }
            });
        }
    }

    /// Cursor and the Claude desktop link send only [`card`]: the numbered
    /// steps before the first `##`. A limit that lives in the checklist
    /// never reaches those sessions, so a role would edit code, hand work
    /// on, or skip its hand-back fields and the prompt would still look done.
    /// A noun from the opening is not that limit, so the test asserts the
    /// numbered prohibition itself: deleting it, or flipping the PM's QA
    /// gate, fails.
    #[test]
    fn a_desktop_card_states_limits_the_checklist_never_reaches() {
        let no_code = [Role::Product, Role::Ux, Role::Architect, Role::Reviewer];
        let no_handoff = [
            Role::Product,
            Role::Ux,
            Role::Architect,
            Role::Frontend,
            Role::Backend,
            Role::Qa,
            Role::Devops,
            Role::Reviewer,
        ];
        for lang in LANGS {
            with(lang, || {
                for post in ROSTER {
                    let c = card(post.role);
                    if post.role == Role::Pm {
                        match lang {
                            Lang::Zh => {
                                assert!(
                                    c.contains(
                                        "「结论、分工、改动、证据、没做或没验证的、风险和待确认」"
                                    ),
                                    "{} {lang:?} card is missing its hand-back fields:\n{c}",
                                    post.id
                                );
                                // Step 3 still says 交付物. That is the brief's
                                // deliverable, not the PM's own hand-back column.
                                assert!(
                                    !c.contains("「结论、交付、"),
                                    "{} {lang:?} card uses 交付 as its hand-back column:\n{c}",
                                    post.id
                                );
                            }
                            Lang::En => {
                                assert!(
                                    c.contains("Conclusion, Who did what, Changes, Evidence, Not done or not verified, Risks and open questions."),
                                    "{} {lang:?} card is missing its hand-back fields:\n{c}",
                                    post.id
                                );
                                assert!(
                                    !c.contains("Delivered"),
                                    "{} {lang:?} card uses Delivered as its hand-back column:\n{c}",
                                    post.id
                                );
                            }
                        }
                    } else {
                        let fields = match lang {
                            Lang::Zh => "「结论、交付、改动、证据、没做或没验证的、风险和待确认」",
                            Lang::En => {
                                "Conclusion, Delivered, Changes, Evidence, Not done or not verified, Risks and open questions."
                            }
                        };
                        assert!(
                            c.contains(fields),
                            "{} {lang:?} card is missing its hand-back fields:\n{c}",
                            post.id
                        );
                    }
                }
                for role in no_code {
                    let c = card(role);
                    let ok = match lang {
                        Lang::Zh => c.contains("不改产品代码") || c.contains("不改代码"),
                        Lang::En => {
                            c.contains("Change no product code") || c.contains("Change no code")
                        }
                    };
                    assert!(ok, "{role:?} {lang:?} card may still edit code:\n{c}");
                }
                let design = card(Role::Ux);
                assert!(
                    !design.contains("只改界面层") && !design.contains("change only the UI layer"),
                    "{lang:?} design card still says to change only the UI layer:\n{design}"
                );
                let pm = card(Role::Pm);
                let (qa_and_review, own_run) = match lang {
                    Lang::Zh => ("测试和审查都要有，并行看同一版", "实现者自己跑过测试不算"),
                    Lang::En => (
                        "needs both QA and review, in parallel on the same version",
                        "does not count",
                    ),
                };
                assert!(
                    pm.contains(qa_and_review),
                    "{lang:?} PM card can finish a behaviour change without both QA and review:\n{pm}"
                );
                assert!(
                    pm.contains(own_run),
                    "{lang:?} PM card treats the implementer's own test run as the QA hand-back:\n{pm}"
                );
                let front = card(Role::Frontend);
                let (front_limit, front_picture) = match lang {
                    Lang::Zh => ("不改状态和数据管线", "画面"),
                    Lang::En => ("Leave state and pipelines alone", "pictures"),
                };
                assert!(
                    front.contains(front_limit),
                    "{lang:?} frontend card may edit state and pipelines:\n{front}"
                );
                assert!(
                    front.contains(front_picture),
                    "{lang:?} frontend card drops the picture it owns:\n{front}"
                );
                let back = card(Role::Backend);
                let back_limit = match lang {
                    Lang::Zh => "不改画面",
                    Lang::En => "Leave the picture alone",
                };
                assert!(
                    back.contains(back_limit),
                    "{lang:?} backend card may edit the picture:\n{back}"
                );
                for role in no_handoff {
                    let c = card(role);
                    let ok = match lang {
                        Lang::Zh => c.contains("不派其他角色"),
                        // QA and DevOps open the step with "Do not"; the words
                        // are the rule, so that capital still counts.
                        Lang::En => {
                            c.contains("do not hand work to other roles")
                                || c.contains("Do not hand work to other roles")
                        }
                    };
                    assert!(ok, "{role:?} {lang:?} card can still hand work on:\n{c}");
                }
            });
        }
    }

    /// A PM with no cap ran one task for 15 hours: each retest found
    /// something new, so a cap per item never tripped, and the only cap sat
    /// in the checklist, which a desktop or Cursor session never gets. A PM
    /// waiting on subagents has no turn to look at the clock in, so the
    /// reminder is as much the rule as the cap. Time is not the cap: a stop
    /// at 2 hours cut real work short; repeated retesting was the waste.
    #[test]
    fn the_pm_card_caps_rework_not_time_on_every_host() {
        for lang in LANGS {
            with(lang, || {
                let rules = match lang {
                    Lang::Zh => [
                        "全程最多返工两轮，新问题也算",
                        "原有问题也记后续",
                        "再跑一次全量",
                        "派活时写明这些限制",
                        "设提醒：每 20 分钟查进展",
                        "不按时长停",
                        "已验证 4 轮",
                        "等需求方同意再继续",
                        "返工轮数不清零",
                        "上限优先于",
                    ],
                    Lang::En => [
                        "At most two rework rounds in all, new problems included",
                        "problems already there are follow-ups too",
                        "runs the full suite once",
                        "Put these limits in every brief",
                        "Set reminders with a timer tool: check progress every 20 minutes",
                        "Do not stop for time",
                        "4 verification rounds",
                        "continue only once the requester agrees",
                        "the rework count does not",
                        "These limits override",
                    ],
                };
                for text in [card(Role::Pm).to_owned(), cursor_card(Role::Pm)] {
                    for rule in rules {
                        assert!(
                            text.contains(rule),
                            "{lang:?} PM card lost {rule:?}:\n{text}"
                        );
                    }
                }
            });
        }
    }

    /// The same night showed that a cap only stops a wrong direction, it does
    /// not correct it. The PM sent every finding on to be fixed, QA went
    /// looking for new scenarios each round, and the right fix sat outside a
    /// limit the PM had set itself, so each patch brought the next bug. Each
    /// role has to do its part to stop that, in the card every host gets.
    #[test]
    fn a_fix_that_does_not_hold_changes_direction_instead_of_adding_patches() {
        // The PM, QA and the reviewer must sort by the same bar, or a nit one
        // of them calls a must-fix starts another round.
        let must_fix = [
            "「必须修」只限：验收标准不过、主流程坏了、明显退步、丢数据、安全问题；后果严重的，少见也算。",
            "\"Must fix\" means only: a failed acceptance criterion, a broken main flow, a clear regression, data loss or a security or safety problem; severe ones count even when rare.",
        ];
        let rules: [(&[Role], [&str; 2]); 11] = [
            (&[Role::Pm, Role::Qa, Role::Reviewer], must_fix),
            (
                &[Role::Pm],
                ["其余记为后续，不返工", "become follow-ups, not rework"],
            ),
            (
                &[Role::Pm],
                [
                    "挡住正确做法就放开；需求方定的先问",
                    "blocks the right approach, lift it; if the requester set it, ask first",
                ],
            ),
            (
                &[Role::Pm],
                [
                    "同一处又出必须修的问题，就不再打补丁：先派架构查根因",
                    "the same area turns up another must-fix, stop patching: have the architect find the root cause",
                ],
            ),
            (
                &[Role::Architect],
                ["不交补丁清单", "not a list of patches"],
            ),
            (
                &[Role::Architect],
                [
                    "正确做法超出给定范围就直说",
                    "If the right approach goes beyond the scope you were given, say so",
                ],
            ),
            (
                &[Role::Frontend, Role::Backend, Role::Devops],
                [
                    "先复现、找到根因再改；只修派给你的",
                    "find the root cause first; fix only what you were given",
                ],
            ),
            (
                &[Role::Frontend, Role::Backend, Role::Devops],
                [
                    "第二次还不好（前几轮也算），或要不断加特殊情况、状态、重试才能补上，就停手交回",
                    "If the second fails too (earlier rounds count), or it takes ever more special cases, states or retries, stop and hand back",
                ],
            ),
            (
                &[Role::Qa],
                [
                    "测完这份清单就停，不再一轮轮找新场景",
                    "Stop when the list is done; don't keep hunting for new scenarios",
                ],
            ),
            (
                &[Role::Pm, Role::Qa],
                [
                    "复测只看修复、受影响的行为和主流程，再跑一次全量",
                    "retest covers the fix, the behaviour it affects and the main flow, then runs the full suite once",
                ],
            ),
            (
                &[Role::Reviewer],
                ["先判断做法对不对", "First judge the approach"],
            ),
        ];
        for (lang, i) in [(Lang::Zh, 0), (Lang::En, 1)] {
            with(lang, || {
                for (roles, rule) in rules {
                    for role in roles {
                        let c = card(*role);
                        assert!(
                            c.contains(rule[i]),
                            "{role:?} {lang:?} card lost {:?}:\n{c}",
                            rule[i]
                        );
                    }
                }
            });
        }
    }

    /// Cursor takes a 10,000 byte link and a Chinese character is nine of
    /// them: a PM card that keeps growing would refuse ordinary tasks.
    #[test]
    fn the_pm_card_leaves_room_for_a_task_in_a_cursor_link() {
        let dir = Path::new("/Users/someone/code/personal/some-project");
        for lang in LANGS {
            with(lang, || {
                let prompt = cursor_app_prompt(Role::Pm, &"长".repeat(200), dir);
                if let Err(why) = cursor_app_link(&prompt) {
                    panic!("{lang:?}: {why}");
                }
            });
        }
    }

    /// The PM's job is to hand work to the others: without the Agent tool
    /// it could only plan. A `tools:` list that forgot it would cut that off.
    #[test]
    fn the_pm_keeps_every_tool() {
        for t in [Role::Pm.post().template, Role::Pm.post().template_en] {
            assert!(!t[..frontmatter_end(t)].contains("tools:"));
        }
    }

    /// Roles installed in one language and the UI switched to the other:
    /// `install` brings them over, since a role answers in the language of
    /// its file, but a hand edit still stays.
    #[test]
    fn install_switches_the_roles_language_but_keeps_a_hand_edit() {
        let dir = temp_dir("lang");
        with(Lang::Zh, || install(&dir, Backend::Claude, false).unwrap());
        let ux = path_of(&dir, Role::Ux.post());
        std::fs::write(
            &ux,
            rendered(Role::Ux.post(), Backend::Claude).replace("设计师", "画师"),
        )
        .unwrap();
        with(Lang::En, || {
            let pm = Role::Pm.post();
            assert_eq!(
                state_of(
                    pm,
                    Backend::Claude,
                    read(&path_of(&dir, pm)).unwrap().as_deref()
                ),
                State::OtherLang
            );
            let out = install(&dir, Backend::Claude, false).unwrap();
            assert_eq!(out.written.len(), ROSTER.len() - 1);
            assert_eq!(out.kept_edited, ["ux"]);
            let text = std::fs::read_to_string(path_of(&dir, pm)).unwrap();
            assert!(text.contains("You are the office's project manager"));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A transcript outlives a change of language: a session dispatched in
    /// English still reads back as its role and task in a Chinese office,
    /// and an English empty dispatch is still no task.
    #[test]
    fn a_prompt_in_either_language_reads_back_in_the_other() {
        let (en, en_blank) = with(Lang::En, || {
            (
                prompt(Role::Backend, "add a /health endpoint", true),
                prompt(Role::Qa, "", false),
            )
        });
        assert!(en.starts_with("[office:backend] Role: Backend\n"), "{en}");
        assert!(en.contains("You are the office's backend engineer"));
        with(Lang::Zh, || {
            let (role, rest) = parse_marker(&en).unwrap();
            assert_eq!(
                (role, task_of(rest)),
                (Role::Backend, Some("add a /health endpoint"))
            );
            let (_, rest) = parse_marker(&en_blank).unwrap();
            assert_eq!(task_of(rest), None);
        });
        let zh = prompt(Role::Qa, "跑测试", true);
        with(Lang::En, || {
            let (_, rest) = parse_marker(&zh).unwrap();
            assert_eq!(task_of(rest), Some("跑测试"));
        });
        // A relayed Chinese reply inside an English task is part of the task.
        let mixed = with(Lang::En, || {
            prompt(Role::Qa, "check it\n任务：上一棒的原话", true)
        });
        let (_, rest) = parse_marker(&mixed).unwrap();
        assert_eq!(task_of(rest), Some("check it\n任务：上一棒的原话"));
    }

    /// An English relay must brief the next post as fully as a Chinese one.
    #[test]
    fn an_english_relay_carries_what_came_before() {
        let task = with(Lang::En, || {
            relay_task(
                "api",
                After::Stuck,
                Some("fix login"),
                Some("tried twice"),
                Some("same test failed 5 times"),
                Path::new("/work/api"),
            )
        });
        for part in [
            "\"api\"",
            "fix login",
            "tried twice",
            "same test failed 5 times",
            "/work/api",
            "git diff",
        ] {
            assert!(task.contains(part), "{part} missing from {task}");
        }
        assert!(
            !task.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{task}"
        );
    }

    #[test]
    fn a_marker_counts_only_at_the_start_and_for_a_known_role() {
        assert_eq!(
            parse_marker("  [office:qa] 跑测试"),
            Some((Role::Qa, " 跑测试"))
        );
        assert_eq!(parse_marker("[office:xyz] 跑测试"), None);
        assert_eq!(parse_marker("请看 [office:qa] 这个标记"), None);
        assert_eq!(parse_marker("[office:qa 没闭合"), None);
    }

    /// Built-in agent types are how Claude Code explores and plans, not a
    /// post anyone holds: calling Explore a role would mislabel half the
    /// office's subagents.
    #[test]
    fn only_office_agent_types_are_roles() {
        assert_eq!(Role::of_agent_type("office-frontend"), Some(Role::Frontend));
        assert_eq!(Role::of_agent_type("myplugin:office-qa"), Some(Role::Qa));
        for t in [
            "Explore",
            "Plan",
            "general-purpose",
            "fork",
            "office-xyz",
            "frontend",
        ] {
            assert_eq!(Role::of_agent_type(t), None, "{t}");
        }
    }

    /// The agents directory is the user's: install must add and upgrade
    /// only what agent-office wrote, keep a hand edit unless told, and never
    /// overwrite the user's own file of the same name, even when forced.
    #[test]
    fn install_fills_the_gaps_and_never_touches_a_users_own_file() {
        let dir = temp_dir("install");
        std::fs::create_dir_all(&dir).unwrap();
        let qa = Role::Qa.post();
        let ux = Role::Ux.post();
        let pm = Role::Pm.post();
        std::fs::write(path_of(&dir, qa), "my own qa agent").unwrap();
        let edited = rendered(ux, Backend::Claude).replace("你是这间办公室的", "你是我的");
        std::fs::write(path_of(&dir, ux), &edited).unwrap();
        // An older template of ours: its mark still matches its body.
        let old = "---\nname: office-pm\n---\nold\n";
        let stale = format!(
            "{}\n{MARK}pm sha={} -->\n",
            old.trim_end(),
            crate::tasks::memo::key(&[old.trim_end()])
        );
        std::fs::write(path_of(&dir, pm), &stale).unwrap();

        let out = install(&dir, Backend::Claude, false).unwrap();
        assert_eq!(out.kept_foreign, ["qa"]);
        assert_eq!(out.kept_edited, ["ux"]);
        assert!(out.written.contains(&"pm"));
        assert_eq!(out.written.len(), ROSTER.len() - 2);
        assert_eq!(
            std::fs::read_to_string(path_of(&dir, pm)).unwrap(),
            rendered(pm, Backend::Claude)
        );
        assert_eq!(std::fs::read_to_string(path_of(&dir, ux)).unwrap(), edited);

        let out = install(&dir, Backend::Claude, true).unwrap();
        assert_eq!(out.written, ["ux"]);
        assert_eq!(
            std::fs::read_to_string(path_of(&dir, qa)).unwrap(),
            "my own qa agent"
        );
        // Run again, nothing left to do.
        assert_eq!(
            install(&dir, Backend::Claude, false).unwrap(),
            Outcome {
                kept_foreign: vec!["qa"],
                ..Outcome::default()
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lines added under our mark are the user's: install used to read the
    /// file as an old version of ours and rewrite it, and remove to delete
    /// it, losing them either way.
    #[test]
    fn lines_added_after_our_mark_keep_the_file_from_install_and_remove() {
        let dir = temp_dir("appended");
        install(&dir, Backend::Claude, false).unwrap();
        let qa = path_of(&dir, Role::Qa.post());
        let appended = format!(
            "{}\n## 我自己加的\n- 先跑 make lint\n",
            rendered(Role::Qa.post(), Backend::Claude)
        );
        std::fs::write(&qa, &appended).unwrap();
        assert_eq!(
            state_of(Role::Qa.post(), Backend::Claude, Some(&appended)),
            State::Edited
        );
        let out = install(&dir, Backend::Claude, false).unwrap();
        assert_eq!(
            (out.written.len(), out.kept_edited.clone()),
            (0, vec!["qa"])
        );
        assert_eq!(std::fs::read_to_string(&qa).unwrap(), appended);
        let out = remove(&dir, Backend::Claude, false).unwrap();
        assert_eq!(out.kept_edited, ["qa"]);
        assert_eq!(std::fs::read_to_string(&qa).unwrap(), appended);
        // Whitespace after the mark is no edit.
        let spaced = format!("{}\n\n", rendered(Role::Qa.post(), Backend::Claude));
        assert_eq!(
            state_of(Role::Qa.post(), Backend::Claude, Some(&spaced)),
            State::Ours { current: false }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Roles installed in Chinese and the UI switched to English are not an
    /// older version: calling them that sent users to upgrade what was
    /// already current.
    #[test]
    fn a_role_in_the_other_language_is_not_called_old() {
        let dir = temp_dir("otherlang");
        with(Lang::Zh, || install(&dir, Backend::Claude, false).unwrap());
        with(Lang::En, || {
            for (post, state) in status(&dir, Backend::Claude).unwrap() {
                assert_eq!(state, State::OtherLang, "{}", post.id);
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A worktree merged and removed leaves its worker done on the card: a
    /// relay from it must fail saying so, not open a session in a folder
    /// that is not there or in some other repository.
    #[test]
    fn dispatch_to_a_folder_that_is_gone_fails() {
        let gone = temp_dir("gone");
        let err = folder_ready(&gone).unwrap_err().to_string();
        assert!(err.contains(&gone.display().to_string()), "{err}");
        assert!(folder_ready(&std::env::temp_dir()).is_ok());
    }

    #[test]
    fn remove_takes_only_ours() {
        let dir = temp_dir("remove");
        install(&dir, Backend::Claude, false).unwrap();
        let qa = path_of(&dir, Role::Qa.post());
        std::fs::write(&qa, "my own qa agent").unwrap();
        let ux = path_of(&dir, Role::Ux.post());
        std::fs::write(
            &ux,
            rendered(Role::Ux.post(), Backend::Claude).replace("设计师", "画师"),
        )
        .unwrap();
        let out = remove(&dir, Backend::Claude, false).unwrap();
        assert_eq!(out.kept_foreign, ["qa"]);
        assert_eq!(out.kept_edited, ["ux"]);
        assert!(qa.exists() && ux.exists());
        assert!(!path_of(&dir, Role::Pm.post()).exists());
        remove(&dir, Backend::Claude, true).unwrap();
        assert!(qa.exists() && !ux.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// The desktop app reads the link's query as form data would not: a
    /// `+` stays a plus, and a raw `&` or `#` would cut the prompt short.
    /// Finished work goes on to be checked, never back to its own post;
    /// stuck work to someone of its trade and to the architect.
    /// A chip sits beside a status everywhere: its ink must read on the
    /// chip (AA), and must not pass for working green or stuck red, which
    /// the old QA green and PM red did.
    #[test]
    fn role_inks_read_on_their_chip_and_stay_clear_of_status_colours() {
        fn lum(c: Rgb) -> f64 {
            let f = |v: u8| {
                let x = f64::from(v) / 255.0;
                if x <= 0.039_28 {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b)
        }
        let dist = |a: Rgb, b: Rgb| {
            let d = |x: u8, y: u8| (f64::from(x) - f64::from(y)).powi(2);
            (d(a.r, b.r) + d(a.g, b.g) + d(a.b, b.b)).sqrt()
        };
        let working = ink(0x9e, 0xce, 0x6a);
        let stuck = ink(0xf7, 0x76, 0x8e);
        for p in ROSTER {
            let contrast = (lum(p.ink) + 0.05) / (lum(CHIP_BG) + 0.05);
            assert!(contrast >= 4.5, "{} {contrast:.2}", p.id);
            assert!(dist(p.ink, working) > 60.0, "{} reads as working", p.id);
            assert!(dist(p.ink, stuck) > 60.0, "{} reads as stuck", p.id);
        }
    }

    /// An English UI shows a Latin chip: a CJK glyph means nothing there.
    #[test]
    fn every_role_has_a_latin_chip() {
        for p in ROSTER {
            assert!(p.abbr.chars().all(|c| c.is_ascii_uppercase()), "{}", p.id);
            assert!((2..=3).contains(&p.abbr.len()), "{}", p.id);
        }
    }

    #[test]
    fn relay_suggests_the_next_post() {
        assert_eq!(
            next_posts(After::Done, None),
            vec![Role::Qa, Role::Reviewer]
        );
        assert_eq!(
            next_posts(After::Done, Some(Role::Qa)),
            vec![Role::Reviewer]
        );
        assert_eq!(
            next_posts(After::Stuck, Some(Role::Backend)),
            vec![Role::Backend, Role::Architect]
        );
        assert_eq!(next_posts(After::Stuck, None), vec![Role::Architect]);
        // A stuck PM needs a design look, not a second PM.
        assert_eq!(
            next_posts(After::Stuck, Some(Role::Pm)),
            vec![Role::Architect]
        );
    }

    /// A relay must start the next post on the work, not on a question:
    /// it carries the task, what came of it and where the changes are, and
    /// still fits the desktop app's prompt with the role's card.
    #[test]
    fn a_relay_task_carries_what_came_before() {
        let dir = Path::new("/work/shop-app");
        let task = relay_task(
            "docs-site",
            After::Done,
            Some("审一下安装文档的改动"),
            Some("审完了，两处命令写错"),
            None,
            dir,
        );
        for part in [
            "docs-site",
            "审一下安装文档的改动",
            "两处命令写错",
            "/work/shop-app",
        ] {
            assert!(task.contains(part), "{part} missing from {task}");
        }
        let stuck = relay_task(
            "api",
            After::Stuck,
            None,
            None,
            Some("同一个测试连失败 5 次"),
            dir,
        );
        assert!(stuck.contains("同一个测试连失败 5 次"));
        // A hand-back ends on what was not done and the risks: a long
        // reply keeps its end, and says that its middle was cut.
        let reply = format!("开头{}没做的：压测；风险：迁移不可逆", "中".repeat(5000));
        let task = relay_task("api", After::Done, None, Some(&reply), None, dir);
        assert!(
            task.contains("开头") && task.contains("风险：迁移不可逆"),
            "{task}"
        );
        assert!(task.contains("中间省略"), "{task}");
        assert!(task.chars().count() < 2300);
        let en = with(Lang::En, || {
            relay_task("api", After::Done, None, Some(&reply), None, dir)
        });
        assert!(
            en.contains("characters cut") && en.contains("风险：迁移不可逆"),
            "{en}"
        );
        // A pasted prompt of any length still makes a link.
        let long = "长".repeat(20_000);
        let task = relay_task("api", After::Done, Some(&long), Some(&long), None, dir);
        for post in ROSTER {
            assert!(
                desktop_link(dir, &prompt(post.role, &task, true)).is_ok(),
                "{}",
                post.id
            );
        }
        // Read back, the relay is a task, so the new session is no empty dispatch.
        let p = prompt(Role::Qa, &task, true);
        let (_, rest) = parse_marker(&p).unwrap();
        assert!(task_of(rest).is_some());
    }

    #[test]
    fn a_dispatch_link_is_percent_encoded_and_never_uses_plus() {
        let link = desktop_link(Path::new("/tmp/my repo"), "a b&c#d\n任务+").unwrap();
        assert_eq!(
            link,
            "claude://code/new?folder=%2Ftmp%2Fmy%20repo&q=a%20b%26c%23d%0A%E4%BB%BB%E5%8A%A1%2B"
        );
    }

    /// The app would cut a longer prompt silently, losing the task at its
    /// end: refused instead, with the way round it.
    #[test]
    fn a_prompt_past_the_apps_limit_is_refused_not_cut() {
        let long = "长".repeat(DESKTOP_PROMPT_MAX + 1);
        let err = desktop_link(Path::new("/tmp"), &long).unwrap_err();
        assert!(err.to_string().contains("--terminal"));
    }

    #[test]
    fn every_role_card_leaves_room_for_a_long_task() {
        let task = "改".repeat(2000);
        for post in ROSTER {
            assert!(desktop_link(Path::new("/tmp"), &prompt(post.role, &task, true)).is_ok());
        }
    }

    /// What dispatch writes is what the office reads back: a dispatched
    /// session wears its role and shows its task, not the card.
    #[test]
    fn a_dispatched_prompt_reads_back_as_its_role_and_task() {
        for with_card in [true, false] {
            let mut t = crate::tasks::extract::Transcript::default();
            let line = serde_json::json!({"type":"user","message":{"role":"user",
                "content": prompt(Role::Frontend, "设置页加暗色模式", with_card)}});
            t.feed(&line.to_string());
            assert_eq!(t.role, Some(Role::Frontend));
            assert_eq!(t.latest_prompt(), Some("设置页加暗色模式"));
        }
        let blank = prompt(Role::Qa, "  ", true);
        let (role, rest) = parse_marker(&blank).unwrap();
        assert_eq!(
            (role, task_of(rest)),
            (Role::Qa, None),
            "no task is no task"
        );
    }

    #[test]
    fn dispatch_args_take_one_role_and_the_rest_is_the_task() {
        let d = parse_dispatch(&["--role", "qa", "跑", "测试", "--dir", "/x"]).unwrap();
        assert_eq!(
            d,
            Dispatch {
                role: Some(Role::Qa),
                backend: Backend::Claude,
                dir: Some("/x".into()),
                task: "跑 测试".into(),
                terminal: false,
                submit: false,
                op_id: None,
            }
        );
        let auto = parse_dispatch(&["--auto", "--terminal", "做个功能"]).unwrap();
        assert_eq!((auto.role, auto.terminal), (Some(Role::Pm), true));
        let dsh = parse_dispatch(&["--role", "reviewer", "--agent", "dsh", "审查"]).unwrap();
        assert_eq!(
            (dsh.role, dsh.backend, dsh.task.as_str()),
            (Some(Role::Reviewer), Backend::Dsh, "审查")
        );
        assert!(parse_dispatch(&["--role", "qa", "--agent"]).is_err());
        assert!(parse_dispatch(&["--role", "qa", "--agent", "other"]).is_err());
        let literal = parse_dispatch(&["--role", "qa", "--", "--agent", "dsh"]).unwrap();
        assert_eq!(
            (literal.backend, literal.task.as_str()),
            (Backend::Claude, "--agent dsh")
        );
        assert!(parse_dispatch(&["--role", "qa", "--auto"]).is_err());
        let unknown = parse_dispatch(&["--role", "tester"])
            .unwrap_err()
            .to_string();
        assert!(
            unknown.contains("qa") && unknown.contains("frontend"),
            "{unknown}"
        );
        assert!(parse_dispatch(&["做个功能"]).is_err(), "no role, no guess");
    }

    /// A terminal session loads the role as an agent, so the office must
    /// still see the marker (the agent setting leaves no trace) and the
    /// prompt need not repeat the brief.
    #[test]
    fn a_terminal_launch_names_the_agent_and_marks_the_prompt() {
        let args = terminal_args(Role::Reviewer, "审一下登录改动");
        assert_eq!(&args[..2], ["--agent", "office-reviewer"]);
        assert_eq!(args[2], "-n");
        assert!(args[3].starts_with("审·"));
        let p = args.last().unwrap();
        assert_eq!(
            parse_marker(p).map(|(r, rest)| (r, task_of(rest))),
            Some((Role::Reviewer, Some("审一下登录改动")))
        );
        assert!(!p.contains(card(Role::Reviewer)));
    }

    /// Two sessions in one worktree overwrite each other's edits: a figure
    /// in a worktree dispatches to its repository's main checkout.
    #[test]
    fn a_worktree_dispatches_into_its_repository() {
        let root = temp_dir("repo");
        let main = root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            assert!(ok, "git {args:?}");
        };
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
        let wt = root.join("wt");
        git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        let main = main.canonicalize().unwrap();
        assert_eq!(repo_root(&wt), main);
        assert_eq!(repo_root(&main), main);
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(repo_root(&plain), plain);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `p` used to always follow the picked worker's host, so on a machine
    /// full of Claude sessions there was no way to ask for DSH. The setting
    /// is what makes "dispatch there, not here" expressible; a host it names
    /// must still be installed, or every `p` would fail on a typo.
    #[test]
    fn a_configured_host_is_used_only_when_it_can_take_the_dispatch() {
        let none = |_| false;
        let only_dsh = |h| h == Backend::Dsh;
        assert_eq!(
            host_with(Backend::Claude, Some("dsh"), only_dsh),
            Backend::Dsh
        );
        assert_eq!(host_with(Backend::Dsh, Some("dsh"), only_dsh), Backend::Dsh);
        // Named but not set up: the worker's own host is still tried.
        assert_eq!(
            host_with(Backend::Claude, Some("dsh"), none),
            Backend::Claude
        );
        assert_eq!(
            host_with(Backend::Claude, Some("claude"), none),
            Backend::Claude
        );
    }

    /// Follow-the-worker stays the default, and a value nobody meant to type
    /// must not silently become a host: an unrecognised setting is the same
    /// as no setting.
    #[test]
    fn following_the_worker_is_the_default_and_unknown_names_change_nothing() {
        let any = |_| true;
        for var in [
            None,
            Some(""),
            Some("  "),
            Some("follow"),
            Some("auto"),
            Some("deepseek"),
        ] {
            assert_eq!(
                host_with(Backend::Dsh, var, any),
                Backend::Dsh,
                "{var:?} should follow the worker"
            );
        }
        assert_eq!(host_with(Backend::Claude, Some("DSH"), any), Backend::Dsh);
    }

    /// Every way a user names Cursor must reach it: a name not recognised
    /// falls back to Claude (the env setting) or is refused (the flags), so a
    /// miss would quietly dispatch to the wrong CLI.
    #[test]
    fn every_name_for_cursor_means_cursor() {
        for name in ["cursor", "cursor-agent", "Cursor"] {
            assert_eq!(Backend::of_id(name), Some(Backend::Cursor), "{name}");
            assert_eq!(parse_host(name), Some(Backend::Cursor), "{name}");
            let args = ["install", "--agent", name];
            let (host, rest) = take_backend(&args).unwrap();
            assert_eq!((host, rest), (Backend::Cursor, vec!["install"]), "{name}");
            let flag = format!("--agent={name}");
            assert_eq!(
                take_backend(&[flag.as_str()]).unwrap().0,
                Backend::Cursor,
                "{name}"
            );
        }
        let d = parse_dispatch(&["--role", "qa", "--agent", "cursor", "跑测试"]).unwrap();
        assert_eq!((d.backend, d.task.as_str()), (Backend::Cursor, "跑测试"));
        let err = take_backend(&["--agent", "cursr"]).unwrap_err().to_string();
        assert!(err.contains("cursor"), "the refusal lists cursor: {err}");
        assert_eq!(Backend::Cursor.label(), "Cursor");
        assert_eq!(Backend::Cursor.short(), "Cursor");
    }

    /// `h` goes round all three hosts and skips one not set up: with DSH
    /// missing it goes straight from Claude to Cursor, Cursor wraps back to
    /// Claude, and with nothing else ready there is nowhere to go (the hint
    /// then disappears instead of promising an error).
    #[test]
    fn the_next_ready_host_skips_the_unready_and_wraps_round() {
        assert_eq!(Backend::Claude.next(), Backend::Dsh);
        assert_eq!(Backend::Cursor.next(), Backend::Claude);
        let no_dsh = |h| h != Backend::Dsh;
        assert_eq!(Backend::Claude.next_ready(no_dsh), Some(Backend::Cursor));
        assert_eq!(Backend::Cursor.next_ready(no_dsh), Some(Backend::Claude));
        assert_eq!(Backend::Dsh.next_ready(no_dsh), Some(Backend::Cursor));
        assert_eq!(Backend::Claude.next_ready(|_| false), None);
        // Only itself ready is still nowhere to switch to.
        assert_eq!(Backend::Claude.next_ready(|h| h == Backend::Claude), None);
    }

    /// Cursor's PM delegates with Cursor's Task tool: a brief that still
    /// says "Agent tool" sends it looking for a tool that is not there, and
    /// it could only plan. `subagent_type` is what Task takes, so it stays.
    #[test]
    fn the_cursor_pm_delegates_with_the_task_tool() {
        let pm = Role::Pm.post();
        // "Task" alone proves nothing: the template already names TaskCreate.
        for (template, tool) in [(pm.template, "Task 工具"), (pm.template_en, "Task tool")] {
            let t = cursor_template(pm, template);
            assert!(
                !t.contains("Agent 工具") && !t.contains("Agent tool"),
                "{t}"
            );
            assert!(t.contains(tool) && t.contains("subagent_type"), "{t}");
        }
        // The other roles' briefs come through word for word.
        let qa = Role::Qa.post();
        let t = cursor_template(qa, qa.template);
        assert_eq!(
            &t[frontmatter_end(&t)..],
            &qa.template[frontmatter_end(qa.template)..]
        );
    }

    /// What a dispatched Cursor PM actually reads is the prompt, not the
    /// installed file: cursor-agent starts as no named agent, so the card in
    /// the prompt is its brief. Left as Claude's, it says to use an Agent
    /// tool Cursor lacks and, without it, to stop at a plan.
    #[test]
    fn a_cursor_pm_prompt_names_the_task_tool() {
        for (lang, tool) in [(Lang::Zh, "Task 工具"), (Lang::En, "Task tool")] {
            with(lang, || {
                let p = cursor_prompt(Role::Pm, "x");
                assert!(
                    !p.contains("Agent 工具") && !p.contains("Agent tool"),
                    "{p}"
                );
                assert!(p.contains(tool) && p.contains("subagent_type"), "{p}");
                // Still read back as the PM on its task.
                let (role, rest) = parse_marker(&p).unwrap();
                assert_eq!((role, task_of(rest)), (Role::Pm, Some("x")));
                // Every other role's Cursor prompt is the Claude one.
                assert_eq!(cursor_prompt(Role::Qa, "x"), prompt(Role::Qa, "x", true));
            });
        }
    }

    /// Cursor calls an agent by its frontmatter name, and the office and the
    /// PM's `subagent_type` both use `office-<id>`; `tools:` is a Claude Code
    /// key Cursor would not honour, so it is not carried over to look like a
    /// restriction that is not there.
    #[test]
    fn cursor_role_files_keep_name_description_and_inherit_the_model() {
        for lang in LANGS {
            with(lang, || {
                for post in ROSTER {
                    let src = post.template();
                    let t = cursor_template(post, src);
                    let meta = &t[..frontmatter_end(&t)];
                    let desc = src
                        .lines()
                        .find(|l| l.starts_with("description: "))
                        .unwrap();
                    assert_eq!(
                        meta,
                        format!(
                            "---\nname: office-{}\n{desc}\nmodel: inherit\n---\n",
                            post.id
                        ),
                        "{} {lang:?}",
                        post.id
                    );
                    assert!(!t.contains("\ntools:"), "{} {lang:?}", post.id);
                }
            });
        }
    }

    /// The Cursor agents directory is the user's as much as Claude's is:
    /// install writes Cursor's version, a re-run finds it current, a hand
    /// edit and a same-named file of the user's survive, and remove takes
    /// only what we wrote.
    #[test]
    fn cursor_roles_install_status_and_remove_touch_only_ours() {
        let dir = temp_dir("cursor");
        std::fs::create_dir_all(&dir).unwrap();
        let qa = path_of(&dir, Role::Qa.post());
        std::fs::write(&qa, "my own qa agent").unwrap();
        let out = install(&dir, Backend::Cursor, false).unwrap();
        assert_eq!(out.kept_foreign, ["qa"]);
        assert_eq!(out.written.len(), ROSTER.len() - 1);
        let pm = std::fs::read_to_string(path_of(&dir, Role::Pm.post())).unwrap();
        assert!(pm.contains("Task") && !pm.contains("\ntools:"), "{pm}");
        for (post, state) in status(&dir, Backend::Cursor).unwrap() {
            let want = if post.role == Role::Qa {
                State::Foreign
            } else {
                State::Ours { current: true }
            };
            assert_eq!(state, want, "{}", post.id);
        }
        // Read as Claude's, a Cursor file is not current: the two hosts'
        // files are told apart, not upgraded into each other.
        let rv = path_of(&dir, Role::Reviewer.post());
        let as_claude = state_of(
            Role::Reviewer.post(),
            Backend::Claude,
            read(&rv).unwrap().as_deref(),
        );
        assert_eq!(as_claude, State::Ours { current: false });

        let ux = path_of(&dir, Role::Ux.post());
        let edited = std::fs::read_to_string(&ux)
            .unwrap()
            .replace("model: inherit", "model: gpt-5");
        std::fs::write(&ux, &edited).unwrap();
        let out = install(&dir, Backend::Cursor, false).unwrap();
        assert_eq!(
            (out.written.len(), out.kept_edited.clone()),
            (0, vec!["ux"])
        );
        assert_eq!(std::fs::read_to_string(&ux).unwrap(), edited);

        let out = remove(&dir, Backend::Cursor, false).unwrap();
        assert_eq!(out.kept_foreign, ["qa"]);
        assert_eq!(out.kept_edited, ["ux"]);
        assert_eq!(out.written.len(), ROSTER.len() - 2);
        assert_eq!(std::fs::read_to_string(&qa).unwrap(), "my own qa agent");
        assert!(ux.exists() && !rv.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Cursor PM hands work to the other roles as Cursor agents, so it is
    /// stopped until all nine are in; any other role carries its own card in
    /// the prompt and must not be stopped for roles it never calls.
    #[test]
    fn only_a_cursor_pm_needs_the_cursor_roles() {
        let all: Vec<_> = ROSTER
            .iter()
            .map(|p| (p, State::Ours { current: true }))
            .collect();
        let mut one_short = all.clone();
        one_short[0].1 = State::Missing;
        let blocked = with(Lang::En, || cursor_roles_missing(Role::Pm, &one_short)).unwrap();
        assert!(
            blocked.contains("roles install --agent cursor"),
            "{blocked}"
        );
        assert!(
            cursor_roles_missing(Role::Pm, &[]).is_some(),
            "unreadable counts as missing"
        );
        assert_eq!(cursor_roles_missing(Role::Pm, &all), None);
        for post in ROSTER.iter().filter(|p| p.role != Role::Pm) {
            assert_eq!(cursor_roles_missing(post.role, &[]), None, "{}", post.id);
        }
    }

    /// A dispatch note has to answer "where did it go" on its own: DSH picks
    /// the workspace from the directory, and a list of blank sessions is told
    /// apart by the id's first block, not by its whole uuid.
    #[test]
    fn a_note_names_the_repository_and_a_recognisable_id() {
        assert_eq!(
            short_id("session-4a1aa69d-1343-4ceb-8662-716256890ad3"),
            "4a1aa69d"
        );
        assert_eq!(short_id("plain-id"), "plain");
        assert_eq!(
            repo_name(Path::new("/Users/x/code/work/toolhub-studio")),
            "toolhub-studio"
        );
        let long = repo_name(Path::new("/a/a-very-long-repository-name-here"));
        assert!(
            long.ends_with('…'),
            "a long name is cut, not printed whole: {long}"
        );
    }

    /// The user asked for Cursor dispatches to open the app, never the CLI:
    /// when the Agents window does not take one, the error must keep its
    /// own reason (the permission, the wait) and say to retry, rather than
    /// the dispatch quietly running elsewhere.
    #[test]
    fn a_cursor_dispatch_the_app_does_not_take_says_why() {
        use crate::i18n::{Lang, with};
        with(Lang::Zh, || {
            let err = cursor_app_failed("agent-office 没有屏幕录制权限");
            assert!(
                err.contains("没有屏幕录制权限") && err.contains("再派"),
                "{err}"
            );
        });
        with(Lang::En, || {
            let err = cursor_app_failed("after 10 s Cursor's Agents window was not in front");
            assert!(err.contains("after 10 s") && err.contains("again"), "{err}");
        });
    }

    /// With the real link builder and the real dispatch prompt: a task Cursor
    /// would refuse (it names `.env`, or it is too long for a link) is the
    /// case that used to quietly go to Terminal. It must now come back as an
    /// error naming Cursor's reason and the way out, never as a link.
    #[test]
    fn a_task_the_app_refuses_fails_with_the_reason_instead_of_a_link() {
        use crate::i18n::{Lang, with};
        let dir = Path::new("/tmp/repo");
        let link = |task: &str| cursor_app_link(&cursor_app_prompt(Role::Qa, task, dir));
        with(Lang::Zh, || {
            let err = link("看看 .env 里的配置").unwrap_err();
            assert!(
                err.contains(".env") && err.contains("去掉这些内容"),
                "{err}"
            );
            let err = link(&"长".repeat(4000)).unwrap_err();
            assert!(
                err.starts_with("prompt 太长") && err.contains("缩短任务"),
                "{err}"
            );
            assert!(link("只回复 OK").unwrap().starts_with("cursor://"));
        });
        with(Lang::En, || {
            let err = link("read .env").unwrap_err();
            assert!(
                err.contains(".env") && err.contains("shorten the task"),
                "{err}"
            );
            // The CLI-only reason must not tell the user to install the CLI.
            let why = cursor_missing(false, true, true).unwrap();
            assert!(why.contains("Cursor app"), "{why}");
        });
    }

    /// Which check a Cursor dispatch gets depends on how it runs. `--terminal`
    /// is the user explicitly asking for the CLI: cursor-agent without the app
    /// must run, and must not be told to add the --terminal it already has.
    /// A window or plain dispatch opens only the app, so the CLI alone must
    /// not pass. Wiring both back to one check breaks one of these.
    #[test]
    fn cursor_readiness_follows_terminal_or_app() {
        use crate::i18n::{Lang, with};
        assert_eq!(cursor_ready(true, false, true, true), None);
        assert!(cursor_ready(false, false, true, true).is_some());
        assert_eq!(cursor_ready(false, true, false, true), None);
        with(Lang::Zh, || {
            for app in [true, false] {
                let why = cursor_ready(true, app, false, true).expect("no CLI to exec");
                assert!(
                    why.contains("cursor-agent") && !why.contains("加 --terminal"),
                    "{why}"
                );
                // Dropping --terminal is offered only when the app could take it.
                assert_eq!(why.contains("去掉 --terminal"), app, "{why}");
            }
        });
        assert!(
            cursor_ready(true, false, true, false)
                .unwrap()
                .contains("connect cursor")
        );
    }

    /// A dispatch opens only the app, so a machine with the CLI alone must
    /// not be offered Cursor (every `p` would fail), and the reason must
    /// name the missing app, not tell the user to install the CLI they have.
    #[test]
    fn cursor_is_ready_only_with_its_app() {
        use crate::i18n::{Lang, with};
        assert_eq!(cursor_missing(true, false, true), None);
        assert_eq!(cursor_missing(true, true, true), None);
        with(Lang::Zh, || {
            let why = cursor_missing(false, true, true).expect("the CLI alone is not ready");
            assert!(why.starts_with("找不到 Cursor app"), "{why}");
            assert!(
                cursor_missing(false, false, true)
                    .unwrap()
                    .contains("Cursor app")
            );
        });
        assert!(
            cursor_missing(true, true, false)
                .unwrap()
                .contains("connect cursor")
        );
    }

    /// `--submit` is how Hermes starts work without being replaced by the
    /// host. `--terminal` would exec over the caller, and an empty task would
    /// start a host with nothing to do. The old parse stays a prefill.
    #[test]
    fn submit_parses_apart_from_terminal_and_an_empty_task_fails() {
        let d = parse_dispatch(&[
            "--submit",
            "--role",
            "backend",
            "--agent",
            "claude",
            "--dir",
            "/tmp/x",
            "--",
            "写接口",
        ])
        .unwrap();
        assert!(d.submit);
        assert!(!d.terminal);
        assert_eq!(
            (d.role, d.backend, d.task.as_str(), d.dir.as_deref()),
            (
                Some(Role::Backend),
                Backend::Claude,
                "写接口",
                Some(Path::new("/tmp/x"))
            )
        );
        let old = parse_dispatch(&[
            "--role",
            "backend",
            "--agent",
            "claude",
            "--dir",
            "/tmp/x",
            "--",
            "写接口",
        ])
        .unwrap();
        assert!(!old.submit && !old.terminal);
        assert_eq!(
            (old.role, old.backend, old.task.as_str()),
            (d.role, d.backend, d.task.as_str())
        );
        assert!(
            parse_dispatch(&[
                "--submit",
                "--terminal",
                "--role",
                "backend",
                "--",
                "写接口"
            ])
            .is_err()
        );
        assert!(
            parse_dispatch(&[
                "--terminal",
                "--submit",
                "--role",
                "backend",
                "--",
                "写接口"
            ])
            .is_err()
        );
        assert!(parse_dispatch(&["--submit", "--role", "backend"]).is_err());
        assert!(parse_dispatch(&["--submit", "--role", "backend", "--", "  "]).is_err());
        let prefill = parse_dispatch(&["--role", "backend"]).unwrap();
        assert!(!prefill.submit && prefill.task.is_empty());
        let literal = parse_dispatch(&["--role", "qa", "--", "--submit"]).unwrap();
        assert!(!literal.submit && literal.task == "--submit");
    }

    /// The id used to end up in the task, where it did nothing: a retry
    /// started a second agent. After `--` it is the task's own word.
    #[test]
    fn an_operation_id_is_an_option_and_never_part_of_the_task() {
        let id = "2E40B521-c145-48f3-a1fa-6ebe3a0d6d5c";
        let base = ["--submit", "--role", "qa"];
        let parse = |rest: &[&str]| parse_dispatch(&[&base[..], rest].concat());
        let d = parse(&["--op-id", id, "--", "跑测试"]).unwrap();
        assert_eq!(d.op_id, Some(id.to_ascii_lowercase()));
        assert_eq!(d.task, "跑测试");
        let d = parse(&["--", "--op-id", id]).unwrap();
        assert_eq!((d.op_id, d.task), (None, format!("--op-id {id}")));
        for bad in [
            &["--op-id", "1", "--", "x"][..],
            &["--op-id", id, "--op-id", id, "--", "x"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        // The window's own dispatch keeps no record the id could be found in.
        assert!(parse_dispatch(&["--role", "qa", "--op-id", id, "--", "x"]).is_err());
    }

    /// A native question waits for a click on the Mac, so a remote session
    /// must ask in text. The task line and the ledger still have to show the
    /// task alone, and a task that quotes a heading must arrive whole.
    #[test]
    fn a_remote_prompt_says_how_to_ask_before_the_task() {
        let task = "写接口\n任务：这一行是正文";
        for prompt in [
            remote_prompt(&prompt(Role::Backend, task, false)),
            remote_prompt(&cursor_prompt(Role::Backend, task)),
        ] {
            let (role, rest) = parse_marker(&prompt).unwrap();
            assert_eq!((role, task_of(rest)), (Role::Backend, Some(task)));
            let rule = prompt.find(remote_rule()).unwrap();
            assert!(rule < prompt.find(task).unwrap());
            assert!(remote_rule().contains("问："));
            assert_eq!(prompt.matches(remote_rule()).count(), 1);
        }
    }

    /// Claude `--submit` must background a real session the office can see.
    /// `--bare` or `--print` would not be that session, and a desktop link
    /// would only prefill.
    #[test]
    fn claude_submit_backgrounds_a_session_and_does_not_open_a_link() {
        let args = claude_submit_args(Some(Role::Backend), "写接口");
        assert_eq!(args[0], "--bg");
        // `--bg` ignores a given id and warns on stderr; the id is read back instead.
        assert!(!args.iter().any(|a| a == "--session-id"));
        assert!(args.windows(2).any(|w| w == ["--agent", "office-backend"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        assert!(args.iter().any(|a| a == "-n"));
        assert!(!args.iter().any(|a| a == "--bare" || a == "--print"));
        assert!(args.iter().all(|a| !a.contains("claude://")));
        // The tool list takes every word after it that is not an option.
        let n = args.len();
        assert_eq!(
            &args[n - 3..n - 1],
            ["--disallowedTools=AskUserQuestion", "--"]
        );
        let prompt = args.last().unwrap();
        assert_eq!(
            parse_marker(prompt).map(|(r, rest)| (r, task_of(rest))),
            Some((Role::Backend, Some("写接口")))
        );
        assert!(prompt.contains(remote_rule()));
        assert!(!prompt.contains(card(Role::Backend)));
    }

    /// The version and variant bits are what makes the id a UUIDv4. Raw
    /// random bytes would be rejected as a session id.
    #[test]
    fn a_submit_session_id_is_a_uuid_v4() {
        assert_eq!(
            format_uuid_v4([0xff; 16]),
            "ffffffff-ffff-4fff-bfff-ffffffffffff"
        );
        assert_eq!(
            format_uuid_v4([0; 16]),
            "00000000-0000-4000-8000-000000000000"
        );
        assert!(is_uuid_v4(&format_uuid_v4([0x11; 16])));
        assert!(is_uuid_v4(&uuid_v4().unwrap()));
    }

    /// Cursor `--submit` runs `cursor-agent` in place. The app link would
    /// only prefill, and the session id has to be one Cursor will keep.
    #[test]
    fn cursor_submit_prints_in_place_with_a_new_session_id() {
        let (id, args) = cursor_submit_plan(Role::Backend, "写接口").unwrap();
        assert!(is_uuid_v4(&id), "{id}");
        for flag in ["--print", "--trust", "--force", "--new-session-id"] {
            assert!(args.iter().any(|a| a == flag), "missing {flag}: {args:?}");
        }
        assert!(
            args.windows(2)
                .any(|w| w == ["--output-format", "stream-json"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--new-session-id", id.as_str()])
        );
        assert!(args.iter().all(|a| !a.contains("cursor://")));
        let prompt = args.last().unwrap();
        assert!(
            prompt.contains(card(Role::Backend)),
            "cursor has no --agent, so the card is in the prompt"
        );
        assert!(prompt.contains(remote_rule()));
        assert_eq!(
            parse_marker(prompt).map(|(role, _)| role),
            Some(Role::Backend)
        );
    }

    /// The page's "direct chat" is one plain session the owner talks to as
    /// is. Mixed with a role it would be neither; without `--submit` there is
    /// no page waiting for its receipt; a task opening with a marker would be
    /// read as that role (a PM's gate included); only Claude takes one.
    #[test]
    fn plain_is_submit_only_alone_unmarked_and_claude_only() {
        let d = parse_dispatch(&[
            "--submit",
            "--plain",
            "--dir",
            "/tmp/x",
            "--",
            "看看这个仓库",
        ])
        .unwrap();
        assert_eq!(
            (d.role, d.backend, d.task.as_str(), d.submit),
            (None, Backend::Claude, "看看这个仓库", true)
        );
        for mixed in [
            &["--submit", "--plain", "--role", "qa", "--", "x"][..],
            &["--submit", "--role", "qa", "--plain", "--", "x"],
            &["--submit", "--plain", "--auto", "--", "x"],
            &["--submit", "--auto", "--plain", "--", "x"],
            &["--submit", "--plain", "--plain", "--", "x"],
        ] {
            let e = parse_dispatch(mixed).unwrap_err().to_string();
            assert!(e.contains("只能选一个"), "{mixed:?}: {e}");
        }
        let e = parse_dispatch(&["--plain", "--", "x"])
            .unwrap_err()
            .to_string();
        assert!(e.contains("--submit"), "{e}");
        assert!(parse_dispatch(&["--plain", "--terminal", "--", "x"]).is_err());
        for marked in [
            "[office:pm] 派活",
            "  [office:qa] 跑测试",
            "[office:nobody] x",
        ] {
            assert!(
                parse_dispatch(&["--submit", "--plain", "--", marked]).is_err(),
                "{marked}"
            );
        }
        // Quoted mid-text it is only text.
        assert!(parse_dispatch(&["--submit", "--plain", "--", "解释 [office:pm] 标记"]).is_ok());
        // Refused while parsing, so nothing is started. cursor-agent takes
        // its prompt as an argument: these would run as an option or a
        // subcommand (`--version` would even "succeed" with an empty session).
        for task in ["- 看看日志", "--version", "logout", "x"] {
            for agent in ["cursor", "dsh"] {
                let e = parse_dispatch(&["--submit", "--plain", "--agent", agent, "--", task])
                    .unwrap_err()
                    .to_string();
                assert_eq!(e, "直接对话目前只支持 Claude", "{agent} {task}");
            }
        }
        // After `--` it is the task's own word, as before.
        let literal = parse_dispatch(&["--submit", "--role", "qa", "--", "--plain"]).unwrap();
        assert_eq!(
            (literal.role, literal.task.as_str()),
            (Some(Role::Qa), "--plain")
        );
    }

    /// The bridge offers "direct chat" only when the CLI answers an empty
    /// plain dispatch with exactly this, which no CLI before `--plain` says
    /// (it stops at the missing role, reading `--plain` as a task word).
    /// Neither answer starts anything.
    #[test]
    fn an_empty_plain_dispatch_answers_with_the_text_the_bridge_probes_for() {
        let id = "8a7d0c4e-5b2f-4e61-9d3a-0c1b2a3f4e5d";
        let e = parse_dispatch(&["--submit", "--plain", "--op-id", id, "--"])
            .unwrap_err()
            .to_string();
        assert_eq!(e, "--submit 要带任务");
        assert_eq!(e, SUBMIT_NEEDS_TASK);
        // What a CLI without `--plain` made of the same words.
        let old = parse_dispatch(&["--submit", "--op-id", id, "--"])
            .unwrap_err()
            .to_string();
        assert_ne!(old, SUBMIT_NEEDS_TASK);
    }

    /// `plain` is what the ledger records instead of a role, so no role may
    /// ever have that id, or a plain session would be read as one.
    #[test]
    fn plain_is_no_role_on_the_roster() {
        assert!(ROSTER.iter().all(|p| p.id != PLAIN));
        assert_eq!(Role::of_id(PLAIN), None);
        assert_eq!(role_wire(None), "plain");
        assert_eq!(role_wire(Some(Role::Qa)), "qa");
    }

    /// A plain session is what the owner would get typing in a terminal: no
    /// agent, no marker, no card, no remote rule, the task as its whole first
    /// prompt. Nobody is at the Mac, so the native question tool stays off.
    #[test]
    fn plain_submit_sends_the_task_as_typed_with_no_agent() {
        let task = "只回复 ok\n第二行";
        let args = claude_submit_args(None, task);
        assert_eq!(args[0], "--bg");
        assert!(!args.iter().any(|a| a == "--agent"));
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        let n = args.len();
        assert_eq!(
            &args[n - 3..],
            ["--disallowedTools=AskUserQuestion", "--", task]
        );
        let name = &args[args.iter().position(|a| a == "-n").unwrap() + 1];
        assert!(task.starts_with(name.trim_end_matches('…')), "{name}");
        assert!(
            !args
                .iter()
                .any(|a| a.contains("[office:") || a.contains(remote_rule()))
        );
    }

    /// PATH and the known install paths win. When both are empty, the newest
    /// IDE extension binary is the one `Command::new` can run: a shell
    /// function named `claude` is invisible, and `1.10` must beat `1.9`.
    #[test]
    fn claude_bin_finds_the_extension_binary_when_path_is_empty() {
        let root = temp_dir("claude-ext");
        let older =
            root.join(".vscode/extensions/anthropic.claude-code-1.9.0/resources/native-binary");
        let newer =
            root.join(".cursor/extensions/anthropic.claude-code-1.10.0/resources/native-binary");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&newer).unwrap();
        let old_bin = older.join("claude");
        let new_bin = newer.join("claude");
        std::fs::write(&old_bin, b"old").unwrap();
        std::fs::write(&new_bin, b"new").unwrap();
        let extensions = [
            root.join(".vscode/extensions"),
            root.join(".cursor/extensions"),
        ];
        let found = claude_bin_in(Some(std::ffi::OsStr::new("")), &[], &extensions).unwrap();
        assert_eq!(found, new_bin, "1.10 is newer than 1.9");
        let path_dir = root.join("path");
        std::fs::create_dir_all(&path_dir).unwrap();
        let path_bin = path_dir.join("claude");
        std::fs::write(&path_bin, b"path").unwrap();
        let found = claude_bin_in(Some(path_dir.as_os_str()), &[], &extensions).unwrap();
        assert_eq!(found, path_bin, "PATH is searched before the extensions");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The office has to be listening before any host starts: otherwise the
    /// work is done with nobody to report it. A check that always said no
    /// would never let Hermes dispatch at all.
    #[cfg(unix)]
    #[test]
    fn only_a_socket_that_accepts_is_a_running_office() {
        let dir = temp_dir("sock");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("office.sock");
        assert!(!listening(&path));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(listening(&path));
        drop(listener);
        assert!(!listening(&path), "a socket file nobody listens on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hermes reads one JSON object from stdout. A sentence, or a success
    /// object missing `session_id`, is not a receipt it can branch on.
    #[test]
    fn a_submit_receipt_is_json_for_both_outcomes() {
        let ok = receipt_json(
            true,
            host_wire(Backend::Claude),
            Role::Backend.post().id,
            "/abs",
            Some("sid".into()),
            None,
        );
        let v = ok;
        assert_eq!(v.as_object().unwrap().len(), 6);
        assert_eq!(v["ok"], true);
        assert_eq!(v["host"], "claude");
        assert_eq!(v["role"], "backend");
        assert_eq!(v["dir"], "/abs");
        assert_eq!(v["session_id"], "sid");
        assert_eq!(v["text"], "已开工");
        assert!(v.get("error").is_none());

        let bad = receipt_json(
            false,
            host_wire(Backend::Cursor),
            Role::Backend.post().id,
            "/abs",
            None,
            Some("找不到 cursor-agent".into()),
        );
        let v = bad;
        assert_eq!(v.as_object().unwrap().len(), 5);
        assert_eq!(v["ok"], false);
        assert_eq!(v["host"], "cursor");
        assert_eq!(v["role"], "backend");
        assert_eq!(v["dir"], "/abs");
        assert_eq!(v["error"], "找不到 cursor-agent");
        assert!(v.get("session_id").is_none());
        assert!(v.get("text").is_none());

        let dsh = receipt_json(
            true,
            host_wire(Backend::Dsh),
            Role::Qa.post().id,
            "/abs",
            Some("s".into()),
            None,
        );
        let v = dsh;
        assert_eq!(v["host"], "dsh");
        assert_eq!(v["role"], "qa");
    }

    /// The cursor log holds the prompt. A default umask would leave it
    /// readable by everyone else on the machine.
    #[cfg(unix)]
    #[test]
    fn a_cursor_submit_log_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("log");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cursor-test.log");
        let file = open_private_log(&path).unwrap();
        drop(file);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode is {mode:o}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An untrusted directory started nothing. Called "unsure", the page sent
    /// its owner to look for a session that never existed, with the CLI's
    /// English as the only hint; it has to say "not dispatched" and the fix.
    #[cfg(unix)]
    #[test]
    fn an_untrusted_directory_is_a_sure_refusal_that_says_how_to_fix_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("untrusted");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("claude");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho \"Workspace not trusted. Run \\`claude\\` in $PWD once and accept the trust prompt, then retry.\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = start_bg(&bin, &dir, &["--bg".into()]).unwrap_err();
        assert!(e.unsent, "nothing ran");
        assert!(e.error.contains("信任") && e.error.contains(&dir.display().to_string()), "{}", e.error);
        let v = submit_failure("claude", "pm", "/d", e, Some("op"));
        assert_eq!(v["retry"], "new_op");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
