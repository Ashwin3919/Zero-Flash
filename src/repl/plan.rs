//! /plan: the model investigates read-only and proposes a plan; the person then carries it out, refines it, or
//! carries it out in a fresh session. The plan is kept in the session's meta, so it outlives compaction and
//! restarts. Only the chat has it: the engine sees ordinary turns, some of them in plan mode (read-only sandbox).

use super::slash::Flow;
use super::Repl;
use crate::agent::Status;
use crate::session::Meta;
use anyhow::{bail, Result};
use serde_json::{json, Value};

/// The status of a "plan" that is only the model's questions: never carried out.
const QUESTION: &str = "waiting for your answer";

fn plan_prompt(task: &str) -> String {
    format!(
        "[plan mode] Plan this task before doing it: {task}\n\nInvestigate as much as you need, but do not change \
anything: your commands run in a read-only sandbox this turn. Reply with a short numbered plan (the files to change and \
how to verify). If you must know something before you can plan, ask only your questions, and end the reply with them."
    )
}

fn refine_prompt(note: &str) -> String {
    format!(
        "[plan mode] The person answers or asks for changes to the plan: {note}\n\nUpdate the plan (still read-only: \
change nothing). Reply with the whole updated numbered plan, or end with your questions if you still need answers."
    )
}

/// The plan kept in the session: (task, plan text, status).
pub(super) struct Saved {
    pub task: String,
    pub text: String,
    pub status: String,
}

pub(super) fn saved(r: &Repl) -> Option<Saved> {
    let v = r.agent.session.get(Meta::Plan)?;
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    Some(Saved { task: s("task"), text: s("text"), status: s("status") }).filter(|p| !p.text.is_empty())
}

fn save(r: &mut Repl, task: &str, text: &str, status: &str) -> Result<()> {
    r.agent.session.set(Meta::Plan, json!({"task": task, "text": text, "status": status, "ts": crate::session::now()}));
    r.agent.session.save_meta()
}

fn set_status(r: &mut Repl, status: &str) -> Result<()> {
    match r.agent.session.get(Meta::Plan).cloned() {
        Some(Value::Object(mut o)) => {
            o.insert("status".into(), json!(status));
            r.agent.session.set(Meta::Plan, Value::Object(o));
            r.agent.session.save_meta()
        }
        _ => Ok(()),
    }
}

/// The reply ends with a question for the person (its last line, markdown aside, ends with "?").
pub(super) fn asks_question(reply: &str) -> bool {
    reply.lines().map(str::trim).rfind(|l| !l.is_empty())
        .map(|l| l.trim_end_matches(['*', '_', '`', ')', ' ']).ends_with('?'))
        .unwrap_or(false)
}

/// What the person does with a plan.
enum Next {
    Implement,
    Fresh,
    Refine(String),
    Later,
}

/// /plan TASK · /plan (the kept plan and what to do with it) · /plan go · /plan fresh · /plan clear
pub(super) fn plan(r: &mut Repl, arg: &str) -> Result<Flow> {
    match arg {
        "" => match saved(r) {
            Some(p) if p.status == QUESTION => {
                show(r, &p);
                if let Some(a) = r.ask_line("the model asks before it can plan", "your answer (Esc or empty: later)") {
                    propose(r, &p.task, refine_prompt(&a))?;
                }
            }
            Some(p) => {
                show(r, &p);
                if p.status != "carried out" {
                    let next = decide(r);
                    act(r, &p.task, &p.text, next, false)?;
                }
            }
            None if crate::tui::active() => {
                if let Some(t) = r.ask_line("plan what?", "the model looks around read-only and proposes steps; you choose what happens next") {
                    propose(r, &t, plan_prompt(&t))?;
                }
            }
            None => bail!("usage: /plan TASK — the model investigates read-only and proposes a plan before acting"),
        },
        "go" | "fresh" => {
            let Some(p) = saved(r) else { bail!("no plan kept in this session; /plan TASK makes one") };
            if p.status == QUESTION {
                bail!("there is no plan yet: the model asked questions first; /plan shows them for your answer");
            }
            act(r, &p.task, &p.text, if arg == "go" { Next::Implement } else { Next::Fresh }, false)?;
        }
        "clear" => {
            r.agent.session.remove(Meta::Plan);
            r.agent.session.save_meta()?;
            r.say("plan cleared");
        }
        task => propose(r, task, plan_prompt(task))?,
    }
    Ok(Flow::Continue)
}

/// Planning turns, read-only, until there is a plan the person decides on (or a turn fails: nothing is offered).
fn propose(r: &mut Repl, task: &str, first: String) -> Result<()> {
    let mut msg = first;
    loop {
        let out = r.read_only_turn(&msg)?;
        let text = out.summary.trim().to_string();
        if out.status != Status::Done || text.is_empty() {
            let why = if out.status == Status::Done { "the reply was empty".to_string() } else { format!("the turn ended: {}", out.status) };
            r.say(&format!("no plan ({why}); nothing will be carried out · /plan TASK to try again"));
            return Ok(());
        }
        let question = asks_question(&text);
        save(r, task, &text, if question { QUESTION } else { "proposed" })?;
        if question {
            match r.ask_line("the model asks before it can plan", "your answer (Esc or empty: answer later with /plan)") {
                Some(a) => {
                    msg = refine_prompt(&a);
                    continue;
                }
                None => {
                    r.say("no plan yet: the model's questions wait for your answer · /plan answers them");
                    return Ok(());
                }
            }
        }
        match decide(r) {
            Next::Refine(note) => msg = refine_prompt(&note),
            next => return act(r, task, &text, next, true),
        }
    }
}

fn decide(r: &mut Repl) -> Next {
    let key = r.choice("Carry out this plan?", &[('y', "implement"), ('r', "refine"), ('f', "implement in a fresh session"), ('n', "not now")]);
    match key {
        'y' => Next::Implement,
        'f' => Next::Fresh,
        'r' => match r.ask_line("what should change in the plan?", "a correction, an answer, or a wish") {
            Some(n) => Next::Refine(n),
            None => Next::Later,
        },
        _ => Next::Later,
    }
}

/// `just_made`: the plan is the model's last reply, so "the plan above" names it.
fn act(r: &mut Repl, task: &str, text: &str, next: Next, just_made: bool) -> Result<()> {
    match next {
        Next::Implement => {
            let msg = if just_made {
                "Go ahead and carry out the plan above, then verify it as planned.".to_string()
            } else {
                format!("Carry out this plan, which the person approved, then verify it as planned.\n\nTask: {task}\n\nPlan:\n{text}")
            };
            let out = r.turn(&msg)?;
            if out.status == Status::Done {
                set_status(r, "carried out")?;
            } else {
                set_status(r, "approved")?;
                r.say("the plan is kept · /plan go carries it on");
            }
        }
        Next::Fresh => {
            let id = crate::session::new_session_id();
            // whether it gets done is known in the new session, which records it; this one only says where it went
            set_status(r, &format!("handed to a fresh session ({id})"))?;
            let from = r.agent.session.dir.clone();
            let d = crate::commands::sessions_dir().join(&id);
            r.switch_to(&d, false)?;
            r.say(&format!("fresh session: only the plan and the project's instructions come along (the plan's session: {})",
                           crate::commands::title(&from)));
            save(r, task, text, "approved")?;
            let out = r.turn(&format!(
                "Carry out this plan, which the person approved after it was worked out in another session, then verify it as \
planned. Read what you need first: you start without that session's investigation.\n\nTask: {task}\n\nPlan:\n{text}"
            ))?;
            if out.status == Status::Done {
                set_status(r, "carried out")?;
            } else {
                r.say("the plan is kept in this session · /plan go carries it on");
            }
        }
        Next::Refine(note) => propose(r, task, refine_prompt(&note))?,
        Next::Later => r.say("not carried out · /plan shows it again, /plan go carries it out, /plan TASK starts another"),
    }
    Ok(())
}

fn show(r: &Repl, p: &Saved) {
    crate::out!("{}", r.agent.ui.accent(&format!("plan for: {} ({})", p.task.chars().take(80).collect::<String>(), p.status)));
    for l in p.text.lines() {
        crate::out!("  {l}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_at_the_end_is_seen() {
        assert!(asks_question("I looked around.\n\nShould sessions expire after 30 days?"));
        assert!(asks_question("1. read the code\n**Which database do you use?**\n"));
        assert!(!asks_question("1. add a.rs\n2. test it"));
        assert!(!asks_question("Is it slow? Yes.\n1. cache the result"));
        assert!(!asks_question(""));
    }
}
