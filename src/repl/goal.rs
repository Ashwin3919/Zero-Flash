//! /goal: a standing goal the chat works toward, turn after turn, until the model says it is met (and an optional
//! check command agrees), it is blocked, a limit is reached, or the person stops it. The goal and its progress are
//! kept in the session's meta, so it can be paused and resumed across restarts. Only the chat has it: the engine
//! sees ordinary turns.

use super::slash::{Choices, Flow, ASK_TEXT};
use super::Repl;
use crate::agent::Status;
use crate::session::Meta;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// Turns per run of the goal; /goal resume starts another run.
const ROUNDS: usize = 7;

/// What a reply says about the goal, read from its last line only.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum GoalVerdict {
    Met,
    Blocked(String),
    Continue,
}

/// The verdict on the reply's last non-empty line: exactly `GOAL MET` (markdown and trailing punctuation aside), or a
/// line that starts with `GOAL BLOCKED`. The words anywhere else ("I cannot say GOAL MET yet") are no verdict.
pub(super) fn goal_verdict(reply: &str) -> GoalVerdict {
    let lines: Vec<&str> = reply.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let Some(last) = lines.last() else { return GoalVerdict::Continue };
    let bare = last.trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '#' | '>' | ' '));
    if let Some(rest) = bare.strip_prefix("GOAL MET") {
        if rest.chars().all(|c| c.is_whitespace() || c.is_ascii_punctuation() || matches!(c, '✓' | '✅')) {
            return GoalVerdict::Met;
        }
    }
    if let Some(rest) = bare.strip_prefix("GOAL BLOCKED") {
        let why = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-' | '—' | '.' | '*' | '_' | '`')).trim();
        let why = if why.is_empty() { lines.len().checked_sub(2).map(|i| lines[i]).unwrap_or("no reason given") } else { why };
        return GoalVerdict::Blocked(why.to_string());
    }
    GoalVerdict::Continue
}

/// The goal as kept in meta.json under "goal" (older sessions kept only the objective, as text).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Goal {
    pub objective: String,
    /// active · paused · blocked · met
    pub status: String,
    pub turns: u64,
    pub tokens_used: u64,
    /// A command that must exit 0 before the goal counts as met.
    pub verify: Option<String>,
    /// Tokens (in + out) the goal may use in all; None: no limit but the turns per run.
    pub budget: Option<u64>,
    /// Progress: the last line of the model's last reply.
    pub last: String,
    /// Why it is paused or blocked.
    pub why: String,
}

impl Goal {
    fn new(objective: &str, verify: Option<String>, budget: Option<u64>) -> Goal {
        Goal { objective: objective.into(), status: "active".into(), turns: 0, tokens_used: 0, verify, budget, last: String::new(), why: String::new() }
    }

    fn from_value(v: &Value) -> Option<Goal> {
        if let Some(s) = v.as_str() {
            return Some(Goal::new(s, None, None));
        }
        let s = |k: &str| v[k].as_str().map(str::to_string);
        Some(Goal {
            objective: s("objective")?,
            status: s("status").unwrap_or_else(|| "active".into()),
            turns: v["turns"].as_u64().unwrap_or(0),
            tokens_used: v["tokens_used"].as_u64().unwrap_or(0),
            verify: s("verify").filter(|c| !c.is_empty()),
            budget: v["budget"].as_u64(),
            last: s("last").unwrap_or_default(),
            why: s("why").unwrap_or_default(),
        })
    }

    fn to_value(&self) -> Value {
        json!({"objective": self.objective, "status": self.status, "turns": self.turns, "tokens_used": self.tokens_used,
               "verify": self.verify, "budget": self.budget, "last": self.last, "why": self.why})
    }

    fn line(&self) -> String {
        let mut s = format!("goal ({}): {} · {} turns, {} tokens", self.status, self.objective, self.turns, crate::meter::commas(self.tokens_used));
        if let Some(b) = self.budget {
            s += &format!(" of {}", crate::meter::commas(b));
        }
        if let Some(v) = &self.verify {
            s += &format!(" · verification command `{v}`");
        }
        if !self.last.is_empty() {
            s += &format!("\n  progress: {}", self.last.chars().take(200).collect::<String>());
        }
        if !self.why.is_empty() && self.status != "active" {
            s += &format!("\n  {}: {}", self.status, self.why.chars().take(200).collect::<String>());
        }
        s
    }

    /// Still something to work on (shown in the menu, resumable).
    pub fn open(&self) -> bool {
        self.status != "met"
    }
}

pub(super) fn load(r: &Repl) -> Option<Goal> {
    r.agent.session.get(Meta::Goal).and_then(Goal::from_value)
}

fn store(r: &mut Repl, g: &Goal) -> Result<()> {
    r.agent.session.set(Meta::Goal, g.to_value());
    r.agent.session.save_meta()
}

/// `OBJECTIVE [--verify COMMAND] [--budget TOKENS]` (in either order, at the end); TOKENS may end in k or m.
pub(super) fn parse_args(arg: &str) -> Result<(String, Option<String>, Option<u64>)> {
    let (objective, verify, budget) = parse_flags(arg)?;
    if objective.is_empty() {
        bail!("usage: /goal OBJECTIVE [--verify COMMAND] [--budget TOKENS]");
    }
    Ok((objective, verify, budget))
}

/// `"cargo test"` or `'cargo test'` as typed: the command inside the quotes (bash would look for a program
/// named `cargo test`).
fn unquote(s: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|t| t.strip_suffix(q)).filter(|i| !i.contains(q)) {
            return inner;
        }
    }
    s
}

/// The same, the objective possibly empty (/goal edit --budget 20k changes only the budget).
fn parse_flags(arg: &str) -> Result<(String, Option<String>, Option<u64>)> {
    let mut rest = arg.trim().to_string();
    let (mut verify, mut budget) = (None, None);
    loop {
        // A flag inside a quoted verifier belongs to the command. Ignore apostrophes in words like "don't".
        let (mut b, mut v, mut quote, mut escaped) = (None, None, None, false);
        for (i, c) in rest.char_indices() {
            if escaped {
                escaped = false;
            } else if c == '\\' && quote != Some('\'') {
                escaped = true;
            } else if quote == Some(c) {
                quote = None;
            } else if quote.is_none() && (i == 0 || rest[..i].ends_with(char::is_whitespace)) {
                match c {
                    '"' | '\'' => quote = Some(c),
                    '-' if rest[i..].starts_with("--budget ") => b = Some(i),
                    '-' if rest[i..].starts_with("--verify ") => v = Some(i),
                    _ => {}
                }
            }
        }
        if let Some(i) = b.filter(|&b| v.is_none_or(|v| b > v)) {
            let v = unquote(rest[i + 9..].trim()).to_lowercase();
            let (num, mul) = match v.strip_suffix('k') {
                Some(n) => (n.to_string(), 1_000),
                None => match v.strip_suffix('m') {
                    Some(n) => (n.to_string(), 1_000_000),
                    None => (v.clone(), 1),
                },
            };
            let n: f64 = num.trim().parse().map_err(|_| anyhow::anyhow!("--budget takes a number of tokens, like 200k"))?;
            budget = Some((n * mul as f64) as u64);
            rest.truncate(i);
        } else if let Some(i) = v {
            verify = Some(unquote(rest[i + 9..].trim()).to_string()).filter(|c| !c.is_empty());
            rest.truncate(i);
        } else {
            break;
        }
    }
    Ok((rest.trim().to_string(), verify, budget))
}

/// /goal OBJECTIVE [--verify CMD] [--budget N] · /goal (status) · status · pause · resume · edit [TEXT] · clear
pub(super) fn goal(r: &mut Repl, arg: &str) -> Result<Flow> {
    let (word, rest) = arg.split_once(' ').map(|(w, x)| (w, x.trim())).unwrap_or((arg, ""));
    match (word, rest) {
        ("" | "status", "") if crate::tui::active() && load(r).is_none() => {
            if let Some(g) = r.ask_line("standing goal", "it keeps working, turn after turn, until the goal is met") {
                return goal(r, &g);
            }
        }
        (ASK_TEXT, _) => {
            if let Some(g) = r.ask_line("standing goal", "a new goal (it replaces the one now set)") {
                return goal(r, &g);
            }
        }
        ("" | "status", "") => match load(r) {
            Some(g) => r.say(&format!("{} · /goal resume · pause · edit · clear", g.line())),
            None => r.say("no goal; /goal OBJECTIVE [--verify COMMAND] [--budget TOKENS] sets one"),
        },
        ("pause", "") => {
            let Some(mut g) = load(r).filter(Goal::open) else { bail!("no open goal to pause") };
            g.status = "paused".into();
            g.why = "you paused it".into();
            store(r, &g)?;
            r.say("goal paused · /goal resume continues");
        }
        ("resume" | "continue", "") => {
            let Some(g) = load(r).filter(Goal::open) else { bail!("no open goal to resume; /goal OBJECTIVE sets one") };
            r.say(&format!("resuming: {}", g.objective));
            run(r, g, true)?;
        }
        ("edit", text) => {
            let Some(mut g) = load(r) else { bail!("no goal to edit; /goal OBJECTIVE sets one") };
            let text = if text.is_empty() { r.ask_line("change the goal", &format!("now: {}", g.objective)) } else { Some(text.to_string()) };
            let Some(text) = text else { return Ok(Flow::Continue) };
            let (objective, verify, budget) = parse_flags(&text)?;
            if !objective.is_empty() {
                g.objective = objective;
            }
            g.verify = verify.or(g.verify);
            g.budget = budget.or(g.budget);
            if g.status == "met" || g.status == "blocked" {
                g.status = "paused".into();
            }
            store(r, &g)?;
            r.agent.queue_note(&format!("[harness] the person changed the standing goal to: {}", g.objective));
            r.say(&format!("goal changed · /goal resume works on it\n{}", g.line()));
        }
        ("clear" | "off", "") => {
            r.agent.session.remove(Meta::Goal);
            r.agent.session.save_meta()?;
            r.agent.queue_note("[harness] the person cleared the standing goal.");
            r.say("goal cleared");
        }
        _ => {
            let (objective, verify, budget) = parse_args(arg)?;
            let g = Goal::new(&objective, verify, budget);
            store(r, &g)?;
            r.say(&format!("goal set: {objective}"));
            run(r, g, false)?;
        }
    }
    Ok(Flow::Continue)
}

fn first_message(g: &Goal, resuming: bool) -> String {
    let check = g.verify.as_ref().map(|c| format!(" When you say it is met, the harness runs `{c}`; the goal counts as met only if it exits 0."))
        .unwrap_or_default();
    let again = if resuming {
        let progress = if g.last.is_empty() { String::new() } else { format!("; your last progress: {}", g.last) };
        let why = if g.why.is_empty() { String::new() } else { format!("; it stopped because {}", g.why) };
        format!(" You worked on it before ({} turns){progress}{why}.", g.turns)
    } else {
        String::new()
    };
    format!("Standing goal: {}\n\nWork toward it until it is met, and verify it.{check}{again} When it is met and verified, \
end your reply with the line GOAL MET. If it cannot be met, end with the line GOAL BLOCKED: and why.", g.objective)
}

/// Turns toward the goal: up to ROUNDS, stopping at a verdict, a turn that did not finish (an error or a limit is
/// never retried), the token budget, or the same reply twice in a row (no progress).
fn run(r: &mut Repl, mut g: Goal, resuming: bool) -> Result<()> {
    let mut msg = first_message(&g, resuming);
    g.status = "active".into();
    g.why.clear();
    store(r, &g)?;
    let mut previous: Option<String> = None;
    let mut last_failure: Option<String> = None;
    for _ in 0..ROUNDS {
        if let Some(b) = g.budget.filter(|b| g.tokens_used >= *b) {
            return pause(r, g, &format!("the token budget ({}) is used up; /goal edit --budget N raises it", crate::meter::commas(b)));
        }
        let m = &r.agent.session;
        let before = m.n(Meta::InputTokens) + m.n(Meta::OutputTokens);
        // the budget holds inside a turn too: the engine stops before a model call once it is used up
        r.agent.set_token_limit(g.budget.map(|b| before + b.saturating_sub(g.tokens_used)));
        let out = r.turn(&msg);
        r.agent.set_token_limit(None);
        let out = match out {
            Ok(out) => out,
            Err(e) => return pause(r, g, &e.to_string()),
        };
        let m = &r.agent.session;
        g.turns += 1;
        g.tokens_used += (m.n(Meta::InputTokens) + m.n(Meta::OutputTokens)).saturating_sub(before);
        if let Some(b) = g.budget.filter(|b| g.tokens_used >= *b && out.status != Status::Done) {
            return pause(r, g, &format!("the token budget ({}) is used up; /goal edit --budget N raises it", crate::meter::commas(b)));
        }
        match out.status {
            Status::Done => {}
            Status::Interrupted => return pause(r, g, "you stopped the turn"),
            s => return pause(r, g, &format!("the turn ended ({s}): {}", out.summary.lines().next().unwrap_or(""))),
        }
        let reply = out.summary.trim().to_string();
        match goal_verdict(&reply) {
            GoalVerdict::Met => match g.verify.clone() {
                None => return met(r, g),
                Some(cmd) => match check(r, &cmd) {
                    Check::Passed => return met(r, g),
                    Check::Stopped => return pause(r, g, "you stopped the check"),
                    Check::Failed(failure) => {
                        if last_failure.as_deref() == Some(failure.as_str()) {
                            return block(r, g, &format!("`{cmd}` failed the same way twice after GOAL MET"));
                        }
                        g.last = format!("said GOAL MET, but `{cmd}` failed");
                        store(r, &g)?;
                        msg = format!("[harness] You ended with GOAL MET, but the check `{cmd}` failed:\n```\n{failure}\n```\n\
The goal is not met yet: {}. Fix it, verify, and end with GOAL MET once the check passes.", g.objective);
                        last_failure = Some(failure);
                    }
                },
            },
            GoalVerdict::Blocked(why) => return block(r, g, &why),
            GoalVerdict::Continue => {
                if reply.is_empty() || previous.as_deref() == Some(reply.as_str()) {
                    return pause(r, g, "no progress: the same reply twice in a row");
                }
                g.last = reply.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("").trim().chars().take(200).collect();
                msg = format!("[harness] The standing goal is not met yet: {}. Continue; end with GOAL MET once it is met and verified.", g.objective);
            }
        }
        previous = Some(reply);
        store(r, &g)?;
    }
    pause(r, g, &format!("{ROUNDS} turns without GOAL MET; /goal resume gives it {ROUNDS} more"))
}

fn met(r: &mut Repl, mut g: Goal) -> Result<()> {
    g.status = "met".into();
    store(r, &g)?;
    let verdict = if g.verify.is_some() { "goal met ✓" } else { "model reports goal met (no verification command)" };
    r.say(&format!("{verdict} · {} turns", g.turns));
    Ok(())
}

fn block(r: &mut Repl, mut g: Goal, why: &str) -> Result<()> {
    g.status = "blocked".into();
    g.why = why.into();
    store(r, &g)?;
    r.say(&format!("goal blocked: {why} · /goal resume tries again, /goal edit changes it"));
    Ok(())
}

fn pause(r: &mut Repl, mut g: Goal, why: &str) -> Result<()> {
    g.status = "paused".into();
    g.why = why.into();
    store(r, &g)?;
    r.say(&format!("goal paused: {why} · /goal resume continues"));
    Ok(())
}

enum Check { Passed, Stopped, Failed(String) }

/// Only an actual failure should trigger another attempt. A stop always pauses the goal.
fn check(r: &mut Repl, cmd: &str) -> Check {
    r.say(&format!("checking the goal: {cmd}"));
    let cfg = &r.agent.cfg;
    let workdir = cfg.workdir();
    let sandbox = crate::sandbox::Sandbox::from_config(cfg, &workdir, &r.agent.session.dir, false);
    let outfile = r.agent.session.out_dir.join("goal-check.txt");
    let session_dir = r.agent.session.dir.clone();
    let cancel = r.cancel.clone();
    let run = crate::tool::BashRun { default_timeout: cfg.u64("goal_check_timeout_s").unwrap_or(600), workdir: &workdir,
        outfile: &outfile, session_dir: &session_dir, max_chars: 4000, cancel: &cancel, sandbox: &sandbox };
    let res = r.verify(&run, cmd);
    if cancel.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return Check::Stopped;
    }
    match res {
        Ok(o) if o.exit_code == 0 && !o.killed => {
            r.say("check passed ✓");
            Check::Passed
        }
        Ok(o) => {
            r.say(&format!("check failed (exit {})", o.exit_code));
            Check::Failed(format!("exit {}\n{}", o.exit_code, o.output_without_timing()))
        }
        Err(e) => {
            let why = match e {
                crate::tool::BashError::Usage(m) => m,
                crate::tool::BashError::Cancelled => return Check::Stopped,
                crate::tool::BashError::Io(e) => e.to_string(),
            };
            r.say(&format!("the check could not run: {why}"));
            Check::Failed(why)
        }
    }
}

/// The interface's /goal menu: what can be done with the goal now.
pub(super) fn pick_goal(r: &Repl) -> Option<Choices> {
    let g = load(r)?;
    let mut items = vec![];
    if g.open() {
        items.push(("resume".into(), "resume it".into()));
        if g.status == "active" {
            items.push(("pause".into(), "pause it".into()));
        }
    }
    items.push(("edit".into(), "change it".into()));
    items.push((ASK_TEXT.into(), "a new goal…".into()));
    items.push(("clear".into(), "clear it".into()));
    Some(Choices { title: format!("goal ({}): {}", g.status, g.objective.chars().take(60).collect::<String>()), items, current: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_line_decides() {
        assert_eq!(goal_verdict("All 15 tests pass.\n\nGOAL MET"), GoalVerdict::Met);
        assert_eq!(goal_verdict("done\n**GOAL MET** ✅\n"), GoalVerdict::Met);
        assert_eq!(goal_verdict("`GOAL MET`."), GoalVerdict::Met);
        // the words elsewhere are no verdict
        assert_eq!(goal_verdict("I cannot say GOAL MET because the tests fail."), GoalVerdict::Continue);
        assert_eq!(goal_verdict("GOAL MET\nbut one test still fails"), GoalVerdict::Continue);
        assert_eq!(goal_verdict("GOAL MET? not yet"), GoalVerdict::Continue);
        assert_eq!(goal_verdict(""), GoalVerdict::Continue);
        assert_eq!(goal_verdict("tried\nGOAL BLOCKED: the API key is missing"), GoalVerdict::Blocked("the API key is missing".into()));
        assert_eq!(goal_verdict("The database is down.\nGOAL BLOCKED"), GoalVerdict::Blocked("The database is down.".into()));
    }

    #[test]
    fn arguments_and_the_kept_form() {
        assert_eq!(parse_args("fix the tests").unwrap(), ("fix the tests".into(), None, None));
        assert_eq!(parse_args("fix the tests --verify cargo test --budget 200k").unwrap(),
                   ("fix the tests".into(), Some("cargo test".into()), Some(200_000)));
        assert_eq!(parse_args("fix it --budget 1.5m --verify make check").unwrap(),
                   ("fix it".into(), Some("make check".into()), Some(1_500_000)));
        assert!(parse_args("--verify true").is_err(), "an objective is needed");
        assert_eq!(parse_args(r#"demo --verify "echo ok""#).unwrap().1.as_deref(), Some("echo ok"), "quotes around the command");
        assert_eq!(parse_args("demo --verify 'make check' --budget '20k'").unwrap(), ("demo".into(), Some("make check".into()), Some(20_000)));
        assert_eq!(parse_args(r#"demo --verify grep -q "a b" f"#).unwrap().1.as_deref(), Some(r#"grep -q "a b" f"#), "inner quotes stay");
        assert_eq!(parse_args(r#"demo --verify "a" || "b""#).unwrap().1.as_deref(), Some(r#""a" || "b""#), "not one quoted word");
        assert_eq!(parse_args(r#"don't stop --verify "echo --budget 4" --budget 5k"#).unwrap(),
                   ("don't stop".into(), Some("echo --budget 4".into()), Some(5000)));
        assert!(parse_args("x --budget lots").is_err());
        assert_eq!(parse_flags("--budget 20k").unwrap(), (String::new(), None, Some(20_000)), "/goal edit --budget 20k");
        // an older session kept the objective as text
        assert_eq!(Goal::from_value(&json!("ship it")).unwrap(), Goal::new("ship it", None, None));
        let g = Goal { turns: 3, tokens_used: 24000, last: "12 of 15 pass".into(), why: "an error".into(), ..Goal::new("x", Some("make".into()), Some(9)) };
        assert_eq!(Goal::from_value(&g.to_value()).unwrap(), g);
    }
}
