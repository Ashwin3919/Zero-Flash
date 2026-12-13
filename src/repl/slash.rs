//! Slash commands: one registry (`COMMANDS`) that help, Tab completion, the input menu and dispatch all read,
//! and one small handler per command.

use super::mentions::{copy_to_clipboard, expand_tilde};
use super::{editor, view_session, Repl};
use crate::commands;
use crate::session::Meta;
use crate::ui::Theme;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What the chat does after a command.
#[derive(Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Quit,
}

use Flow::Continue;

type Handler = fn(&mut Repl, &str) -> Result<Flow>;

pub struct Command {
    pub name: &'static str,
    /// Other names that run it. Only `listed` aliases are offered by completion.
    pub aliases: &'static [&'static str],
    pub listed: &'static [&'static str],
    pub group: &'static str,
    pub about: &'static str,
    /// Words offered after the command by completion.
    pub args: &'static [&'static str],
    /// The choices a bare `/command` offers in a picker (the interface only); None: run it as typed.
    pick: Option<Chooser>,
    run: Handler,
}

/// The options of a bare command: shown in a picker; the chosen value is passed to the handler as its argument.
pub struct Choices {
    pub title: String,
    /// (value passed to the handler, label shown)
    pub items: Vec<(String, String)>,
    /// The value in effect now: selected first and marked.
    pub current: Option<String>,
}

type Chooser = fn(&Repl) -> Option<Choices>;

const fn cmd(group: &'static str, name: &'static str, about: &'static str, run: Handler) -> Command {
    Command { name, aliases: &[], listed: &[], group, about, args: &[], pick: None, run }
}

impl Command {
    const fn aka(mut self, aliases: &'static [&'static str]) -> Command {
        self.aliases = aliases;
        self
    }
    /// Aliases offered by completion as well.
    const fn listed(mut self, aliases: &'static [&'static str]) -> Command {
        self.listed = aliases;
        self
    }
    const fn args(mut self, args: &'static [&'static str]) -> Command {
        self.args = args;
        self
    }
    /// A bare `/command` opens a picker of these choices.
    const fn pick(mut self, chooser: Chooser) -> Command {
        self.pick = Some(chooser);
        self
    }
}

pub const GROUPS: &[&str] = &["Conversation", "Agents", "Project", "Session", "Model", "Setup"];

pub const COMMANDS: &[Command] = &[
    // Conversation
    cmd("Conversation", "/diff", "file changes since your last message (/diff all: since the first; /diff PATH: one file)", diff).args(&["all"]),
    cmd("Conversation", "/undo", "put the files back as they were before your last message", undo),
    cmd("Conversation", "/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)", copy).args(&["code", "2", "3"]),
    cmd("Conversation", "/fork", "copy this conversation into a new session and go on there (also /branch)", fork).aka(&["/branch"]).listed(&["/branch"]),
    cmd("Conversation", "/btw", "a side question: answered right away, even while a turn runs; not added to the conversation", btw),
    cmd("Conversation", "/rewind", "go back to before one of your messages: the conversation, the files, or both (also /checkpoint)", rewind).aka(&["/checkpoint"]).pick(pick_rewind),
    cmd("Conversation", "/compact", "summarize older messages now (/compact FOCUS steers the summary)", compact),
    cmd("Conversation", "/context", "what fills the context, by kind (/context edit: open the transcript in $EDITOR)", context).args(&["edit"]),
    cmd("Conversation", "/recap", "a one-line summary of this session", recap),
    cmd("Conversation", "/focus", "hide tool details: your messages and the answers only (again: show them)", focus),
    cmd("Conversation", "/thinking", "show the model's reasoning as it streams, or leave it out", thinking).args(&["on", "off"]).pick(pick_thinking),
    cmd("Conversation", "/export", "save this session as a web page (or Markdown: /export notes.md)", export),
    cmd("Conversation", "/plan", "plan first: the model looks around read-only and proposes steps; you approve before it acts", plan),
    cmd("Conversation", "/goal", "a standing goal: it keeps working until the goal is met (/goal clear)", goal).args(&["clear"]),
    // Agents
    cmd("Agents", "/subtask", "a helper agent works on TASK in the background; its answer comes back here (--write to let it edit)", subtask).args(&["--write"]),
    cmd("Agents", "/tasks", "helper agents of this session: running and finished (also /bashes)", tasks).aka(&["/bashes"]),
    cmd("Agents", "/enter", "open a helper agent's session: watch it live and message it; esc comes back (also /agents)", enter).aka(&["/agents", "/open"]).pick(pick_enter),
    // Project
    cmd("Project", "/init", "write or improve AGENTS.md: how to build, test and work in this repository", init),
    cmd("Project", "/commit", "commit the changes with a message the model writes (/commit HINT to steer it)", commit),
    cmd("Project", "/pr", "push the branch and open a pull request with gh (asks before pushing)", pr),
    cmd("Project", "/review", "review the current changes for bugs (read-only; /review PATH|BRANCH)", review),
    cmd("Project", "/security-review", "review the current changes for security problems (read-only)", security_review),
    cmd("Project", "/memory", "edit AGENTS.md: this project's (default) or yours (/memory user)", memory).args(&["project", "user"]).pick(pick_memory),
    cmd("Project", "/add-dir", "another folder the model may work in (and write to, with a sandbox)", add_dir),
    cmd("Project", "/cd", "move this session to another folder, keeping the conversation", cd),
    // Session
    cmd("Session", "/new", "start a new session in this directory (also /clear)", new).aka(&["/clear", "/reset"]).listed(&["/clear"]),
    cmd("Session", "/resume", "switch to an earlier session (/resume ID; no ID lists this folder's)", resume).aka(&["/continue"]).pick(pick_resume),
    cmd("Session", "/rename", "give this session a title", rename),
    cmd("Session", "/status", "model, key, context and cost of this session", status),
    cmd("Session", "/session", "where this session is saved", session),
    cmd("Session", "/config", "set up your defaults: service, key, main/backup/cheap models (/config show · /config KEY=VALUE for this session)", config).aka(&["/settings"]),
    cmd("Session", "/quit", "leave (Ctrl+X or Ctrl+D also work; also /exit)", quit).aka(&["/exit", "/q"]).listed(&["/exit"]),
    // Model
    cmd("Model", "/model", "switch the model: pick from what the service offers (↑↓, type to filter), or /model NAME", model).pick(pick_model),
    cmd("Model", "/effort", "reasoning effort: low | medium | high | xhigh | max | none", effort).args(EFFORTS).pick(pick_effort),
    cmd("Model", "/usage", "this session's tokens and cost", status).aka(&["/cost", "/stats"]),
    cmd("Model", "/chores", "the cheaper model for compaction, /commit and subagents (/chores MODEL, /chores off)", chores).pick(pick_chores),
    // Setup
    cmd("Setup", "/permissions", "which commands ask first: auto | ask | yolo; and what is always allowed here", permissions).args(PERMISSION_MODES).pick(pick_permissions),
    cmd("Setup", "/sandbox", "run bash in a sandbox: off | workspace-write | read-only [network on|off]", sandbox).args(&["off", "workspace-write", "read-only"]).pick(pick_sandbox),
    cmd("Setup", "/mcp", "your MCP servers and their tools", mcp),
    cmd("Setup", "/hooks", "your hooks", hooks),
    cmd("Setup", "/doctor", "check the setup: config, key, tools, folders", doctor),
    cmd("Setup", "/skills", "the skills a new session here is told about", skills),
    cmd("Setup", "/theme", "dark, light or mono colours", theme).args(&["dark", "light", "mono"]).pick(pick_theme),
    cmd("Setup", "/vim", "vim keys in the input, or back to the usual ones", vim),
    cmd("Setup", "/help", "commands and keys", help).aka(&["/?", "/keybindings", "/keys"]),
];

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "none"];
const PERMISSION_MODES: &[&str] = &["auto", "ask", "yolo"];

/// The command a typed name (or alias) runs.
pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name || c.aliases.contains(&name))
}

/// Names offered by completion, sorted: every command and its listed aliases.
pub fn completion_names() -> Vec<&'static str> {
    let mut v: Vec<&str> = COMMANDS.iter().flat_map(|c| std::iter::once(c.name).chain(c.listed.iter().copied())).collect();
    v.sort();
    v
}

pub fn about(name: &str) -> &'static str {
    find(name).map(|c| c.about).unwrap_or("")
}

pub fn args_for(name: &str) -> &'static [&'static str] {
    find(name).map(|c| c.args).unwrap_or(&[])
}

impl Repl {
    /// Run one `/command ARGS` line.
    pub(super) fn command(&mut self, line: &str) -> Result<Flow> {
        let (name, arg) = line.split_once(char::is_whitespace).map(|(c, a)| (c, a.trim())).unwrap_or((line, ""));
        let c = find(name).ok_or_else(|| anyhow!("unknown command {name}; /help lists them"))?;
        if arg.is_empty() && crate::tui::active() {
            if let Some(choices) = c.pick.and_then(|f| f(self)) {
                let labels: Vec<String> = choices.items.iter().map(|(_, l)| l.clone()).collect();
                let at = choices.current.as_ref().and_then(|v| choices.items.iter().position(|(x, _)| x == v));
                let Some(i) = crate::tui::pick(&choices.title, &labels, at, at) else { return Ok(Continue) };
                let value = choices.items[i].0.clone();
                return (c.run)(self, &value);
            }
        }
        (c.run)(self, arg)
    }

    /// Run a turn with commands confined to a read-only sandbox.
    fn read_only_turn(&mut self, text: &str) -> Result<String> {
        self.agent.set_plan_mode(true);
        let r = self.turn(text);
        self.agent.set_plan_mode(false);
        r
    }

    /// Open a file in $VISUAL / $EDITOR, pausing the interface meanwhile.
    fn edit_file(&self, file: &Path) -> Result<std::process::ExitStatus> {
        let paused = crate::tui::active().then(crate::tui::suspend);
        let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
        let st = std::process::Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(file).status();
        if let Some(dir) = paused {
            crate::tui::resume(dir);
        }
        Ok(st?)
    }

    fn set_and_save(&mut self, key: &str, value: Value) -> Result<()> {
        self.agent.cfg.set(key, value);
        self.agent.save_config()
    }
}

/// " Guidance from the person: ARG." when an argument was given.
fn guidance(arg: &str) -> String {
    if arg.is_empty() { String::new() } else { format!(" Guidance from the person: {arg}.") }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn resolve_dir(arg: &str) -> Result<PathBuf> {
    std::fs::canonicalize(expand_tilde(arg)).map_err(|e| anyhow!("{arg}: {e}"))
}

// ---- Conversation ---------------------------------------------------------------------------------------------- //

fn diff(r: &mut Repl, arg: &str) -> Result<Flow> {
    let snaps = crate::snapshots::Snapshots::open(&r.agent.cfg.workdir(), &r.agent.session.dir)?;
    let entries = snaps.entries();
    let base = if arg == "all" { entries.first() } else { entries.last() };
    let Some(base) = base else {
        r.say("no checkpoint yet: one is taken before each message");
        return Ok(Continue);
    };
    let path = (!arg.is_empty() && arg != "all").then_some(arg);
    let diff = snaps.diff_since(base["commit"].as_str().unwrap_or(""), path)?;
    if diff.trim().is_empty() {
        r.say("no file changes");
    }
    let ui = &r.agent.ui;
    for l in diff.lines() {
        let painted = if l.starts_with('+') && !l.starts_with("+++") {
            ui.accent(l)
        } else if l.starts_with('-') && !l.starts_with("---") {
            ui.warn(l)
        } else {
            ui.dim(l)
        };
        crate::out!("{painted}");
    }
    Ok(Continue)
}

fn undo(r: &mut Repl, _: &str) -> Result<Flow> {
    let snaps = crate::snapshots::Snapshots::open(&r.agent.cfg.workdir(), &r.agent.session.dir)?;
    loop {
        let Some(last) = snaps.entries().last().cloned() else {
            r.say("nothing to undo in this session");
            return Ok(Continue);
        };
        let commit = last["commit"].as_str().unwrap_or("").to_string();
        let label = last["label"].as_str().unwrap_or("").to_string();
        let changes = snaps.changes_since(&commit)?;
        if changes.is_empty() {
            snaps.drop_last()?;
            r.say(&format!("no file changes since before “{label}”; looking one message further back"));
            continue;
        }
        crate::out!("Restore the files to how they were before “{label}”:");
        for c in changes.iter().take(30) {
            let what = match c.status {
                'A' => "remove (added)",
                'D' => "restore (deleted)",
                _ => "restore",
            };
            crate::out!("  {}{}", r.agent.ui.dim(&format!("{what:<18}")), c.path);
        }
        if changes.len() > 30 {
            r.say(&format!("  … {} more", changes.len() - 30));
        }
        if r.confirm("Undo these changes?") {
            let n = snaps.restore(&commit, &changes)?;
            snaps.drop_last()?;
            r.agent.session.journal("undo", json!({"files": n, "label": label}));
            r.say(&format!("restored {n} file(s); the conversation is unchanged (tell the model if it matters)"));
        } else {
            r.say("kept");
        }
        return Ok(Continue);
    }
}

/// The first fenced code block of a reply, without its info string.
fn first_code_block(text: &str) -> Option<String> {
    let block = text.split("```").nth(1)?;
    Some(block.split_once('\n').map(|(_, rest)| rest).unwrap_or(block).to_string())
}

fn copy(r: &mut Repl, arg: &str) -> Result<Flow> {
    let replies = r.agent.replies();
    let (n, code) = match arg {
        "code" => (0, true),
        a => (a.parse::<usize>().unwrap_or(1).saturating_sub(1), false),
    };
    let Some(text) = replies.get(n) else {
        r.say("no reply to copy");
        return Ok(Continue);
    };
    let text = if code { first_code_block(text).ok_or_else(|| anyhow!("that reply has no code block"))? } else { text.clone() };
    if copy_to_clipboard(&text) {
        r.say(&format!("copied {} characters", text.chars().count()));
    } else {
        crate::out!("{text}");
        r.say("no clipboard tool found (pbcopy, wl-copy, xclip); printed instead");
    }
    Ok(Continue)
}

fn fork(r: &mut Repl, _: &str) -> Result<Flow> {
    let d = commands::sessions_dir().join(crate::session::new_session_id());
    std::fs::create_dir_all(d.join(".state"))?;
    for f in ["transcript.json", "config.json", "prompt.md", "task.md"] {
        let _ = std::fs::copy(r.agent.session.dir.join(f), d.join(f));
    }
    let mut m = r.agent.session.meta_snapshot();
    m.insert(Meta::SessionId.key().into(), json!(crate::session::new_session_id()));
    m.insert(Meta::ForkedFrom.key().into(), json!(r.agent.session.dir.display().to_string()));
    crate::session::write_json(&d.join(".state/meta.json"), &Value::Object(m))?;
    let from = file_name(&r.agent.session.dir);
    r.switch_to(&d, true)?;
    r.say(&format!("forked {from} → {} (the original is unchanged)", file_name(&d)));
    Ok(Continue)
}

fn side_question(r: &mut Repl, q: &str) {
    let was_focus = r.agent.ui.focus;
    if let Err(e) = r.side(q) {
        crate::out!("{}", r.agent.ui.warn(&e));
    }
    r.agent.ui.focus = was_focus;
    r.say("(side answer: not added to the conversation)");
}

fn btw(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() {
        bail!("usage: /btw QUESTION");
    }
    side_question(r, arg);
    Ok(Continue)
}

fn recap(r: &mut Repl, _: &str) -> Result<Flow> {
    side_question(r, "Summarize this whole session in one line: what was asked, what was done, what is open.");
    Ok(Continue)
}

fn rewind(r: &mut Repl, arg: &str) -> Result<Flow> {
    r.rewind(arg)?;
    Ok(Continue)
}

fn compact(r: &mut Repl, arg: &str) -> Result<Flow> {
    let before = r.agent.context_tokens();
    match r.agent.compact_with(true, (!arg.is_empty()).then_some(arg)) {
        Ok(true) => r.say(&format!(
            "compacted: about {} -> {} tokens",
            crate::meter::commas(before),
            crate::meter::commas(r.agent.context_tokens())
        )),
        Ok(false) => r.say("nothing to compact yet (the recent messages are all kept)"),
        Err(_) => r.say("stopped"),
    }
    if crate::tui::active() {
        crate::tui::set_stats(r.agent.tui_stats());
    }
    Ok(Continue)
}

fn context(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg != "edit" {
        r.context_view();
        return Ok(Continue);
    }
    r.agent.save()?;
    if r.edit_file(&r.agent.session.transcript_path())?.success() {
        let before = r.agent.items().len();
        r.agent.adopt_edits("between turns");
        r.say(&format!("transcript: {before} -> {} items (sent as edited next turn)", r.agent.items().len()));
    }
    Ok(Continue)
}

fn focus(r: &mut Repl, _: &str) -> Result<Flow> {
    r.agent.ui.focus = !r.agent.ui.focus;
    r.say(if r.agent.ui.focus { "focus view: tool details hidden (/focus shows them again)" } else { "tool details shown" });
    Ok(Continue)
}

fn thinking(r: &mut Repl, arg: &str) -> Result<Flow> {
    let on = match arg {
        "on" | "full" | "show" => true,
        "off" | "hide" => false,
        _ => !r.agent.ui.show_thinking,
    };
    r.agent.ui.show_thinking = on;
    crate::config::save_setting("show_thinking", json!(on))?;
    r.say(if on { "reasoning is shown as it streams" } else { "reasoning is left out" });
    Ok(Continue)
}

fn export(r: &mut Repl, arg: &str) -> Result<Flow> {
    let out = if arg.is_empty() { PathBuf::from(format!("{}.html", file_name(&r.agent.session.dir))) } else { PathBuf::from(arg) };
    r.agent.save()?;
    commands::export(&r.agent.session.dir, &out)?;
    r.say(&format!("saved {}", out.display()));
    Ok(Continue)
}

fn plan(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() {
        bail!("usage: /plan TASK — the model investigates read-only and proposes a plan before acting");
    }
    r.read_only_turn(&format!(
        "[plan mode] Plan this task before doing it: {arg}\n\nInvestigate as much as you need, \
but do not change anything: your commands run in a read-only sandbox this turn. Reply with a short numbered plan (the files \
to change and how to verify), and any question you need answered first."
    ))?;
    if r.confirm("Carry out this plan?") {
        r.turn("Go ahead and carry out the plan above, then verify it as planned.")?;
    } else {
        r.say("not carried out; say what to change, or /plan again");
    }
    Ok(Continue)
}

fn goal(r: &mut Repl, arg: &str) -> Result<Flow> {
    match arg {
        "" => {
            let msg = match r.agent.session.str(Meta::Goal) {
                Some(g) => format!("goal: {g}  (/goal clear removes it)"),
                None => "no goal; /goal CONDITION sets one".into(),
            };
            r.say(&msg);
        }
        "clear" | "off" => {
            r.agent.session.remove(Meta::Goal);
            r.agent.session.save_meta()?;
            r.agent.queue_note("[harness] the person cleared the standing goal.");
            r.say("goal cleared");
        }
        g => {
            r.agent.session.set(Meta::Goal, json!(g));
            r.agent.session.save_meta()?;
            r.say(&format!("goal set: {g}"));
            r.goal_turns(g)?;
        }
    }
    Ok(Continue)
}

// ---- Agents ---------------------------------------------------------------------------------------------------- //

fn subtask(r: &mut Repl, arg: &str) -> Result<Flow> {
    let write = arg.starts_with("--write");
    let task = arg.trim_start_matches("--write").trim();
    if task.is_empty() {
        bail!("usage: /subtask [--write] TASK");
    }
    r.start_subtask(task, write)?;
    Ok(Continue)
}

fn tasks(r: &mut Repl, _: &str) -> Result<Flow> {
    r.tasks_view();
    Ok(Continue)
}

fn enter(r: &mut Repl, arg: &str) -> Result<Flow> {
    let list = r.helper_sessions();
    if list.is_empty() {
        r.say("no helper agents in this session yet");
        return Ok(Continue);
    }
    let Ok(n) = arg.parse::<usize>() else {
        for (k, (dir, label)) in list.iter().enumerate() {
            crate::out!("  {}  {label}  {}", r.agent.ui.accent(&format!("{:>2}", k + 1)), r.agent.ui.dim(&file_name(Path::new(dir))));
        }
        r.say("/enter N opens one (while they run: ↓ selects a row, ⏎ opens it)");
        return Ok(Continue);
    };
    let (dir, _) = list.get(n.wrapping_sub(1)).cloned().ok_or_else(|| anyhow!("pick 1..{}", list.len()))?;
    if crate::tui::active() {
        view_session(Path::new(&dir), None);
    } else {
        r.say(&format!("open it in the interface, or continue it as a chat: /resume {}", file_name(Path::new(&dir))));
    }
    Ok(Continue)
}

// ---- Project --------------------------------------------------------------------------------------------------- //

fn init(r: &mut Repl, _: &str) -> Result<Flow> {
    r.turn(
        "Read this repository and write AGENTS.md at its root (improve it if it exists): what the project is, \
how to install, build, run and test it (exact commands, which you should try), the layout of the main folders, and conventions \
a coding agent must follow here. Keep it under 150 lines, facts only, no filler. Reply with a short summary of what you wrote.",
    )?;
    Ok(Continue)
}

/// A chore: the cheaper chore_model for this one turn, if one is set.
fn commit(r: &mut Repl, arg: &str) -> Result<Flow> {
    let main = r.agent.cfg.model();
    if let Some(c) = r.agent.cfg.str("chore_model") {
        r.agent.cfg.set("model", json!(c));
        r.say(&format!("using the chore model {c}"));
    }
    let result = r.turn(&format!(
        "Commit the current changes in this git repository. Look at `git status` and `git diff` (staged \
and unstaged) first. Stage what belongs together (not build output, secrets or unrelated files), write a concise commit message \
in the style of this repository's recent `git log`, and commit. Do not push. Reply with the commit's hash and message.{}",
        guidance(arg)
    ));
    r.agent.cfg.set("model", json!(main));
    result?;
    Ok(Continue)
}

fn pr(r: &mut Repl, arg: &str) -> Result<Flow> {
    r.turn(&format!(
        "Open a pull request for the current branch with the gh CLI. If there are uncommitted changes, \
commit them first. If the branch is the default branch, create a new descriptively named branch. Push it and run `gh pr create` \
with a clear title and a body that summarizes the change and how it was tested. Reply with the pull request's URL.{}",
        guidance(arg)
    ))?;
    Ok(Continue)
}

fn review_for(r: &mut Repl, arg: &str, what: &str) -> Result<Flow> {
    let target = if arg.is_empty() { "the uncommitted changes (`git diff HEAD` and untracked files)".to_string() } else { format!("`{arg}`") };
    r.read_only_turn(&format!(
        "Review {target} in this repository for {what}. Read the surrounding code where needed. \
Report only real findings, most severe first, each with file:line, what goes wrong and a concrete failing scenario; say \
plainly if there are none. No style comments. Do not change any files: your commands run read-only this turn."
    ))?;
    Ok(Continue)
}

fn review(r: &mut Repl, arg: &str) -> Result<Flow> {
    review_for(r, arg, "correctness bugs: wrong logic, unhandled cases, broken error handling, races, resource leaks, API misuse")
}

fn security_review(r: &mut Repl, arg: &str) -> Result<Flow> {
    review_for(r, arg, "security problems: injection, path traversal, unsafe deserialization, secrets in code, missing authorization, unsafe defaults")
}

/// The instructions file /memory edits: the user's, or the repository's (CLAUDE.md when only that exists).
fn memory_file(workdir: &Path, user: bool) -> PathBuf {
    if user {
        return crate::config::flash_home().join("AGENTS.md");
    }
    let root = std::process::Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| workdir.to_path_buf());
    if root.join("CLAUDE.md").exists() && !root.join("AGENTS.md").exists() { root.join("CLAUDE.md") } else { root.join("AGENTS.md") }
}

fn memory(r: &mut Repl, arg: &str) -> Result<Flow> {
    let file = memory_file(&r.agent.cfg.workdir(), arg == "user");
    let before = std::fs::read_to_string(&file).unwrap_or_default();
    r.edit_file(&file)?;
    let after = std::fs::read_to_string(&file).unwrap_or_default();
    if after == before {
        r.say("no changes");
        return Ok(Continue);
    }
    let shown: String = after.chars().take(20000).collect();
    r.agent.queue_note(&format!("[harness] the person updated {}; it now reads:\n{shown}", file.display()));
    r.say(&format!("saved {} · the model gets the new text with your next message", file.display()));
    Ok(Continue)
}

fn add_dir(r: &mut Repl, arg: &str) -> Result<Flow> {
    let mut dirs = r.agent.cfg.get("extra_dirs").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    if arg.is_empty() {
        let names: Vec<&str> = dirs.iter().filter_map(|d| d.as_str()).collect();
        r.say(&if names.is_empty() { "no extra folders; /add-dir PATH adds one".into() } else { format!("extra folders: {}", names.join(", ")) });
        return Ok(Continue);
    }
    let p = resolve_dir(arg)?;
    let entry = json!(p.display().to_string());
    if !dirs.contains(&entry) {
        dirs.push(entry);
    }
    r.set_and_save("extra_dirs", Value::Array(dirs))?;
    r.agent.queue_note(&format!("[harness] the person added the folder {} to this session: you may read and change files there.", p.display()));
    r.say(&format!("added {} (writable in the workspace sandbox too)", p.display()));
    Ok(Continue)
}

fn cd(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() {
        bail!("usage: /cd PATH");
    }
    let p = resolve_dir(arg)?;
    if !p.is_dir() {
        bail!("{} is not a folder", p.display());
    }
    r.set_and_save("workdir", json!(p.display().to_string()))?;
    r.agent.queue_note(&format!("[harness] the person moved this session to the folder {}: your commands now run there.", p.display()));
    r.say(&format!("now working in {}", p.display()));
    Ok(Continue)
}

// ---- Session --------------------------------------------------------------------------------------------------- //

fn new(r: &mut Repl, _: &str) -> Result<Flow> {
    let d = commands::sessions_dir().join(crate::session::new_session_id());
    r.switch_to(&d, false)?;
    r.say("new session");
    Ok(Continue)
}

fn resume(r: &mut Repl, arg: &str) -> Result<Flow> {
    if !arg.is_empty() {
        let d = commands::find_session(arg)?;
        r.switch_to(&d, true)?;
        r.say(&format!("resumed “{}” ({} items)", commands::title(&d), r.agent.items().len()));
        return Ok(Continue);
    }
    let here = r.agent.cfg.workdir().display().to_string();
    let list: Vec<PathBuf> = commands::all_sessions()
        .into_iter()
        .filter(|d| commands::workdir_of(d) == here && *d != r.agent.session.dir && !commands::is_sub(d))
        .take(20)
        .collect();
    if list.is_empty() {
        r.say("no other sessions in this folder");
    }
    for d in list {
        r.say(&commands::session_line(&d));
    }
    r.say("/resume ID switches to one");
    Ok(Continue)
}

fn rename(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() {
        bail!("usage: /rename TITLE");
    }
    r.agent.session.set(Meta::Title, json!(arg));
    r.agent.session.save_meta()?;
    r.say(&format!("renamed to “{arg}”"));
    Ok(Continue)
}

fn status(r: &mut Repl, _: &str) -> Result<Flow> {
    use crate::meter::commas;
    let a = &r.agent;
    let key = crate::provider::key_env(&a.cfg, crate::provider::get(a.provider_name())?.as_ref());
    let key_state = match key {
        Some(k) => format!("{k} {}", crate::provider::key_state(&k)),
        None => "none".into(),
    };
    let m = &a.session;
    let window = a.window().map(|w| format!(" of {}", commas(w))).unwrap_or_default();
    let report = [
        format!("session   {} ({})", commands::title(&m.dir), file_name(&m.dir)),
        format!("model     {} via {} · effort {}", a.cfg.model(), a.provider_name(), a.cfg.str("reasoning_effort").unwrap_or_default()),
        format!("key       {key_state}"),
        format!("context   {} tokens{window}", commas(a.context_tokens())),
        format!(
            "tokens    in {} (cached {}) · out {} (reasoning {})",
            commas(m.n(Meta::InputTokens)),
            commas(m.n(Meta::CachedTokens)),
            commas(m.n(Meta::OutputTokens)),
            commas(m.n(Meta::ReasoningTokens))
        ),
        format!("calls     {} model · {} tool", m.n(Meta::ModelCalls), m.n(Meta::ToolCalls)),
        format!("cost      {}", crate::app::cost_text(a)),
        format!("elapsed   {:.1} min", (crate::session::now() - m.f(Meta::T0)) / 60.0),
    ]
    .join("\n");
    crate::out!("{}", a.ui.dim(&report));
    if m.n(Meta::Subagents) > 0 {
        r.say(&format!(
            "subagents {} · in {} out {} (included above)",
            m.n(Meta::Subagents),
            commas(m.n(Meta::SubagentInputTokens)),
            commas(m.n(Meta::SubagentOutputTokens))
        ));
    }
    Ok(Continue)
}

fn session(r: &mut Repl, _: &str) -> Result<Flow> {
    r.say(&r.agent.session.dir.display().to_string());
    Ok(Continue)
}

fn config(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() && crate::tui::active() {
        return setup_here(r);
    }
    let arg = if arg == "show" { "" } else { arg };
    if let Some((k, v)) = arg.split_once('=') {
        let (k, v) = (k.trim(), v.trim());
        let val: Value = serde_json::from_str(v).unwrap_or_else(|_| json!(v));
        r.set_and_save(k, val.clone())?;
        r.say(&format!("{k} = {val} (this session; ~/.flash/config.json for every new one)"));
        if ["provider", "api_base", "api_key_env"].contains(&k) {
            r.say("the service changes take effect in a /new session");
        }
        return Ok(Continue);
    }
    for (k, v) in r.agent.cfg.entries().into_iter().filter(|(k, _)| arg.is_empty() || k.contains(arg)) {
        crate::out!("  {}{}", r.agent.ui.accent(&format!("{k:<24}")), v);
    }
    r.say("/config KEY=VALUE changes one for this session · /config alone sets up your defaults");
    Ok(Continue)
}

/// /config: the setup steps; the new defaults also apply to this session where they can (same service).
fn setup_here(r: &mut Repl) -> Result<Flow> {
    let Some(c) = crate::setup::run(false)? else {
        r.say("setup cancelled; nothing changed");
        return Ok(Continue);
    };
    let same = r.agent.provider_name() == c.provider && r.agent.cfg.str("api_base") == c.api_base;
    if same {
        if c.model != r.agent.cfg.model() {
            r.agent.switch_model(&c.model, None)?;
        }
        r.set_and_save("backup_model", c.backup.clone().map(Value::from).unwrap_or(Value::Null))?;
        r.set_and_save("chore_model", c.cheap.clone().map(Value::from).unwrap_or(Value::Null))?;
        r.say("saved as your defaults, and in use in this session now");
    } else {
        r.say("saved as your defaults · the new service is used from the next session: /new starts one");
    }
    Ok(Continue)
}

fn quit(_: &mut Repl, _: &str) -> Result<Flow> {
    Ok(Flow::Quit)
}

// ---- Model ----------------------------------------------------------------------------------------------------- //

/// The model id a typed name means: an exact id, else the one id containing it (case-insensitive).
fn match_model(ids: &[String], name: &str) -> Result<String> {
    if ids.iter().any(|i| i == name) {
        return Ok(name.to_string());
    }
    let needle = name.to_lowercase();
    let found: Vec<&String> = ids.iter().filter(|i| i.to_lowercase().contains(&needle)).collect();
    match found.len() {
        0 => Ok(name.to_string()),
        1 => Ok(found[0].clone()),
        n => bail!("{n} models match: {}", found.iter().take(8).map(|s| s.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

fn model(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() {
        let ids = commands::list_models(&r.agent.cfg)?;
        for id in ids.iter().take(300) {
            let mark = if *id == r.agent.cfg.model() { "  ← now" } else { "" };
            crate::out!("  {id}{}", r.agent.ui.dim(mark));
        }
        r.say(&format!("{} models · /model NAME switches (a part of a name works if it matches one)", ids.len()));
        return Ok(Continue);
    }
    let (provider, name) = match arg.split_once(' ') {
        Some((n, p)) if p.starts_with("--provider=") => (Some(p.trim_start_matches("--provider=")), n),
        _ => (None, arg),
    };
    let name = if name == r.agent.cfg.model() {
        name.to_string() // already in use (or just picked): no need to ask the service
    } else {
        match (provider, commands::list_models(&r.agent.cfg)) {
            (None, Ok(ids)) if ids.iter().any(|i| i == name) => name.to_string(),
            (None, Ok(ids)) => match_model(&ids, name)?,
            _ => name.to_string(),
        }
    };
    r.agent.switch_model(&name, provider)?;
    r.say(&format!("model: {name}"));
    Ok(Continue)
}

/// The models to choose from: what the service lists, plus the current one; when the service cannot list them,
/// the models flash knows for this provider (with a note saying so).
fn model_choices(cfg: &crate::config::Config) -> (Vec<String>, Option<String>) {
    let now = cfg.model();
    let (mut ids, note) = match commands::list_models(cfg) {
        Ok(ids) if !ids.is_empty() => (ids, None),
        other => {
            let why = match other { Err(e) => format!("{e:#}"), _ => "it listed none".into() };
            let anthropic = cfg.str("provider").as_deref().unwrap_or("anthropic") == "anthropic";
            let known: Vec<String> = crate::meter::PRICING.iter().map(|(k, _)| k.to_string())
                .filter(|k| k.starts_with("claude-") == anthropic).collect();
            (known, Some(format!("the service did not list its models ({why}); showing the models flash knows")))
        }
    };
    if !ids.contains(&now) {
        ids.insert(0, now);
    }
    (ids, note)
}

fn effort(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() {
        r.say(&format!("effort: {} ({})", r.agent.cfg.str("reasoning_effort").unwrap_or_default(), EFFORTS.join(" | ")));
        return Ok(Continue);
    }
    if !EFFORTS.contains(&arg) {
        bail!("effort is low, medium, high, xhigh, max or none");
    }
    r.set_and_save("reasoning_effort", json!(arg))?;
    r.say(&format!("effort: {arg}"));
    Ok(Continue)
}

fn chores(r: &mut Repl, arg: &str) -> Result<Flow> {
    if !arg.is_empty() {
        let v = if arg == "off" || arg == "none" { Value::Null } else { json!(arg) };
        r.set_and_save("chore_model", v)?;
    }
    let (a, m) = (&r.agent, &r.agent.session);
    let chore = a.cfg.str("chore_model").unwrap_or_else(|| format!("none: the main model, {}", a.cfg.model()));
    let cost = if a.cost_known() { format!("${:.4}", m.f(Meta::SubagentCostUsd)) } else { "cost unknown".into() };
    r.say(&format!(
        "chore model: {chore} (compaction summaries, /commit, subagents)\nsubagents: {} · {} run · in {} out {} · {cost}\n\
(\"chore_model\" and \"subagent_model\" in ~/.flash/config.json set the defaults; /chores off uses the main model)",
        if a.cfg.bool("subagents", true) { "on" } else { "off" },
        m.n(Meta::Subagents),
        crate::meter::commas(m.n(Meta::SubagentInputTokens)),
        crate::meter::commas(m.n(Meta::SubagentOutputTokens)),
    ));
    Ok(Continue)
}

// ---- Setup ----------------------------------------------------------------------------------------------------- //

fn permissions(r: &mut Repl, arg: &str) -> Result<Flow> {
    if !arg.is_empty() {
        if !PERMISSION_MODES.contains(&arg) {
            bail!("permissions is auto, ask or yolo");
        }
        r.set_and_save("permissions", json!(arg))?;
    }
    let always = crate::permissions::allowed_here(&r.agent.cfg.workdir());
    let list = |v: &[String], none: &str| if v.is_empty() { none.to_string() } else { v.join(", ") };
    r.say(&format!(
        "permissions: {} (auto: ask before risky commands · ask: before any that is not read-only · yolo: never)\n\
always allowed in this project: {}\nthis session: {}\n(\"permissions\" in ~/.flash/config.json sets the default)",
        crate::permissions::mode(&r.agent.cfg),
        list(&always, "nothing"),
        list(r.agent.session_allowed(), "nothing more"),
    ));
    Ok(Continue)
}

fn sandbox(r: &mut Repl, arg: &str) -> Result<Flow> {
    for word in arg.split_whitespace() {
        match word {
            "off" | "workspace-write" | "read-only" => r.agent.cfg.set("sandbox", json!(word)),
            "network" => {}
            "on" => r.agent.cfg.set("sandbox_network", json!(true)),
            "no-network" | "offline" => r.agent.cfg.set("sandbox_network", json!(false)),
            w => bail!("unknown {w:?}: /sandbox off | workspace-write | read-only [network on | no-network]"),
        }
    }
    if arg.contains("network off") {
        r.agent.cfg.set("sandbox_network", json!(false));
    }
    r.agent.save_config()?;
    let sb = crate::sandbox::Sandbox::from_config(&r.agent.cfg, &r.agent.cfg.workdir(), &r.agent.session.dir, false);
    r.say(&format!("sandbox: {} (\"sandbox\" in ~/.flash/config.json sets the default)", sb.describe()));
    Ok(Continue)
}

const NO_MCP: &str = "no MCP servers; add one with `flash mcp add NAME -- COMMAND [ARGS...]`";

fn mcp(r: &mut Repl, _: &str) -> Result<Flow> {
    if !crate::tui::active() {
        // the classic chat: `flash mcp tools` prints straight to the terminal
        let names = crate::mcp::server_names();
        if names.is_empty() {
            r.say(NO_MCP);
        }
        for n in names {
            crate::out!("{}", r.agent.ui.accent(&n));
            let _ = crate::mcp::cmd(&["tools".into(), n.clone()]);
        }
        return Ok(Continue);
    }
    let servers = crate::mcp::servers();
    if servers.is_empty() {
        r.say(NO_MCP);
    }
    for (name, spec) in servers {
        crate::out!("{}", r.agent.ui.accent(&name));
        match crate::mcp::Client::open(&spec).and_then(|mut c| c.tools()) {
            Ok(tools) => {
                for t in tools {
                    let d = t["description"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string();
                    crate::out!("  {}  {}", t["name"].as_str().unwrap_or(""), r.agent.ui.dim(&d));
                }
            }
            Err(e) => crate::out!("  {}", r.agent.ui.warn(&e.to_string())),
        }
    }
    Ok(Continue)
}

fn hooks(r: &mut Repl, _: &str) -> Result<Flow> {
    let cfg = crate::config::read_object(&crate::config::flash_home().join("config.json")).unwrap_or_default();
    match cfg.get("hooks").and_then(|h| h.as_object()) {
        Some(h) if !h.is_empty() => {
            for (event, list) in h {
                crate::out!("  {}  {}", r.agent.ui.accent(&format!("{event:<17}")), list);
            }
        }
        _ => r.say("no hooks; they go in ~/.flash/config.json under \"hooks\" (pre_bash, post_bash, post_turn, on_session_start)"),
    }
    Ok(Continue)
}

fn doctor(r: &mut Repl, _: &str) -> Result<Flow> {
    let _ = commands::cmd_doctor(&r.overrides);
    Ok(Continue)
}

fn skills(r: &mut Repl, _: &str) -> Result<Flow> {
    let skills = crate::context::skills(&r.agent.cfg.workdir());
    if skills.is_empty() {
        r.say("no skills: a skill is a folder with a SKILL.md in ~/.flash/skills or the repository's .agents/skills");
    }
    for s in skills {
        crate::out!("  {} {}", r.agent.ui.accent(&s.name), r.agent.ui.dim(&format!("{} ({})", s.description, s.path.display())));
    }
    Ok(Continue)
}

fn theme(r: &mut Repl, arg: &str) -> Result<Flow> {
    let t = Theme::parse(if arg.is_empty() { "dark" } else { arg }).ok_or_else(|| anyhow!("theme is dark, light or mono"))?;
    r.agent.ui.theme = t;
    crate::config::save_setting("theme", json!(t.name()))?;
    crate::out!("theme: {} · {} · {}", r.agent.ui.accent("accent"), r.agent.ui.dim("dim"), r.agent.ui.warn("warning"));
    Ok(Continue)
}

fn vim(r: &mut Repl, _: &str) -> Result<Flow> {
    if crate::tui::active() {
        r.say("vim keys are in the classic chat: start it with `flash --classic`");
        return Ok(Continue);
    }
    r.vim = !r.vim;
    let _ = r.rl.save_history(&crate::config::flash_home().join("history"));
    r.rl = editor(r.vim)?;
    crate::config::save_setting("vim", json!(r.vim))?;
    r.say(if r.vim { "vim keys on (Esc for normal mode)" } else { "vim keys off" });
    Ok(Continue)
}

fn help(r: &mut Repl, _: &str) -> Result<Flow> {
    for group in GROUPS {
        crate::out!("{}", r.agent.ui.accent(group));
        for c in COMMANDS.iter().filter(|c| c.group == *group) {
            crate::out!("  {:<10} {}", c.name, r.agent.ui.dim(c.about));
        }
    }
    r.say(
        "While it works: Esc stops the turn; type and press Enter to queue a message for its next step.\n\
Keys: Tab completes commands, @paths and files; Ctrl+X quits (Ctrl+D on an empty line too); end a line with \\ to continue it.\n\
@path adds a file's text (or a folder's listing) to the message; image files named in a message are attached.\n\
!command runs a shell command yourself and adds its output to the model's context.",
    );
    Ok(Continue)
}

// ---- pickers: what a bare command offers ----------------------------------------------------------------------- //

fn choices(title: &str, items: &[(&str, &str)], current: Option<String>) -> Option<Choices> {
    let w = items.iter().map(|(v, _)| v.chars().count()).max().unwrap_or(0);
    Some(Choices {
        title: title.into(),
        items: items.iter().map(|(v, about)| (v.to_string(), if about.is_empty() { v.to_string() } else { format!("{v:<w$}   \x1b[2m{about}\x1b[0m") })).collect(),
        current,
    })
}

fn pick_model(r: &Repl) -> Option<Choices> {
    let (ids, note) = model_choices(&r.agent.cfg);
    if let Some(n) = note {
        r.say(&n);
    }
    Some(Choices { title: "switch model".into(), items: ids.iter().map(|i| (i.clone(), i.clone())).collect(), current: Some(r.agent.cfg.model()) })
}

fn pick_chores(r: &Repl) -> Option<Choices> {
    let (ids, _) = model_choices(&r.agent.cfg);
    let mut items = vec![("off".to_string(), "off   \x1b[2mno chore model: the main model does everything\x1b[0m".to_string())];
    items.extend(ids.iter().map(|i| (i.clone(), i.clone())));
    Some(Choices { title: "chore model (compaction, /commit, subagents)".into(), items,
                   current: Some(r.agent.cfg.str("chore_model").unwrap_or_else(|| "off".into())) })
}

fn pick_effort(r: &Repl) -> Option<Choices> {
    choices("reasoning effort", &[("low", "fastest, least thinking"), ("medium", ""), ("high", "the default"),
        ("xhigh", ""), ("max", "most thinking, slowest"), ("none", "no reasoning")], r.agent.cfg.str("reasoning_effort"))
}

fn pick_permissions(r: &Repl) -> Option<Choices> {
    choices("permissions", &[("auto", "ask before risky commands (rm, git push, sudo …)"),
        ("ask", "ask before any command that is not read-only"), ("yolo", "never ask")],
        Some(crate::permissions::mode(&r.agent.cfg)))
}

fn pick_sandbox(r: &Repl) -> Option<Choices> {
    let mode = r.agent.cfg.str("sandbox").unwrap_or_else(|| "off".into());
    let net = r.agent.cfg.bool("sandbox_network", true);
    let current = if mode != "off" && !net { format!("{mode} no-network") } else if mode != "off" { format!("{mode} on") } else { mode };
    choices("sandbox for bash", &[("off", "no sandbox"),
        ("workspace-write on", "writes only in this folder, the session and temp"),
        ("workspace-write no-network", "the same, without network"),
        ("read-only on", "no writes outside the session and temp"),
        ("read-only no-network", "the same, without network")], Some(current))
}

fn pick_theme(r: &Repl) -> Option<Choices> {
    choices("colours", &[("dark", ""), ("light", ""), ("mono", "no colours")], Some(r.agent.ui.theme.name().into()))
}

fn pick_thinking(r: &Repl) -> Option<Choices> {
    choices("show the model's reasoning", &[("on", "stream it as it thinks"), ("off", "leave it out")],
        Some(if r.agent.ui.show_thinking { "on" } else { "off" }.into()))
}

fn pick_memory(_: &Repl) -> Option<Choices> {
    choices("edit instructions", &[("project", "this project's AGENTS.md"), ("user", "yours, for every session (~/.flash/AGENTS.md)")],
        Some("project".into()))
}

fn pick_resume(r: &Repl) -> Option<Choices> {
    let here = r.agent.cfg.workdir().display().to_string();
    let items: Vec<(String, String)> = commands::all_sessions().into_iter()
        .filter(|d| commands::workdir_of(d) == here && *d != r.agent.session.dir && !commands::is_sub(d))
        .take(50).map(|d| (file_name(&d), commands::session_line(&d))).collect();
    (!items.is_empty()).then(|| Choices { title: "resume a session in this folder".into(), items, current: None })
}

fn pick_enter(r: &Repl) -> Option<Choices> {
    let items: Vec<(String, String)> = r.helper_sessions().into_iter().enumerate()
        .map(|(k, (_, label))| ((k + 1).to_string(), label)).collect();
    (!items.is_empty()).then(|| Choices { title: "open a helper agent".into(), items, current: None })
}

fn pick_rewind(r: &Repl) -> Option<Choices> {
    let items: Vec<(String, String)> = r.agent.user_turns().iter().rev().enumerate()
        .map(|(k, (_, t))| ((k + 1).to_string(), t.lines().next().unwrap_or("").chars().take(100).collect())).collect();
    (!items.is_empty()).then(|| Choices { title: "rewind to before which message?".into(), items, current: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_is_unique_and_grouped() {
        let mut seen = std::collections::HashSet::new();
        for c in COMMANDS {
            assert!(GROUPS.contains(&c.group), "{} has unknown group {}", c.name, c.group);
            for n in std::iter::once(&c.name).chain(c.aliases) {
                assert!(n.starts_with('/'), "{n}");
                assert!(seen.insert(*n), "{n} is defined twice");
            }
            for l in c.listed {
                assert!(c.aliases.contains(l), "{l} is listed but not an alias of {}", c.name);
            }
        }
    }

    #[test]
    fn aliases_find_their_command() {
        assert_eq!(find("/exit").map(|c| c.name), Some("/quit"));
        assert_eq!(find("/cost").map(|c| c.name), Some("/usage"));
        assert_eq!(find("/agents").map(|c| c.name), Some("/enter"));
        assert!(find("/nope").is_none());
        assert_eq!(args_for("/effort"), EFFORTS);
    }

    #[test]
    fn matches_models_by_part() {
        let ids: Vec<String> = ["claude-opus-5-5", "claude-sonnet-5-5", "gpt-x"].iter().map(|s| s.to_string()).collect();
        assert_eq!(match_model(&ids, "gpt-x").unwrap(), "gpt-x");
        assert_eq!(match_model(&ids, "OPUS").unwrap(), "claude-opus-5-5");
        assert_eq!(match_model(&ids, "unknown").unwrap(), "unknown");
        assert!(match_model(&ids, "claude").is_err());
    }

    #[test]
    fn finds_the_first_code_block() {
        assert_eq!(first_code_block("a\n```rust\nfn x() {}\n```\nb").as_deref(), Some("fn x() {}\n"));
        assert_eq!(first_code_block("no code"), None);
    }
}
