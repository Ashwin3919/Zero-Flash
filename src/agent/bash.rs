//! One bash call: the permission gate (rules, then the person), the pre_bash hook, the sandboxed run, the
//! post_bash hook, and the journal.

use super::{Agent, Fail, Interrupted};
use crate::hooks;
use crate::session::Meta;
use crate::tool::{self, BashError};
use anyhow::Result;
use serde_json::{json, Value};

impl Agent {
    /// A soft approval question: the judge answers it (allowed, or ask the person with its reason), or, when it is
    /// off, the person does.
    fn judge(&mut self, cmd: &str, why: &str) -> Result<crate::permissions::Check, Interrupted> {
        use crate::judge::{self, Verdict};
        use crate::permissions::Check;
        if !judge::enabled(&self.cfg) {
            return Ok(Check::Ask(why.into()));
        }
        let cfg = judge::judge_cfg(&self.cfg);
        let model = cfg.model();
        let verdict = match self.judged.get(cmd) {
            Some((true, reason)) => Verdict::Allow(reason.clone()),
            Some((false, reason)) => Verdict::Ask(reason.clone()),
            None => {
                let text = judge::request(&self.cfg.workdir(), &self.session.person_messages(3), cmd, why);
                let items = vec![self.provider.user(&text)];
                let v = match self.call_once(&cfg, judge::PROMPT, Some(&items), &[], "judge") {
                    Ok((r, latency)) => {
                        self.account(&r, latency, "judge", &cfg);
                        let (_, _, answer) = self.provider.digest(&r, false);
                        judge::parse(&answer)
                    }
                    Err(Fail::Cancelled) => return Err(Interrupted),
                    Err(Fail::Model(e)) => {
                        let first: String = e.text().lines().next().unwrap_or("").chars().take(100).collect();
                        Verdict::Ask(format!("the check could not run ({first})"))
                    }
                };
                let (allowed, reason) = match &v {
                    Verdict::Allow(r) => (true, r.clone()),
                    Verdict::Ask(r) => (false, r.clone()),
                };
                self.session.journal("judged", json!({"command": cmd, "flagged": why, "allowed": allowed, "reason": reason, "model": model}));
                self.judged.insert(cmd.to_string(), (allowed, reason));
                v
            }
        };
        Ok(match verdict {
            Verdict::Allow(reason) => {
                self.ui.info(&format!("✓ allowed by {model}: {reason}"));
                Check::Allowed
            }
            Verdict::Ask(reason) => Check::Ask(format!("{why} · {model}: {reason}")),
        })
    }

    pub(super) fn run_bash(&mut self, args: &Value, k: usize) -> Result<String, Interrupted> {
        let previous_failure = self.last_bash_failure.take();
        let outfile = self.session.out_dir.join(format!("t{:03}_c{k}.txt", self.session.n(Meta::Turn)));
        let cmd = args["command"].as_str().unwrap_or("").to_string();
        let workdir = self.cfg.workdir();
        self.ui.tool_start(args["description"].as_str().unwrap_or(""), &cmd);
        let payload = json!({"command": cmd, "cwd": workdir.display().to_string(), "session": self.session.dir.display().to_string()});
        // a change to a prompt file that the person approved: its new text counts as approved too; any other change
        // to one leaves it unapproved, so it is not used
        let mut prompt_edit = false;
        let prompts_before = crate::prompts::fingerprint(&workdir);
        let mut check = crate::permissions::check(&self.cfg, &cmd, &workdir, &self.session_allow);
        if let crate::permissions::Check::Judge(why) = &check {
            let why = why.clone();
            check = self.judge(&cmd, &why)?;
        }
        match check {
            crate::permissions::Check::Allowed => {}
            crate::permissions::Check::Denied(why) => {
                self.session.journal("tool_blocked", json!({"reason": why}));
                self.ui.tool_end(1, 0.0, false, &format!("refused: {why}"));
                return Ok(format!("bash: refused: this command {why}; nothing was run"));
            }
            crate::permissions::Check::Ask(why) | crate::permissions::Check::Judge(why) => {
                let answer = match self.approver.as_mut() {
                    Some(ask) => ask(&cmd, &why),
                    None => crate::permissions::Approval::Deny,
                };
                if self.cancelled() {
                    return Err(Interrupted);
                }
                if !matches!(answer, crate::permissions::Approval::Deny) {
                    prompt_edit = crate::permissions::guard(&cmd).is_some_and(|g| g.contains("system prompt"));
                }
                match answer {
                    crate::permissions::Approval::Allow => {
                        self.session.journal("approved", json!({"command": cmd, "always": false}));
                    }
                    crate::permissions::Approval::AllowAlways if crate::permissions::guard(&cmd).is_some() => {
                        // a guarded settings change is approved once, never remembered
                        self.session.journal("approved", json!({"command": cmd, "always": false}));
                    }
                    crate::permissions::Approval::AllowAlways => {
                        let p = crate::permissions::asked_prefix(&self.cfg, &cmd, &workdir);
                        let _ = crate::permissions::remember(&workdir, &p);
                        self.session_allow.push(p.clone());
                        self.session.journal("approved", json!({"command": cmd, "always": p}));
                    }
                    crate::permissions::Approval::Deny => {
                        let interactive = self.approver.is_some();
                        self.session.journal("tool_blocked", json!({"reason": why, "asked": interactive}));
                        self.ui.tool_end(1, 0.0, false, "not allowed");
                        return Ok(if interactive {
                            format!("bash: the person said no to this command ({why}); nothing was run. Respect that: do not reach the same \
result another way (another command, a script, a different tool). Continue without it, or stop and ask them.")
                        } else {
                            format!("bash: this command needs the person's approval ({why}) and nobody can be asked in this run \
(permissions mode {}); nothing was run. Do not reach the same result another way; finish what you can without it and \
say in your reply what needs to be run.", crate::permissions::mode(&self.cfg))
                        });
                    }
                }
            }
        }
        if let Some(reason) = hooks::run("pre_bash", payload, &workdir, true) {
            self.session.journal("tool_blocked", json!({"reason": reason}));
            self.ui.tool_end(1, 0.0, false, &format!("blocked by hook: {reason}"));
            return Ok(format!("bash: blocked by hook: {reason}"));
        }
        let sandbox = crate::sandbox::Sandbox::from_config(&self.cfg, &workdir, &self.session.dir, self.plan_mode);
        let r = tool::run_bash(args, &tool::BashRun {
            default_timeout: self.cfg.u64("bash_timeout_s").unwrap_or(120),
            workdir: &workdir,
            outfile: &outfile,
            session_dir: &self.session.dir,
            max_chars: self.cfg.u64("tool_output_max_chars").unwrap_or(40000) as usize,
            cancel: &self.cancel,
            sandbox: &sandbox,
        });
        match r {
            Ok(o) => {
                self.session.add(Meta::BashCalls, 1);
                self.session.journal("tool_result", json!({"tool": "bash", "exit_code": o.exit_code, "killed": o.killed,
                    "duration_s": (o.duration * 10.0).round() / 10.0, "chars": o.chars, "output": outfile.display().to_string()}));
                hooks::run("post_bash", json!({"command": cmd, "exit_code": o.exit_code, "duration_s": o.duration,
                    "session": self.session.dir.display().to_string()}), &workdir, false);
                self.ui.tool_end(o.exit_code, o.duration, o.killed, &o.text);
                let after = crate::prompts::fingerprint(&workdir);
                let changed = [(after.0 != prompts_before.0 && after.0.is_some(), false), (after.1 != prompts_before.1 && after.1.is_some(), true)];
                if changed.iter().any(|(c, _)| *c) {
                    self.session.journal("prompt_changed", json!({"command": cmd, "approved": prompt_edit}));
                    if prompt_edit {
                        for (_, global) in changed.iter().filter(|(c, _)| *c) {
                            let _ = crate::prompts::approve(&workdir, *global);
                        }
                        self.ui.info("the prompt changed: /restart to use it (the conversation is kept)");
                        return Ok(format!("{}\n[flash: the prompt changed with the person's approval; it takes effect when they run /restart]", o.text));
                    }
                    self.ui.info("a prompt file changed without your approval, so it is not used: /prompt trust to approve it");
                    return Ok(format!("{}\n[flash: a prompt file changed without the person's approval, so it is not used. \
Changes to the prompt need their approval: tell them what you changed and ask them to run /prompt trust, then /restart]", o.text));
                }
                if o.exit_code == 0 {
                    let applied = crate::selfconfig::apply_live(&crate::permissions::segments(&cmd), &mut self.cfg);
                    if !applied.is_empty() {
                        self.session.journal("settings_changed", json!({"keys": applied}));
                        let now: Vec<String> = applied.iter().map(|k| format!("{k} = {}", self.cfg.get(k).cloned().unwrap_or(Value::Null))).collect();
                        self.ui.info(&format!("settings changed: {}", now.join(", ")));
                        return Ok(format!("{}\n[flash: applied to this session from now on: {}]", o.text, now.join(", ")));
                    }
                } else {
                    let failure = crate::session::sha_json(&(&cmd, o.exit_code, o.output_without_timing()));
                    let repeated = previous_failure.as_ref() == Some(&failure);
                    self.last_bash_failure = Some(failure);
                    if repeated {
                        return Ok(format!("{}\n[flash: this command failed the same way twice. Check the cause before retrying.]", o.text));
                    }
                }
                Ok(o.text)
            }
            Err(BashError::Cancelled) => Err(Interrupted),
            Err(BashError::Usage(msg)) => Ok(msg),
            Err(BashError::Io(e)) => {
                let msg = format!("bash: the tool call failed ({e})");
                self.session.journal("tool_error", json!({"tool": "bash", "error": msg}));
                Ok(msg)
            }
        }
    }
}
