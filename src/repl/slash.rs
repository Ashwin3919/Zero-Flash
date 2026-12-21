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
    cmd("Conversation", "/diff", "file changes since your last message, since the start, or in one file", diff).args(&["all"]).pick(pick_diff),
    cmd("Conversation", "/undo", "put the files back as they were before your last message", undo),
    cmd("Conversation", "/copy", "copy a reply, or a code block in one, to the clipboard", copy).args(&["code", "2", "3"]).pick(pick_copy),
    cmd("Conversation", "/fork", "copy this conversation into a new session and go on there (also /branch)", fork).aka(&["/branch"]).listed(&["/branch"]),
    cmd("Conversation", "/btw", "a side question: answered right away, even while a turn runs; not added to the conversation", btw),
    cmd("Conversation", "/rewind", "go back to before one of your messages: the conversation, the files, or both; an undo further back (also /checkpoint)", rewind).aka(&["/checkpoint"]).pick(pick_rewind),
    cmd("Conversation", "/compact", "summarize older messages now, optionally with a focus for the summary", compact).pick(pick_compact),
    cmd("Conversation", "/context", "what fills the context, by kind: look closer at one, or edit the transcript", context).args(&["edit"]),
    cmd("Conversation", "/steps", "what the last answer did: every command it ran; ⏎ shows one's full output (also Ctrl+O)", steps),
    cmd("Conversation", "/recap", "a one-line summary of this session", recap),
    cmd("Conversation", "/focus", "hide tool details: your messages and the answers only", focus).args(ON_OFF).pick(pick_focus),
    cmd("Conversation", "/thinking", "show the model's reasoning as it streams, or leave it out", thinking).args(ON_OFF).pick(pick_thinking),
    cmd("Conversation", "/export", "save this session as a web page or as Markdown", export).pick(pick_export),
    cmd("Conversation", "/plan", "plan first: the model looks around read-only and proposes steps; you approve before it acts", plan),
    cmd("Conversation", "/goal", "a standing goal: it keeps working until the goal is met", goal).args(&["clear"]).pick(pick_goal),
    // Agents
    cmd("Agents", "/subtask", "a helper agent works on a task in the background; its answer comes back here", subtask).args(&["--write"]),
    cmd("Agents", "/tasks", "helper agents of this session: open one to watch and message it, or stop it (also /agents, /enter)", tasks)
        .aka(&["/bashes", "/enter", "/agents", "/open"]).listed(&["/agents"]),
    // Project
    cmd("Project", "/init", "write or improve AGENTS.md: how to build, test and work in this repository", init),
    cmd("Project", "/commit", "commit the changes: the model writes the message, you commit, edit or cancel", commit),
    cmd("Project", "/pr", "push the branch and open a pull request with gh (asks before pushing)", pr),
    cmd("Project", "/review", "review for bugs, read-only: the uncommitted changes, the last commit, a branch or a path", review).pick(pick_review),
    cmd("Project", "/security-review", "review for security problems, read-only: the same choices as /review", security_review).pick(pick_review),
    cmd("Project", "/memory", "edit AGENTS.md: this project's (default) or yours (/memory user)", memory).args(&["project", "user"]).pick(pick_memory),
    cmd("Project", "/add-dir", "another folder the model may work in: browse to it, or type a path", add_dir),
    cmd("Project", "/cd", "move this session to another folder (a recent one, browse, or a path), keeping the conversation", cd),
    // Session
    cmd("Session", "/new", "start a new session in this directory (also /clear)", new).aka(&["/clear", "/reset"]).listed(&["/clear"]),
    cmd("Session", "/resume", "switch to an earlier session in this folder", resume).aka(&["/continue"]).pick(pick_resume),
    cmd("Session", "/rename", "give this session a title", rename),
    cmd("Session", "/status", "this session: model, key, folder, context, tokens and cost (also /usage, /session)", status)
        .aka(&["/usage", "/cost", "/stats", "/session"]).listed(&["/usage"]),
    cmd("Session", "/prompt", "the system prompt: see where it comes from, edit this folder's or yours, approve or reset one", prompt)
        .args(&["show", "edit", "edit global", "trust", "trust global", "reset", "reset global"]).pick(pick_prompt),
    cmd("Session", "/restart", "reload this session with the current prompt, keeping the conversation", restart),
    cmd("Session", "/config", "settings: endpoint, key, models, and how flash behaves (/config show · /config KEY=VALUE)", config).aka(&["/settings"]).listed(&["/settings"]),
    cmd("Session", "/quit", "leave (Ctrl+X or Ctrl+D also work; also /exit)", quit).aka(&["/exit", "/q"]).listed(&["/exit"]),
    // Model
    cmd("Model", "/model", "switch the model: pick from what the endpoint offers, or /model NAME", model).pick(pick_model),
    cmd("Model", "/effort", "reasoning effort: low | medium | high | xhigh | max | none", effort).args(EFFORTS).pick(pick_effort),
    cmd("Model", "/chores", "the cheaper model for compaction, /commit and subagents", chores).pick(pick_chores),
    // Setup
    cmd("Setup", "/permissions", "which commands ask first: auto | ask | yolo; and what is always allowed here", permissions).args(PERMISSION_MODES).pick(pick_permissions),
    cmd("Setup", "/sandbox", "run bash in a sandbox: off | workspace-write | read-only, with or without network", sandbox).args(&["off", "workspace-write", "read-only"]).pick(pick_sandbox),
    cmd("Setup", "/mcp", "your MCP servers: pick one to see its tools", mcp),
    cmd("Setup", "/hooks", "your hooks: pick one to see what it runs", hooks),
    cmd("Setup", "/issue", "report a bug in flash: the cheap model drafts a GitHub issue, you check it before it is sent", issue),
    cmd("Setup", "/feedback", "send an idea or feedback about flash as a GitHub issue, checked by you first", feedback),
    cmd("Setup", "/doctor", "check the setup; pick a failed check to see how to fix it", doctor),
    cmd("Setup", "/skills", "the skills a new session here is told about; pick one for its details", skills),
    cmd("Setup", "/theme", "dark, light or mono colours", theme).args(&["dark", "light", "mono"]).pick(pick_theme),
    cmd("Setup", "/vim", "vim keys in the input of the classic chat (flash --classic)", vim).args(ON_OFF).pick(pick_vim),
    cmd("Setup", "/help", "every command, searchable: ⏎ runs one; and the keys", help).aka(&["/?", "/keybindings", "/keys"]),
];

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "none"];
const PERMISSION_MODES: &[&str] = &["auto", "ask", "yolo"];
const ON_OFF: &[&str] = &["on", "off"];

/// Picker values that mean "ask for more next" rather than a value to use.
const ASK_TEXT: &str = "\u{1}text";
const ASK_BRANCH: &str = "\u{1}branch";
const ASK_AUTO: &str = "\u{1}auto";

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

/// The commands the menu offers for what is typed after `/`: names that start with it first; a name or alias typed
/// in full (even one completion does not list) runs its command; three letters or more also match what commands do.
pub fn menu_matches(typed: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = completion_names().into_iter().filter(|c| c.starts_with(typed)).collect();
    if let Some(c) = find(typed) {
        if !out.contains(&typed) && !out.contains(&c.name) {
            out.insert(0, c.name);
        }
    }
    let q = typed.trim_start_matches('/').to_lowercase();
    if q.chars().count() >= 3 {
        for c in COMMANDS {
            if !out.contains(&c.name) && c.about.to_lowercase().contains(&q) {
                out.push(c.name);
            }
        }
    }
    out
}

/// The setting each command is showing now, for the menu: ("/model", "opus-5-5").
static MENU_VALUES: std::sync::Mutex<Vec<(&'static str, String)>> = std::sync::Mutex::new(Vec::new());

/// What the menu says about a command: its current value first (when it has one), then what it does.
pub fn menu_about(name: &str) -> String {
    let Some(c) = find(name) else { return String::new() };
    let values = MENU_VALUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match values.iter().find(|(n, _)| *n == c.name) {
        Some((_, v)) => format!("\x1b[22m{v}\x1b[2m · {}", c.about),
        None => c.about.to_string(),
    }
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn short_model(m: &str) -> String {
    m.rsplit('/').next().unwrap_or(m).to_string()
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

    /// Refresh the values the / menu shows next to the commands that hold a setting.
    pub(super) fn refresh_menu_values(&self) {
        let a = &self.agent;
        let mut v: Vec<(&'static str, String)> = vec![
            ("/model", short_model(&a.cfg.model())),
            ("/effort", a.cfg.str("reasoning_effort").unwrap_or_default()),
            ("/chores", a.cfg.str("chore_model").map(|m| short_model(&m)).unwrap_or_else(|| "off".into())),
            ("/permissions", crate::permissions::mode(&a.cfg)),
            ("/sandbox", a.cfg.str("sandbox").unwrap_or_else(|| "off".into())),
            ("/theme", a.ui.theme.name().to_string()),
            ("/thinking", on_off(a.ui.show_thinking).into()),
            ("/focus", on_off(a.ui.focus).into()),
            ("/vim", on_off(self.vim).into()),
        ];
        if let Some(g) = a.session.str(Meta::Goal) {
            v.push(("/goal", g.chars().take(30).collect()));
        }
        let point = crate::tui::strip_ansi(&self.compact_point_text());
        v.push(("/compact", format!("auto at {}", point.split(" ·").next().unwrap_or(&point))));
        v.retain(|(_, s)| !s.is_empty());
        *MENU_VALUES.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = v;
    }

    /// A choice of one key, in the interface or the classic chat. `y` is also Enter and `n` also Esc.
    fn choice(&mut self, q: &str, opts: &[(char, &str)]) -> char {
        let keys: Vec<char> = opts.iter().map(|(k, _)| *k).collect();
        if crate::tui::active() {
            let line = opts.iter().map(|(k, l)| match k {
                'y' => format!("[⏎/y] {l}"),
                'n' => format!("[esc/n] {l}"),
                k => format!("[{k}] {l}"),
            }).collect::<Vec<_>>().join("   ");
            return crate::tui::choose(vec![format!("\x1b[1m{q}\x1b[0m"), line], &keys);
        }
        let line = opts.iter().map(|(k, l)| format!("[{k}] {l}")).collect::<Vec<_>>().join(" ");
        let a = self.rl.readline(&format!("{q} {line}? ")).unwrap_or_default();
        a.trim().chars().next().map(|c| c.to_ascii_lowercase()).filter(|c| keys.contains(c)).unwrap_or('n')
    }

    /// Run a turn with commands confined to a read-only sandbox.
    fn read_only_turn(&mut self, text: &str) -> Result<crate::agent::Outcome> {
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

/// Ask for a line of text in the interface: None when cancelled or left empty.
fn ask_text(title: &str, help: &str, default: &str) -> Option<String> {
    crate::tui::prompt(title, help, default, false).filter(|s| !s.trim().is_empty())
}

/// An interface picker over (value, label) rows; the chosen value.
fn pick_value(title: &str, items: &[(String, String)], current: Option<&str>) -> Option<String> {
    let labels: Vec<String> = items.iter().map(|(_, l)| l.clone()).collect();
    let at = current.and_then(|c| items.iter().position(|(v, _)| v == c));
    crate::tui::pick(title, &labels, at, at).map(|i| items[i].0.clone())
}

/// Browse folders in the interface, starting at `start`: the chosen folder, or None at Esc.
fn browse_folder(title: &str, start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        let mut dirs: Vec<String> = std::fs::read_dir(&cur)
            .map(|d| d.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.')).collect())
            .unwrap_or_default();
        dirs.sort_by_key(|d| d.to_lowercase());
        let mut items = vec![format!("✓ use this folder   \x1b[2m{}\x1b[0m", cur.display()), "↑ ..   \x1b[2mthe folder above\x1b[0m".into(),
                             "✎ type a path".into()];
        items.extend(dirs.iter().map(|d| format!("▸ {d}/")));
        match crate::tui::pick(&format!("{title} · {}", cur.display()), &items, None, None)? {
            0 => return Some(cur),
            1 => cur = cur.parent().map(Path::to_path_buf).unwrap_or(cur),
            2 => {
                let typed = ask_text("folder", "a path; ~ works", &cur.display().to_string())?;
                return resolve_dir(&typed).ok().filter(|p| p.is_dir());
            }
            k => cur = cur.join(&dirs[k - 3]),
        }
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
    let arg = if arg == "last" { "" } else { arg };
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

/// The fenced code blocks of a reply, without their info strings.
fn code_blocks(text: &str) -> Vec<String> {
    text.split("```").skip(1).step_by(2).map(|b| b.split_once('\n').map(|(_, rest)| rest).unwrap_or(b).to_string()).collect()
}

/// What /copy takes: "" or N (reply N, 1 = the last), "code" (its first code block), "code N K" (block K of reply N).
fn copy_target(arg: &str) -> (usize, Option<usize>) {
    let n = |s: &str| s.parse::<usize>().unwrap_or(1).saturating_sub(1);
    match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["code"] => (0, Some(0)),
        ["code", r, k] => (n(r), Some(n(k))),
        [r] => (n(r), None),
        _ => (0, None),
    }
}

fn copy(r: &mut Repl, arg: &str) -> Result<Flow> {
    let replies = r.agent.replies();
    let (n, block) = copy_target(arg);
    let Some(text) = replies.get(n) else {
        r.say("no reply to copy");
        return Ok(Continue);
    };
    let text = match block {
        Some(k) => code_blocks(text).into_iter().nth(k).ok_or_else(|| anyhow!("that reply has no such code block"))?,
        None => text.clone(),
    };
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
    let q = if arg.is_empty() && crate::tui::active() {
        match ask_text("side question", "answered right away; not added to the conversation", "") {
            Some(q) => q,
            None => return Ok(Continue),
        }
    } else {
        arg.to_string()
    };
    if q.is_empty() {
        bail!("usage: /btw QUESTION");
    }
    side_question(r, &q);
    Ok(Continue)
}

fn steps(r: &mut Repl, _: &str) -> Result<Flow> {
    r.steps_view();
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
    if arg == ASK_AUTO {
        r.compact_point_setting()?;
        return Ok(Continue);
    }
    let focus;
    let arg = if arg == ASK_TEXT {
        match ask_text("what should the summary keep?", "e.g. the API design decisions, the failing test", "") {
            Some(f) => {
                focus = f;
                focus.as_str()
            }
            None => return Ok(Continue),
        }
    } else {
        arg
    };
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
        crate::tui::set_stats(r.agent.stats());
    }
    Ok(Continue)
}

fn context(r: &mut Repl, arg: &str) -> Result<Flow> {
    if let Some(kind) = arg.strip_prefix("kind ") {
        r.context_kind(kind);
        return Ok(Continue);
    }
    if arg != "edit" {
        r.context_view();
        if arg.is_empty() && crate::tui::active() {
            let mut items: Vec<(String, String)> = r.context_kinds().into_iter().filter(|(_, n)| *n > 0)
                .map(|(k, n)| (format!("kind {k}"), format!("{k:<16} {:>8} tokens   \x1b[2mshow the largest\x1b[0m", crate::meter::commas(n)))).collect();
            items.push(("edit".into(), "edit the transcript in $EDITOR".into()));
            if let Some(v) = pick_value("look closer?", &items, None) {
                return context(r, &v);
            }
        }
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

fn focus(r: &mut Repl, arg: &str) -> Result<Flow> {
    r.agent.ui.focus = match arg {
        "on" => true,
        "off" => false,
        _ => !r.agent.ui.focus,
    };
    r.say(if r.agent.ui.focus { "focus → on (tool details hidden)" } else { "focus → off (tool details shown)" });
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
    r.say(if on { "thinking → on (reasoning is shown as it streams)" } else { "thinking → off (reasoning is left out)" });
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
    let task;
    let arg = if arg.is_empty() && crate::tui::active() {
        match ask_text("plan what?", "the model looks around read-only and proposes steps; you approve before it acts", "") {
            Some(t) => {
                task = t;
                task.as_str()
            }
            None => return Ok(Continue),
        }
    } else {
        arg
    };
    if arg.is_empty() {
        bail!("usage: /plan TASK — the model investigates read-only and proposes a plan before acting");
    }
    let out = r.read_only_turn(&format!(
        "[plan mode] Plan this task before doing it: {arg}\n\nInvestigate as much as you need, \
but do not change anything: your commands run in a read-only sandbox this turn. Reply with a short numbered plan (the files \
to change and how to verify), and any question you need answered first."
    ))?;
    if out.status != crate::agent::Status::Done || out.summary.trim().is_empty() {
        r.say(&format!("no plan to carry out (the turn ended: {}); /plan again when it can run", out.status));
        return Ok(Continue);
    }
    if r.confirm("Carry out this plan?") {
        r.turn("Go ahead and carry out the plan above, then verify it as planned.")?;
    } else {
        r.say("not carried out; say what to change, or /plan again");
    }
    Ok(Continue)
}

fn goal(r: &mut Repl, arg: &str) -> Result<Flow> {
    if (arg.is_empty() || arg == ASK_TEXT) && crate::tui::active() {
        let help = match r.agent.session.str(Meta::Goal) {
            Some(g) => format!("now: {g}"),
            None => "it keeps working, turn after turn, until the goal is met (at most 7 turns)".into(),
        };
        return match ask_text("standing goal", &help, "") {
            Some(g) => goal(r, &g),
            None => Ok(Continue),
        };
    }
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
    let mut write = arg.starts_with("--write");
    let mut task = arg.trim_start_matches("--write").trim().to_string();
    if task.is_empty() && crate::tui::active() {
        let Some(t) = ask_text("what should the helper agent do?", "it works in the background; its answer comes back here", "") else { return Ok(Continue) };
        let modes = [("read".to_string(), "read-only   \x1b[2mit can look around but not change files\x1b[0m".to_string()),
                     ("write".to_string(), "can edit    \x1b[2mit may change files in this folder\x1b[0m".to_string())];
        let Some(m) = pick_value("may it edit files?", &modes, Some("read")) else { return Ok(Continue) };
        task = t;
        write = m == "write";
    }
    if task.is_empty() {
        bail!("usage: /subtask [--write] TASK");
    }
    r.start_subtask(&task, write)?;
    Ok(Continue)
}

/// /tasks (also /enter, /agents): the helper agents of this session. In the interface: pick one to open it, or to
/// stop it while it runs; /tasks N opens number N.
fn tasks(r: &mut Repl, arg: &str) -> Result<Flow> {
    let list = r.helper_sessions();
    if let Ok(n) = arg.parse::<usize>() {
        let (dir, _) = list.get(n.wrapping_sub(1)).cloned().ok_or_else(|| anyhow!("pick 1..{}", list.len().max(1)))?;
        open_helper(r, &dir);
        return Ok(Continue);
    }
    if !crate::tui::active() || list.is_empty() {
        r.tasks_view();
        if !list.is_empty() {
            r.say("/tasks N opens one: 1 is the first listed");
        }
        return Ok(Continue);
    }
    let labels: Vec<String> = list.iter().map(|(_, l)| l.clone()).collect();
    let Some(i) = crate::tui::pick("helper agents", &labels, None, None) else { return Ok(Continue) };
    let (dir, label) = list[i].clone();
    match r.running_pid(&dir) {
        Some(pid) => match r.choice(&format!("“{}”", label.trim_start_matches("⠿ running").trim()), &[('y', "open it"), ('x', "stop it"), ('n', "back")]) {
            'y' => open_helper(r, &dir),
            'x' => {
                unsafe { libc::kill(pid, libc::SIGTERM) };
                r.say("stopped: the helper agent was asked to end");
            }
            _ => {}
        },
        None => open_helper(r, &dir),
    }
    Ok(Continue)
}

fn open_helper(r: &Repl, dir: &str) {
    if crate::tui::active() {
        view_session(Path::new(dir), None);
    } else {
        r.say(&format!("open it in the interface, or continue it as a chat: /resume {}", file_name(Path::new(dir))));
    }
}

// ---- Reports ---------------------------------------------------------------------------------------------------- //

fn issue(r: &mut Repl, arg: &str) -> Result<Flow> {
    file_report(r, arg, crate::report::Kind::Bug)
}

fn feedback(r: &mut Repl, arg: &str) -> Result<Flow> {
    file_report(r, arg, crate::report::Kind::Idea)
}

/// /issue and /feedback (src/report.rs): draft with the chore model, clean, show, then send, edit or cancel.
fn file_report(r: &mut Repl, arg: &str, kind: crate::report::Kind) -> Result<Flow> {
    use crate::report::{self, Kind};
    let note = match arg.trim() {
        "" => {
            let (q, help) = match kind {
                Kind::Bug => ("what went wrong?", "a sentence or two: what you did and what happened"),
                Kind::Idea => ("what is your idea or feedback?", "a sentence or two"),
            };
            match ask_text(q, help, "") {
                Some(t) => t,
                None => return Ok(Continue),
            }
        }
        a => a.to_string(),
    };
    let repo = report::repo(&r.agent.cfg);
    let private = report::private_words(&r.agent.cfg);
    let home = std::env::var("HOME").unwrap_or_default();
    let clean = |t: &str| report::clean(t, &home, &private);
    let error = if kind == Kind::Bug { r.last_error.clone() } else { None };
    // the draft is written from cleaned text, so nothing private reaches even the model's answer
    let (note_c, error_c) = (clean(&note), error.as_deref().map(clean));
    r.say("drafting the report with the chore model…");
    if crate::tui::active() {
        crate::tui::set_working(true);
    }
    let answer = r.agent.chore_text(report::PROMPT, &report::request(kind, &note_c, error_c.as_deref()), "report");
    if crate::tui::active() {
        crate::tui::set_working(false);
        crate::tui::set_stats(r.agent.stats());
    }
    let (title, body) = match answer {
        Ok(a) => report::parse_draft(&a, &note_c),
        Err(e) => {
            r.say(&format!("the chore model could not draft it ({}); using your words as they are", e.lines().next().unwrap_or("")));
            report::parse_draft("", &note_c)
        }
    };
    let env = report::environment(&r.agent.cfg.model());
    let mut title = clean(&title);
    let mut body = clean(&report::compose(&body, error_c.as_deref(), &env));
    let label = kind.label();
    loop {
        crate::out!("{}", r.agent.ui.accent(&format!("new issue → {repo} · public · label {label}")));
        crate::out!("  {}", r.agent.ui.paint("1", "1", &title));
        for l in body.lines() {
            crate::out!("  {l}");
        }
        match r.choice("Send this issue? Anyone can read it.", &[('y', "send"), ('e', "edit it"), ('n', "cancel")]) {
            'y' => {
                if let Some(w) = report::leak(&format!("{title}\n{body}"), &private) {
                    r.say(&format!("not sent: the report still contains \"{w}\", which may not leave this computer; edit it out"));
                    continue;
                }
                if report::gh_ready() {
                    match report::file_with_gh(&repo, &title, &body, label) {
                        Ok(url) => {
                            r.say(&format!("filed: {url}"));
                            return Ok(Continue);
                        }
                        Err(e) => r.say(&format!("{e}; opening the browser instead")),
                    }
                }
                let url = report::new_issue_url(&repo, &title, &body, label);
                if report::open_in_browser(&url) {
                    r.say("opened GitHub's new-issue page with the report filled in: check it and press Submit there");
                } else {
                    r.say(&format!("open this link to file it: {url}"));
                }
                return Ok(Continue);
            }
            'e' => {
                let file = r.agent.session.state_dir.join("ISSUE.md");
                std::fs::write(&file, format!("{title}\n\n{body}\n"))?;
                r.edit_file(&file)?;
                let edited = std::fs::read_to_string(&file).unwrap_or_default();
                let (t, b) = edited.trim().split_once('\n').unwrap_or((edited.trim(), ""));
                if t.trim().is_empty() {
                    r.say("the title is empty; nothing sent");
                    return Ok(Continue);
                }
                title = clean(t.trim());
                body = clean(b.trim());
            }
            _ => {
                r.say("not sent");
                return Ok(Continue);
            }
        }
    }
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

/// A chore: the cheaper chore_model for this one turn, if one is set. The model stages the changes and writes the
/// message; the person commits it, edits it first, or cancels.
fn commit(r: &mut Repl, arg: &str) -> Result<Flow> {
    let main = r.agent.cfg.model();
    if let Some(c) = r.agent.cfg.str("chore_model") {
        r.agent.cfg.set("model", json!(c));
        r.say(&format!("using the chore model {c}"));
    }
    let result = r.turn(&format!(
        "Prepare a commit of the current changes in this git repository. Look at `git status` and `git diff` (staged \
and unstaged) first. Stage what belongs together with `git add` (not build output, secrets or unrelated files), and write a concise \
commit message in the style of this repository's recent `git log`. Do NOT run `git commit` and do not push: the person reviews the \
message and commits. End your reply with the message alone inside one fenced block (```text … ```).{}",
        guidance(arg)
    ));
    r.agent.cfg.set("model", json!(main));
    let out = result?;
    if out.status != crate::agent::Status::Done {
        r.say(&format!("nothing committed: the turn ended ({}); the changes stay as the model left them", out.status));
        return Ok(Continue);
    }
    let reply = out.summary;
    let Some(mut msg) = code_blocks(&reply).pop().map(|m| m.trim().to_string()).filter(|m| !m.is_empty()) else {
        r.say("no commit message in the reply; nothing committed (the changes stay as the model left them)");
        return Ok(Continue);
    };
    let workdir = r.agent.cfg.workdir();
    loop {
        crate::out!("{}", r.agent.ui.accent("commit message:"));
        for l in msg.lines() {
            crate::out!("  {l}");
        }
        match r.choice("Commit with this message?", &[('y', "commit"), ('e', "edit it"), ('n', "cancel")]) {
            'y' => {
                let out = git_commit(&workdir, &msg)?;
                r.say(&out);
                r.agent.queue_note(&format!("[harness] the person committed the staged changes: {}", out.lines().next().unwrap_or("")));
                return Ok(Continue);
            }
            'e' => {
                let file = r.agent.session.state_dir.join("COMMIT_EDITMSG");
                std::fs::write(&file, format!("{msg}\n"))?;
                r.edit_file(&file)?;
                let edited = std::fs::read_to_string(&file).unwrap_or_default().trim().to_string();
                if edited.is_empty() {
                    r.say("the message is empty; not committed (the changes stay staged)");
                    return Ok(Continue);
                }
                msg = edited;
            }
            _ => {
                r.say("not committed; the changes stay staged (`git reset` unstages them)");
                return Ok(Continue);
            }
        }
    }
}

/// `git commit` with `msg`; its first line of output (hash and subject).
fn git_commit(workdir: &Path, msg: &str) -> Result<String> {
    use std::io::Write;
    let mut child = std::process::Command::new("git").arg("-C").arg(workdir).args(["commit", "-F", "-"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    child.stdin.take().ok_or_else(|| anyhow!("git: no stdin"))?.write_all(msg.as_bytes())?;
    let out = child.wait_with_output()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!("git commit failed: {}", text.trim());
    }
    Ok(format!("committed: {}", text.lines().next().unwrap_or("").trim()))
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

/// What a review looks at, in words for the model: "" the uncommitted changes, "HEAD" the last commit,
/// "branch:NAME" a branch against the default one, anything else a path or ref as typed.
fn review_target(arg: &str) -> String {
    match arg {
        "" => "the uncommitted changes (`git diff HEAD` and untracked files)".into(),
        "HEAD" => "the last commit (`git show HEAD`)".into(),
        a => match a.strip_prefix("branch:") {
            Some(b) => format!("the changes on the branch `{b}` compared with the default branch (`git diff <default>...{b}`)"),
            None => format!("`{a}`"),
        },
    }
}

fn review_for(r: &mut Repl, arg: &str, what: &str) -> Result<Flow> {
    let chosen;
    let arg = match arg {
        ASK_BRANCH => {
            let branches = git_lines(&r.agent.cfg.workdir(), &["branch", "--format=%(refname:short)"]);
            if branches.is_empty() {
                bail!("no branches found (is this a git repository?)");
            }
            let Some(i) = crate::tui::pick("review which branch?", &branches, None, None) else { return Ok(Continue) };
            chosen = format!("branch:{}", branches[i]);
            chosen.as_str()
        }
        ASK_TEXT => match ask_text("review which file or folder?", "a path in this repository", "") {
            Some(p) => {
                chosen = p;
                chosen.as_str()
            }
            None => return Ok(Continue),
        },
        a => a,
    };
    let target = review_target(arg);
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

/// The lines a git command prints in `workdir` (none when it fails).
fn git_lines(workdir: &Path, args: &[&str]) -> Vec<String> {
    std::process::Command::new("git").arg("-C").arg(workdir).args(args).output().ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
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

fn prompt(r: &mut Repl, arg: &str) -> Result<Flow> {
    use crate::prompts;
    let workdir = r.agent.cfg.workdir();
    let folder = prompts::folder_path(&workdir);
    match arg.trim() {
        "" | "show" => {
            r.say(&format!("this session uses {}", prompts::session_source(&r.agent.session.dir)));
            let next = prompts::resolve(&workdir);
            r.say(&format!("a new session here would use {}", next.source.describe()));
            if let Some(note) = prompts::unapproved_note(&next.unapproved) {
                r.say(&note);
            }
            r.say("/prompt edit (this folder) · /prompt edit global (every folder) · /prompt reset · then /restart");
        }
        a @ ("edit" | "edit global") => {
            let global = a == "edit global";
            let file = if global { prompts::global_path() } else { folder.clone() };
            if !file.exists() {
                if let Some(d) = file.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&file, prompts::resolve(&workdir).text)?; // start from what is in effect
            }
            let before = std::fs::read_to_string(&file).unwrap_or_default();
            r.edit_file(&file)?;
            let after = std::fs::read_to_string(&file).unwrap_or_default();
            prompts::approve(&workdir, global)?; // the person wrote it
            r.say(&format!("{} {} · /restart to use it now", if after == before { "kept" } else { "saved" }, file.display()));
        }
        a @ ("trust" | "trust global") => {
            let global = a == "trust global";
            let file = if global { prompts::global_path() } else { folder.clone() };
            let Ok(text) = std::fs::read_to_string(&file) else { bail!("there is no prompt at {}", file.display()) };
            if prompts::approved(&workdir, global) {
                r.say(&format!("{} is already approved", file.display()));
                return Ok(Continue);
            }
            let shown: String = text.lines().take(40).collect::<Vec<_>>().join("\n");
            r.say(&format!("{}:\n{shown}{}", file.display(), if text.lines().count() > 40 { "\n…" } else { "" }));
            if crate::tui::active() {
                let opts = ["use this prompt".to_string(), "cancel".to_string()];
                if crate::tui::pick("approve this prompt?", &opts, Some(1), None) != Some(0) {
                    return Ok(Continue);
                }
            }
            prompts::approve(&workdir, global)?;
            r.say("approved · /restart to use it now");
        }
        a @ ("reset" | "reset global") => {
            let file = if a == "reset global" { prompts::global_path() } else { folder.clone() };
            if !file.exists() {
                r.say(&format!("nothing to reset: {} does not exist", file.display()));
                return Ok(Continue);
            }
            std::fs::remove_file(&file)?;
            r.say(&format!("removed {} · /restart to use {}", file.display(), prompts::resolve(&workdir).source.describe()));
        }
        other => bail!("unknown: /prompt {other} (show, edit, edit global, trust, trust global, reset, reset global)"),
    }
    Ok(Continue)
}

fn restart(r: &mut Repl, _: &str) -> Result<Flow> {
    let res = r.restart()?;
    r.say(&format!("restarted with {} · the conversation is kept; the next reply re-reads it once without the cache",
        res.source.describe()));
    if let Some(note) = crate::prompts::unapproved_note(&res.unapproved) {
        r.say(&note);
    }
    Ok(Continue)
}

fn add_dir(r: &mut Repl, arg: &str) -> Result<Flow> {
    let mut dirs = r.agent.cfg.get("extra_dirs").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    if arg.is_empty() && crate::tui::active() {
        let names: Vec<&str> = dirs.iter().filter_map(|d| d.as_str()).collect();
        if !names.is_empty() {
            r.say(&format!("extra folders now: {}", names.join(", ")));
        }
        let start = r.agent.cfg.workdir();
        return match browse_folder("add a folder", start.parent().unwrap_or(&start)) {
            Some(p) => add_dir(r, &p.display().to_string()),
            None => Ok(Continue),
        };
    }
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
    if arg.is_empty() && crate::tui::active() {
        let here = r.agent.cfg.workdir();
        let mut items: Vec<(String, String)> = vec![("\u{1}browse".into(), "▸ browse from here…".into()), (ASK_TEXT.into(), "✎ type a path".into())];
        let mut seen = vec![here.display().to_string()];
        for d in commands::all_sessions().iter().take(300) {
            let w = commands::workdir_of(d);
            if !w.is_empty() && !seen.contains(&w) && Path::new(&w).is_dir() {
                seen.push(w.clone());
                items.push((w.clone(), format!("{w}   \x1b[2mrecent\x1b[0m")));
            }
            if items.len() >= 12 {
                break;
            }
        }
        let chosen = match pick_value("move this session to which folder?", &items, None).as_deref() {
            None => return Ok(Continue),
            Some("\u{1}browse") => browse_folder("move to", &here),
            Some(ASK_TEXT) => ask_text("folder", "a path; ~ works", "").map(PathBuf::from),
            Some(w) => Some(PathBuf::from(w)),
        };
        return match chosen {
            Some(p) => cd(r, &p.display().to_string()),
            None => Ok(Continue),
        };
    }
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
    if arg.is_empty() && crate::tui::active() {
        let now = commands::title(&r.agent.session.dir);
        return match ask_text("session title", "⏎ on an empty line keeps the grey title", &now) {
            Some(t) if t != now => rename(r, &t),
            _ => Ok(Continue),
        };
    }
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
        format!("folder    {}", a.cfg.workdir().display()),
        format!("saved in  {}", m.dir.display()),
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
            "subagents {} · in {} out {} (not in the tokens line above)",
            m.n(Meta::Subagents),
            commas(m.n(Meta::SubagentInputTokens)),
            commas(m.n(Meta::SubagentOutputTokens))
        ));
    }
    usage_chart(r);
    Ok(Continue)
}

/// Under /status: the token chart. In the interface it opens to move through and zoom; on closing (or with no
/// interface) the whole-session view stays printed.
fn usage_chart(r: &Repl) {
    use super::usage_chart::{explore, read, view, Ink, Style};
    let msgs = read(&r.agent.session.dir.join("log/journal.jsonl"));
    if msgs.is_empty() {
        return;
    }
    let ui = &r.agent.ui;
    let ink = |k: Ink, s: &str| match k {
        Ink::New => ui.paint("36", "34", s),
        Ink::Cached => ui.paint("90", "90", s),
        Ink::Output => ui.paint("33", "33", s),
        Ink::Context => ui.paint("35", "35", s),
        Ink::Dim => ui.dim(s),
        Ink::Strong => ui.paint("1;36", "1;34", s),
    };
    let st = Style { color: ui.paint("1", "1", "x") != "x", ink: &ink };
    if crate::tui::active() {
        explore(&msgs, &st);
    }
    crate::out!();
    for l in view(&msgs, &[], (0, msgs.len()), None, crate::tui::screen_cols().saturating_sub(2), &st) {
        crate::out!("{l}");
    }
}

fn config(r: &mut Repl, arg: &str) -> Result<Flow> {
    if arg.is_empty() && crate::tui::active() {
        return r.settings();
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

/// The setup steps (endpoint, key, models); the new defaults also apply to this session where they can (same endpoint).
pub(super) fn setup_here(r: &mut Repl) -> Result<Flow> {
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
        r.say("saved as your defaults · the new endpoint is used from the next session: /new starts one");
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
    r.say(&format!("model → {name}"));
    Ok(Continue)
}

/// The models to choose from: what the service lists, plus the current one; when the service cannot list them,
/// the models flash knows for this provider (with a note saying so).
pub(super) fn model_choices(cfg: &crate::config::Config) -> (Vec<String>, Option<String>) {
    let now = cfg.model();
    let (mut ids, note) = match commands::list_models(cfg) {
        Ok(ids) if !ids.is_empty() => (ids, None),
        other => {
            let why = match other { Err(e) => format!("{e:#}"), _ => "it listed none".into() };
            (vec![], Some(format!("the endpoint did not list its models ({why}); /model NAME switches to one by name")))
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
    r.say(&format!("effort → {arg}"));
    Ok(Continue)
}

fn chores(r: &mut Repl, arg: &str) -> Result<Flow> {
    if !arg.is_empty() {
        let v = if arg == "off" || arg == "none" { Value::Null } else { json!(arg) };
        r.set_and_save("chore_model", v)?;
        r.say(&format!("chore model → {}", if arg == "none" { "off" } else { arg }));
    }
    let (a, m) = (&r.agent, &r.agent.session);
    let chore = a.cfg.str("chore_model").unwrap_or_else(|| format!("none: the main model, {}", a.cfg.model()));
    let cost = if a.cost_known() { format!("${:.4}", m.f(Meta::SubagentCostUsd)) } else { "cost not reported".into() };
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
        r.say(&format!("permissions → {arg}"));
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
    r.say(&format!("sandbox → {} (\"sandbox\" in ~/.flash/config.json sets the default)", sb.describe()));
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
        return Ok(Continue);
    }
    let names: Vec<String> = servers.keys().cloned().collect();
    let labels: Vec<String> = servers.iter().map(|(n, spec)| {
        let cmd = spec["command"].as_str().map(String::from).unwrap_or_else(|| spec["url"].as_str().unwrap_or("").to_string());
        format!("{n}   \x1b[2m{cmd}\x1b[0m")
    }).collect();
    let Some(i) = crate::tui::pick("MCP servers: see the tools of", &labels, None, None) else { return Ok(Continue) };
    let chosen = &names[i];
    for (name, spec) in servers.iter().filter(|(n, _)| *n == chosen) {
        crate::out!("{}", r.agent.ui.accent(name));
        match crate::mcp::Client::open(spec).and_then(|mut c| c.tools()) {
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
        Some(h) if !h.is_empty() && crate::tui::active() => {
            let events: Vec<&String> = h.keys().collect();
            let labels: Vec<String> = h.iter().map(|(e, l)| {
                let n = l.as_array().map(|a| a.len()).unwrap_or(1);
                format!("{e:<17} \x1b[2m{n} hook{}\x1b[0m", if n == 1 { "" } else { "s" })
            }).collect();
            if let Some(i) = crate::tui::pick("hooks: see what runs on", &labels, None, None) {
                let e = events[i];
                crate::out!("{}", r.agent.ui.accent(e));
                crate::out!("{}", serde_json::to_string_pretty(&h[e]).unwrap_or_default());
            }
        }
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
    let failed: Vec<commands::Check> = commands::doctor_checks(&r.overrides).into_iter().filter(|c| !c.ok).collect();
    if failed.is_empty() || !crate::tui::active() {
        for c in &failed {
            r.say(&format!("fix: {}", c.fix));
        }
        return Ok(Continue);
    }
    let labels: Vec<String> = failed.iter().map(|c| format!("FAIL {}", c.what)).collect();
    if let Some(i) = crate::tui::pick("how to fix", &labels, None, None) {
        crate::out!("{}", r.agent.ui.warn(&failed[i].what));
        crate::out!("  {}", failed[i].fix);
    }
    Ok(Continue)
}

fn skills(r: &mut Repl, _: &str) -> Result<Flow> {
    let skills = crate::context::skills(&r.agent.cfg.workdir());
    if skills.is_empty() {
        r.say("no skills: a skill is a folder with a SKILL.md in ~/.flash/skills or the repository's .agents/skills");
    }
    if !skills.is_empty() && crate::tui::active() {
        let labels: Vec<String> = skills.iter().map(|s| format!("{}   \x1b[2m{}\x1b[0m", s.name, s.description.chars().take(70).collect::<String>())).collect();
        if let Some(i) = crate::tui::pick("skills: details of", &labels, None, None) {
            let s = &skills[i];
            crate::out!("{}", r.agent.ui.accent(&s.name));
            crate::out!("  {}", s.description);
            r.say(&format!("  {}", s.path.display()));
        }
        return Ok(Continue);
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
    crate::out!("theme → {} · {} · {} · {}", t.name(), r.agent.ui.accent("accent"), r.agent.ui.dim("dim"), r.agent.ui.warn("warning"));
    Ok(Continue)
}

fn vim(r: &mut Repl, arg: &str) -> Result<Flow> {
    let on = match arg {
        "on" => true,
        "off" => false,
        _ => !r.vim,
    };
    if crate::tui::active() {
        r.vim = on;
        crate::config::save_setting("vim", json!(on))?;
        r.say(&format!("vim → {} (used by the classic chat: `flash --classic`; this interface has no vim mode)", on_off(on)));
        return Ok(Continue);
    }
    r.vim = on;
    let _ = r.rl.save_history(&crate::config::flash_home().join("history"));
    r.rl = editor(r.vim)?;
    crate::config::save_setting("vim", json!(r.vim))?;
    r.say(if r.vim { "vim → on (Esc for normal mode)" } else { "vim → off" });
    Ok(Continue)
}

const KEYS_HELP: &str = "While it works: Esc stops the turn; type and press Enter to queue a message for its next step.\n\
Keys: Tab completes commands, @paths and files; Ctrl+O shows what the last answer did; Ctrl+X quits (Ctrl+D on an empty line too); end a line with \\ to continue it.\n\
@path adds a file's text (or a folder's listing) to the message; image files named in a message are attached.\n\
!command runs a shell command yourself and adds its output to the model's context.\n\
In every list: ↑↓ move · type to filter · ⏎ choose · esc back.";

fn help(r: &mut Repl, _: &str) -> Result<Flow> {
    if crate::tui::active() {
        r.say(KEYS_HELP);
        let mut items: Vec<String> = vec![];
        let mut names: Vec<Option<&str>> = vec![];
        for group in GROUPS {
            items.push(format!("{}{group}", crate::tui::HEADING));
            names.push(None);
            for c in COMMANDS.iter().filter(|c| c.group == *group) {
                items.push(format!("{:<17} \x1b[2m{}\x1b[0m", c.name, c.about));
                names.push(Some(c.name));
            }
        }
        let Some(i) = crate::tui::pick("commands: ⏎ runs one", &items, None, None) else { return Ok(Continue) };
        return match names[i] {
            Some(n) => r.command(n),
            None => Ok(Continue),
        };
    }
    for group in GROUPS {
        crate::out!("{}", r.agent.ui.accent(group));
        for c in COMMANDS.iter().filter(|c| c.group == *group) {
            crate::out!("  {:<10} {}", c.name, r.agent.ui.dim(c.about));
        }
    }
    r.say(KEYS_HELP);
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

fn pick_focus(r: &Repl) -> Option<Choices> {
    choices("focus view", &[("on", "hide tool details: your messages and the answers only"), ("off", "show tool details")],
        Some(on_off(r.agent.ui.focus).into()))
}

fn pick_vim(r: &Repl) -> Option<Choices> {
    choices("vim keys (the classic chat)", &[("on", "Esc for normal mode"), ("off", "the usual keys")], Some(on_off(r.vim).into()))
}

fn pick_diff(r: &Repl) -> Option<Choices> {
    let snaps = crate::snapshots::Snapshots::open(&r.agent.cfg.workdir(), &r.agent.session.dir).ok()?;
    let last = snaps.entries().last().cloned()?;
    let changes = snaps.changes_since(last["commit"].as_str().unwrap_or("")).unwrap_or_default();
    let mut items = vec![
        ("last".to_string(), format!("since your last message   \x1b[2m{} file(s)\x1b[0m", changes.len())),
        ("all".to_string(), "since the session started".to_string()),
    ];
    items.extend(changes.iter().take(60).map(|c| (c.path.clone(), format!("  {} {}", c.status, c.path))));
    Some(Choices { title: "show the changes".into(), items, current: None })
}

fn pick_copy(r: &Repl) -> Option<Choices> {
    let mut items = vec![];
    for (n, text) in r.agent.replies().iter().take(8).enumerate() {
        let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(70).collect::<String>();
        items.push(((n + 1).to_string(), format!("reply {}   {first}   \x1b[2m{} chars\x1b[0m", n + 1, text.chars().count())));
        for (k, b) in code_blocks(text).iter().enumerate() {
            let line = b.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(60).collect::<String>();
            items.push((format!("code {} {}", n + 1, k + 1), format!("    code block {}   \x1b[2m{line}\x1b[0m", k + 1)));
        }
    }
    (!items.is_empty()).then(|| Choices { title: "copy to the clipboard (1 = the last reply)".into(), items, current: None })
}

fn pick_compact(r: &Repl) -> Option<Choices> {
    Some(Choices { title: "summarize older messages".into(), items: vec![
        (String::new(), "now".into()),
        (ASK_TEXT.into(), "now, with a focus   \x1b[2mwhat the summary should keep\x1b[0m".into()),
        (ASK_AUTO.into(), format!("automatically at: {}   \x1b[2m← → to change\x1b[0m", r.compact_point_text())),
    ], current: None })
}

fn pick_export(r: &Repl) -> Option<Choices> {
    let id = file_name(&r.agent.session.dir);
    Some(Choices { title: "export this session as".into(), items: vec![
        (format!("{id}.html"), format!("a web page   \x1b[2m{id}.html\x1b[0m")),
        (format!("{id}.md"), format!("Markdown     \x1b[2m{id}.md\x1b[0m")),
    ], current: None })
}

fn pick_goal(r: &Repl) -> Option<Choices> {
    let g = r.agent.session.str(Meta::Goal)?;
    Some(Choices { title: format!("goal: {}", g.chars().take(60).collect::<String>()), items: vec![
        (ASK_TEXT.into(), "change it".into()),
        ("clear".into(), "clear it".into()),
    ], current: None })
}

fn pick_review(_: &Repl) -> Option<Choices> {
    Some(Choices { title: "review what?".into(), items: vec![
        (String::new(), "the uncommitted changes".into()),
        ("HEAD".into(), "the last commit".into()),
        (ASK_BRANCH.into(), "a branch…".into()),
        (ASK_TEXT.into(), "a file or folder…".into()),
    ], current: None })
}

fn pick_prompt(_: &Repl) -> Option<Choices> {
    choices("system prompt", &[("show", "where this session's prompt comes from"), ("edit", "this folder's prompt"),
        ("edit global", "yours, for every folder"), ("trust", "approve this folder's prompt"), ("trust global", "approve yours"), ("reset", "remove this folder's prompt"),
        ("reset global", "remove yours")], Some("show".into()))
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
        assert_eq!(find("/cost").map(|c| c.name), Some("/status"));
        assert_eq!(find("/usage").map(|c| c.name), Some("/status"));
        assert_eq!(find("/session").map(|c| c.name), Some("/status"));
        assert_eq!(find("/agents").map(|c| c.name), Some("/tasks"));
        assert_eq!(find("/enter").map(|c| c.name), Some("/tasks"));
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
    fn finds_code_blocks() {
        assert_eq!(code_blocks("a\n```rust\nfn x() {}\n```\nb").first().map(String::as_str), Some("fn x() {}\n"));
        assert!(code_blocks("no code").is_empty());
        assert_eq!(code_blocks("```a\none\n```\ntext\n```\ntwo\n```"), vec!["one\n", "two\n"]);
    }

    #[test]
    fn copy_and_review_read_their_picker_values() {
        assert_eq!(copy_target(""), (0, None));
        assert_eq!(copy_target("2"), (1, None));
        assert_eq!(copy_target("code"), (0, Some(0)));
        assert_eq!(copy_target("code 3 2"), (2, Some(1)));
        assert!(review_target("").contains("uncommitted"));
        assert!(review_target("HEAD").contains("last commit"));
        assert!(review_target("branch:feat").contains("`feat`"));
        assert_eq!(review_target("src/x.rs"), "`src/x.rs`");
    }

    #[test]
    fn the_menu_shows_current_values() {
        *MENU_VALUES.lock().unwrap() = vec![("/model", "opus-5-5".into())];
        assert!(menu_about("/model").contains("opus-5-5"));
        assert!(!menu_about("/diff").contains("opus-5-5"));
        MENU_VALUES.lock().unwrap().clear();
    }
}
