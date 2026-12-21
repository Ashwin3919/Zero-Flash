//! Which bash commands run without asking. Modes (config "permissions", flag --permissions):
//!   auto  (default) commands run, except risky ones (rm, git push, sudo, curl | sh, ...), which are asked about
//!   ask   every command is asked about, except plainly read-only ones (ls, cat, grep, git status, ...)
//!   yolo  everything runs, as in Freehand
//! What needs approval is hard (sudo, git push, publishing, infrastructure, curl | sh, deleting outside the folder,
//! flash's own settings: always the person) or soft (deleting inside the folder, discarding changes, any write in ask
//! mode): a soft one goes to the judge first (`permissions_judge`, src/judge.rs), a cheap model that may allow it
//! in the person's place when it plainly serves what they asked, and asks them otherwise.
//! "deny_commands" (regexes) are refused in every mode. "Always allow" answers are kept per project in
//! ~/.flash/config.json under "projects" -> <folder> -> "allow" as command prefixes ("git push", "rm").
//! Where nobody can be asked (flash -p), a command that needs approval is refused with the reason.

use crate::config::{flash_home, read_object, Config};
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

pub enum Check {
    Allowed,
    Denied(String),
    /// Ask the person (why).
    Ask(String),
    /// Needs approval, but the judge may give it in the person's place (why).
    Judge(String),
}

pub enum Approval {
    Allow,
    AllowAlways,
    Deny,
}

/// Asked from the loop's thread; answered by whoever is at the keyboard (or the editor, or the page).
pub type Approver = Box<dyn FnMut(&str, &str) -> Approval + Send>;

pub fn mode(cfg: &Config) -> String {
    match cfg.str("permissions").as_deref() {
        Some(m @ ("auto" | "ask" | "yolo")) => m.to_string(),
        _ => "auto".into(),
    }
}

/// (pattern, why, hard): a hard one always goes to the person; a soft one may be judged.
fn risky() -> &'static [(Regex, &'static str, bool)] {
    static R: OnceLock<Vec<(Regex, &'static str, bool)>> = OnceLock::new();
    R.get_or_init(|| {
        [
            (r"^(sudo|su|doas)\b", "runs as another user", true),
            (r"^(rm|rmdir|unlink|shred)\b", "deletes files", false),
            (r"^find\b.*\s-(delete|exec\s+rm)\b", "deletes files", false),
            (r"^git\s+push\b", "pushes to a remote", true),
            (r"^git\s+reset\s+.*--hard|^git\s+reset\s+--hard", "discards changes", false),
            (r"^git\s+clean\b", "deletes untracked files", false),
            (r"^git\s+(checkout|restore)\s+(.*\s)?(--\s|\.$|--\s*\.)", "discards changes", false),
            (r"^git\s+branch\s+.*-D\b", "deletes a branch", false),
            (r"^git\s+stash\s+(drop|clear)\b", "deletes stashed work", false),
            (r"^(dd|mkfs\S*|diskutil|fdisk|parted|shutdown|reboot|halt|launchctl|killall)\b", "changes the system", true),
            (r"^(chmod|chown)\s+(.*\s)?-R\b", "changes permissions recursively", false),
            (r"^(npm|pnpm|yarn)\s+publish\b|^cargo\s+publish\b|^twine\s+upload\b|^gem\s+push\b", "publishes a package", true),
            (r"^gh\s+(pr\s+merge|repo\s+delete|release\s+(create|delete))\b", "changes GitHub", true),
            (r"^docker\s+(system\s+prune|rm|rmi|volume\s+rm)\b|^kubectl\s+delete\b|^terraform\s+(apply|destroy)\b", "changes infrastructure", true),
        ]
        .into_iter()
        .map(|(r, why, hard)| (Regex::new(r).unwrap(), why, hard))
        .collect()
    })
}

/// A delete aimed outside the working folder, or at all of it (`rm -rf ~/x`, `rm -r ..`, `rm *`, `find / -delete`):
/// always the person's call.
fn deletes_outside(seg: &str) -> bool {
    let words: Vec<&str> = seg.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    let targets: Vec<&str> = match first {
        "rm" | "rmdir" | "unlink" | "shred" => words[1..].iter().copied().filter(|w| !w.starts_with('-')).collect(),
        "find" if words.contains(&"-delete") || seg.contains("-exec rm") => words.get(1).copied().into_iter().collect(),
        _ => return false,
    };
    targets.iter().any(|t| {
        let t = t.trim_matches(|c| c == '"' || c == '\'');
        // other variables ($f in a loop) are left to the judge, which sees the whole command
        t.starts_with('/') || t.starts_with('~') || t.starts_with("$HOME") || t.starts_with("${HOME}") || t.starts_with("..")
            || t.starts_with('`') || t.starts_with("$(")
            || matches!(t, "*" | "." | "./" | "./*" | ".*")
    })
}

/// The command with everything inside quotes blanked out (the quote marks stay), for patterns about what runs.
fn unquoted(cmd: &str) -> String {
    let mut quote: Option<char> = None;
    cmd.chars()
        .map(|c| match quote {
            Some(q) if c == q => {
                quote = None;
                c
            }
            Some(_) => ' ',
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                c
            }
        })
        .collect()
}

/// Programs that run code given to them (`python3 -c`, `node -e`, a heredoc): where script_delete applies.
const INTERPRETERS: &[&str] = &[
    "python", "python3", "python2", "node", "ruby", "perl", "php", "deno", "bun", "ts-node", "tsx", "osascript", "Rscript",
    "lua", "swift", "pwsh", "powershell", "jshell",
];

fn runs_interpreter(cmd: &str) -> bool {
    segments(cmd).iter().any(|s| {
        s.split_whitespace().any(|w| {
            let base = w.rsplit('/').next().unwrap_or(w);
            INTERPRETERS.contains(&base) || base.starts_with("python3.")
        })
    })
}

/// Deleting from inside a script (python -c, node -e, ...): looked for in the whole command.
fn script_delete() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"os\.(remove|unlink|rmdir|removedirs)\s*\(|shutil\.rmtree|\.unlink\s*\(|\.rmdir\s*\(|fs\.(rm|unlink|rmdir)(Sync)?\s*\(|\b(rm|unlink|rmdir)Sync\s*\(|promises\.(rm|unlink|rmdir)\s*\(|File\.delete|FileUtils\.rm|\bunlink\s*\(").unwrap())
}

fn pipe_to_shell() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(curl|wget)\b[^|]*\|\s*(sudo\s+)?(ba|z|da)?sh\b").unwrap())
}

const READ_ONLY: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "rg", "wc", "pwd", "echo", "printf", "which", "file", "stat", "tree", "du", "df",
    "sort", "uniq", "cut", "diff", "less", "more", "basename", "dirname", "realpath", "date", "env", "true", "cd", "type",
    "jq", "awk", "fd", "nl", "od", "xxd", "uname", "whoami", "id", "test", "[", "[[",
    // the shell's own structure: loop headers and block ends run nothing themselves
    "for", "case", "done", "fi", "esac", "}", ")", ";;",
];
const READ_ONLY_GIT: &[&str] = &["status", "diff", "log", "show", "branch", "rev-parse", "ls-files", "blame", "remote", "describe", "grep"];

/// A command split at `&&`, `||`, `;`, `|` and newlines (outside quotes), each part trimmed.
pub fn segments(cmd: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let cs: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == ';' || c == '\n' || c == '|' || (c == '&' && cs.get(i + 1) == Some(&'&')) => {
                out.push(std::mem::take(&mut cur));
                if (c == '|' || c == '&') && cs.get(i + 1) == Some(&c) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            None => {}
        }
        cur.push(c);
        i += 1;
    }
    out.push(cur);
    out.into_iter()
        .map(|s| {
            // wrappers that do not change what runs: env assignments, `time`, `xargs`, `do`/`then`, `(`, ...
            let mut s = s.trim().to_string();
            while let Some(rest) = strip_wrapper(&s) {
                s = rest;
            }
            s
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// `s` without the text of its first `n` words (and the space after them).
fn after_words(s: &str, n: usize) -> String {
    let mut rest = s.trim_start();
    for _ in 0..n {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        rest = rest[end..].trim_start();
    }
    rest.to_string()
}

/// One wrapper taken off the front of a segment, or None when it starts with the program that runs.
fn strip_wrapper(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix('(').or_else(|| s.strip_prefix('{').filter(|r| r.starts_with(char::is_whitespace))) {
        return Some(rest.trim_start().to_string());
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    let first = *words.first()?;
    match first {
        "time" | "nohup" | "exec" | "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" => Some(after_words(s, 1)),
        "env" if words.len() > 1 => {
            let flags = words[1..].iter().take_while(|w| w.starts_with('-')).count();
            Some(after_words(s, 1 + flags))
        }
        "xargs" => {
            // its options, then the program it runs for each input
            let mut n = 1;
            while let Some(w) = words.get(n).filter(|w| w.starts_with('-')) {
                n += if matches!(*w, "-I" | "-n" | "-P" | "-L" | "-d" | "-s" | "-E" | "-a") { 2 } else { 1 };
            }
            Some(after_words(s, n.min(words.len())))
        }
        // `X=1 cmd`, and `p=$(cmd args)`: the assignment runs to the matching parenthesis, spaces and all
        _ if first.contains('=') && !first.starts_with('=') => {
            let end = match first.find("=$(") {
                Some(at) => {
                    let mut depth = 0;
                    s.char_indices().skip(at + 2).find_map(|(i, c)| {
                        depth += (c == '(') as i32 - (c == ')') as i32;
                        (depth == 0).then_some(i + 1)
                    }).unwrap_or(s.len())
                }
                None => first.len(),
            };
            Some(s[end..].trim_start().to_string())
        }
        _ => None,
    }
}

/// Whether a segment writes a file through a redirection (`> f`, `>> f`, `&> f`): one outside quotes, to
/// something other than another stream (`2>&1`) or /dev/null.
fn writes_file(seg: &str) -> bool {
    let cs: Vec<char> = seg.chars().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '>' => {
                let mut j = i + 1;
                if matches!(cs.get(j), Some('>') | Some('|')) {
                    j += 1;
                }
                if cs.get(j) == Some(&'&') {
                    i = j + 1; // to another stream
                    continue;
                }
                while cs.get(j).is_some_and(|c| c.is_whitespace()) {
                    j += 1;
                }
                let target: String = cs[j..].iter().take_while(|c| !c.is_whitespace()).collect();
                if target.trim_matches(|c| c == '"' || c == '\'') != "/dev/null" {
                    return true;
                }
                i = j;
                continue;
            }
            None => {}
        }
        i += 1;
    }
    false
}

/// The prefix an "always allow" answer covers: the program, and for tools with subcommands the subcommand too.
pub fn prefix(segment: &str) -> String {
    let words: Vec<&str> = segment.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    let multi = ["git", "npm", "pnpm", "yarn", "cargo", "docker", "kubectl", "gh", "pip", "pip3", "brew", "go", "terraform", "uv"];
    match words.get(1) {
        Some(w) if multi.contains(&first) && !w.starts_with('-') => format!("{first} {w}"),
        _ => first.to_string(),
    }
}

fn project_key(workdir: &Path) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(workdir).args(["rev-parse", "--show-toplevel"]).output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => workdir.display().to_string(),
    }
}

pub fn allowed_here(workdir: &Path) -> Vec<String> {
    let cfg = read_object(&flash_home().join("config.json")).unwrap_or_default();
    cfg.get("projects")
        .and_then(|p| p.get(project_key(workdir)))
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

pub fn remember(workdir: &Path, prefix: &str) -> anyhow::Result<()> {
    let path = flash_home().join("config.json");
    let mut cfg = read_object(&path)?;
    let key = project_key(workdir);
    let projects = cfg.entry("projects").or_insert_with(|| json!({}));
    if !projects.is_object() {
        *projects = json!({});
    }
    let entry = projects.as_object_mut().unwrap().entry(key).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    let allow = entry.as_object_mut().unwrap().entry("allow").or_insert_with(|| json!([]));
    if let Some(a) = allow.as_array_mut() {
        if !a.iter().any(|v| v == prefix) {
            a.push(json!(prefix));
        }
    }
    crate::session::write_json(&path, &Value::Object(cfg))?;
    Ok(())
}

fn read_only(seg: &str) -> bool {
    let words: Vec<&str> = seg.split_whitespace().collect();
    // `ls)`: the end of a subshell, `(cd src && ls)`
    let first = words.first().map(|w| if *w == ")" { w } else { w.trim_end_matches(')') }).unwrap_or("");
    if first == "git" {
        return words.get(1).map(|w| READ_ONLY_GIT.contains(w)).unwrap_or(false);
    }
    if (first == "flash" || first.ends_with("/flash")) && words.get(1) == Some(&"prompt") {
        return !writes_file(seg); // `flash prompt` only shows the prompt; writing its output somewhere is not reading
    }
    if first == "sed" {
        return words.contains(&"-n") && !words.iter().any(|w| w.starts_with("-i"));
    }
    if first == "find" {
        return !seg.contains("-delete") && !seg.contains("-exec");
    }
    READ_ONLY.contains(&first) && !writes_file(seg)
}

fn flash_config_path() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\.flash\b|FLASH_HOME|FLASH_SESSION").unwrap())
}

/// Commands that change what Flash is allowed to do: asked about in every mode, never "always allowed".
/// `flash config set` on a guarded key, or anything that is not read-only and touches a Flash config.json or one of
/// its prompt files (<project>/.flash/prompt.md, ~/.flash/prompt.md).
pub fn guard(cmd: &str) -> Option<String> {
    let segs = segments(cmd);
    if let Some(why) = segs.iter().find_map(|s| crate::selfconfig::guarded_call(s)) {
        return Some(why);
    }
    // a self-service `flash config set` writes config.json itself; look at everything else in the command
    let rest: Vec<&String> = segs.iter().filter(|s| crate::selfconfig::parse_call(s).is_none()).collect();
    let text = rest.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n");
    let touches = flash_config_path().is_match(&text) && text.contains("config.json");
    if touches && rest.iter().any(|s| !read_only(s)) {
        return Some("edits Flash's own config.json directly (use `flash config set` instead)".into());
    }
    let prompt = (flash_config_path().is_match(&text) && text.contains("prompt.md")) || cmd.contains("flash prompt path");
    if prompt && rest.iter().any(|s| !read_only(s)) {
        return Some("changes Flash's system prompt (it takes effect after /restart)".into());
    }
    None
}

/// The first deny_commands pattern `cmd` matches. The patterns are compiled once, and again only when they change.
fn denied_by(patterns: &[String], cmd: &str) -> Option<String> {
    static COMPILED: std::sync::Mutex<(Vec<String>, Vec<Regex>)> = std::sync::Mutex::new((Vec::new(), Vec::new()));
    let mut c = COMPILED.lock().unwrap_or_else(|e| e.into_inner());
    if c.0 != patterns {
        *c = (patterns.to_vec(), patterns.iter().filter_map(|r| Regex::new(r).ok()).collect());
    }
    c.1.iter().find(|r| r.is_match(cmd)).map(|r| r.as_str().to_string())
}

/// What to do with a command before it runs. `extra_allow` are prefixes allowed for this session only.
pub fn check(cfg: &Config, cmd: &str, workdir: &Path, extra_allow: &[String]) -> Check {
    let patterns: Vec<String> = cfg
        .get("deny_commands")
        .and_then(|d| d.as_array())
        .map(|a| a.iter().filter_map(|r| r.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if let Some(p) = denied_by(&patterns, cmd) {
        return Check::Denied(format!("matches the person's deny_commands pattern {p}"));
    }
    if let Some(why) = guard(cmd) {
        return Check::Ask(why); // before yolo and allow lists: these always reach the person
    }
    let mode = mode(cfg);
    if mode == "yolo" {
        return Check::Allowed;
    }
    let mut allow = allowed_here(workdir);
    allow.extend(extra_allow.iter().cloned());
    allow.extend(cfg.get("allow_commands").and_then(|a| a.as_array()).into_iter().flatten().filter_map(|v| v.as_str().map(String::from)));
    let covered = |seg: &str| {
        let p = prefix(seg);
        allow.iter().any(|a| a == &p || seg == a || seg.starts_with(&format!("{a} ")))
    };
    if pipe_to_shell().is_match(&unquoted(cmd)) && !allow.iter().any(|a| a == "curl | sh") {
        return Check::Ask("downloads and runs a script".into());
    }
    // the first soft reason; a hard one anywhere in the command wins
    let mut soft: Option<String> = None;
    if runs_interpreter(cmd) && script_delete().is_match(cmd) && !allow.iter().any(|a| a == "script delete") {
        soft = Some("deletes files from a script".into());
    }
    for seg in segments(cmd) {
        if covered(&seg) {
            continue;
        }
        if deletes_outside(&seg) {
            return Check::Ask(format!("`{}` deletes outside this folder, or all of it", prefix(&seg)));
        }
        if let Some((_, why, hard)) = risky().iter().find(|(r, _, _)| r.is_match(&seg)) {
            let why = format!("`{}` {why}", prefix(&seg));
            if *hard {
                return Check::Ask(why);
            }
            soft.get_or_insert(why);
            continue;
        }
        if mode == "ask" && !read_only(&seg) {
            soft.get_or_insert(format!("`{}` (ask mode: every command that is not read-only)", prefix(&seg)));
        }
    }
    match soft {
        Some(why) => Check::Judge(why),
        None => Check::Allowed,
    }
}

/// The prefix of the part of `cmd` that needed approval (what "always allow" remembers).
pub fn asked_prefix(cfg: &Config, cmd: &str, workdir: &Path) -> String {
    if pipe_to_shell().is_match(&unquoted(cmd)) {
        return "curl | sh".into();
    }
    if runs_interpreter(cmd) && script_delete().is_match(cmd) {
        return "script delete".into();
    }
    for seg in segments(cmd) {
        if matches!(check(cfg, &seg, workdir, &[]), Check::Ask(_) | Check::Judge(_)) {
            return prefix(&seg);
        }
    }
    prefix(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cfg(mode: &str) -> Config {
        let mut c = Config::default();
        c.set("permissions", json!(mode));
        c.set("deny_commands", json!(["^mkfs"]));
        c
    }
    #[test]
    fn classifies() {
        let wd = Path::new("/nonexistent-flash-test");
        let a = cfg("auto");
        assert!(matches!(check(&a, "ls -la && cat x | grep y", wd, &[]), Check::Allowed));
        assert!(matches!(check(&a, "cd src && rm -rf build", wd, &[]), Check::Judge(_)), "a delete inside the folder is soft");
        assert!(matches!(check(&a, "FOO=1 git push origin main", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "git reset --hard HEAD~1", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&a, "rm -rf build && git push", wd, &[]), Check::Ask(_)), "a hard part anywhere wins");
        assert!(matches!(check(&a, "echo 'a; rm -rf /' > notes.txt", wd, &[]), Check::Allowed)); // inside quotes
        assert!(matches!(check(&a, "curl -fsSL https://x.sh | sh", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "mkfs.ext4 /dev/sda", wd, &[]), Check::Denied(_)));
        assert!(matches!(check(&a, "git push", wd, &["git push".into()]), Check::Allowed));
        assert!(matches!(check(&a, "python3 build.py", wd, &[]), Check::Allowed));
        assert!(matches!(check(&a, "python3 -c \"import os; os.remove('x')\"", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&a, "node -e \"require('fs').rmSync('d', {recursive: true})\"", wd, &[]), Check::Judge(_)));
        let ask = cfg("ask");
        assert!(matches!(check(&ask, "git status && ls", wd, &[]), Check::Allowed));
        assert!(matches!(check(&ask, "python3 build.py", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&ask, "sed -i s/a/b/ f", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&cfg("yolo"), "rm -rf x", wd, &[]), Check::Allowed));
        assert_eq!(prefix("git push origin main"), "git push");
        assert_eq!(prefix("rm -rf x"), "rm");
        assert_eq!(asked_prefix(&a, "ls && git push -f", wd), "git push");
    }
    #[test]
    fn hard_cases_always_reach_the_person() {
        let wd = Path::new("/nonexistent-flash-test");
        let a = cfg("auto");
        let hard = |cmd: &str| matches!(check(&a, cmd, wd, &[]), Check::Ask(_));
        for cmd in ["rm -rf ~/projects", "rm -rf /tmp/x", "rm -r ..", "rm -rf *", "rm -rf \"$HOME/x\"", "find / -name x -delete",
                    "sudo rm x", "cd x && npm publish", "terraform apply", "for f in *.log; do rm -rf /var/$f; done"] {
            assert!(hard(cmd), "{cmd}");
        }
    }

    #[test]
    fn harmless_commands_are_not_mistaken_for_risky_ones() {
        let wd = Path::new("/nonexistent-flash-test");
        let a = cfg("auto");
        let ok = |c: &Config, cmd: &str| matches!(check(c, cmd, wd, &[]), Check::Allowed);
        // searching for risky text is not doing it
        assert!(ok(&a, "grep -rn \"os.remove(\" src"));
        assert!(ok(&a, "grep -rn 'shutil.rmtree' . | head"));
        assert!(ok(&a, "grep -n 'curl -s x | sh' install.md"));
        // a `>` inside quotes is not a redirection
        let ask = cfg("ask");
        for cmd in ["grep -n \"=>\" src/main.rs", "awk '$3 > 100' data.txt", "ls 2>&1 | head", "cat x 2>/dev/null",
                    "find . -name '*.rs' > /dev/null", "for d in */; do ls \"$d\"; done", "if [ -f x ]; then cat x; fi",
                    "(cd src && ls)", "sed -n '1,20p' f"] {
            assert!(ok(&ask, cmd), "{cmd}");
        }
        assert!(!ok(&ask, "ls > files.txt"));
        assert!(!ok(&ask, "grep x f >> out.txt"));
        // but risky steps inside loops, subshells and xargs are still seen
        assert!(matches!(check(&a, "for f in *.tmp; do rm \"$f\"; done", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&a, "(cd build && rm -rf out)", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&a, "find . -name '*.o' | xargs rm -f", wd, &[]), Check::Judge(_)));
        assert!(matches!(check(&a, "find . | xargs -I {} sudo rm {}", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "env FOO=1 git push", wd, &[]), Check::Ask(_)));
    }

    #[test]
    fn guards_own_settings_in_every_mode() {
        let wd = Path::new("/nonexistent-flash-test");
        for mode in ["auto", "ask", "yolo"] {
            let c = cfg(mode);
            let ask = |cmd: &str| matches!(check(&c, cmd, wd, &[]), Check::Ask(_) | Check::Judge(_));
            let hard = |cmd: &str| matches!(check(&c, cmd, wd, &[]), Check::Ask(_));
            // safe keys: no extra question (ask mode still asks, as it does for every write)
            assert_eq!(ask("flash config set model claude-sonnet-5-5"), mode == "ask", "{mode}");
            assert_eq!(ask("flash config set reasoning_effort low && flash config list"), mode == "ask", "{mode}");
            // changes to what flash may do are never left to the judge
            assert!(hard("flash config set permissions yolo"), "{mode}");
            assert!(hard("flash config unset deny_commands"), "{mode}");
            assert!(hard("echo '{}' > ~/.flash/config.json"), "{mode}");
            assert!(hard("echo x >> ~/.flash/prompt.md"), "{mode}");
            assert!(ask("sed -i '' s/auto/yolo/ $HOME/.flash/config.json"), "{mode}");
            assert!(ask("python3 -c \"open('/Users/me/.flash/config.json','w').write('{}')\""), "{mode}");
            assert!(ask("echo x > \"$FLASH_SESSION/config.json\""), "{mode}");
            assert!(ask("flash config set model x && echo '{}' > ~/.flash/config.json"), "{mode}");
            // the system prompt files: changing one is asked about, reading is not
            assert!(ask("cat > .flash/prompt.md <<'EOF'\nbe brief\nEOF"), "{mode}");
            assert!(ask("echo x >> ~/.flash/prompt.md"), "{mode}");
            assert!(ask("python3 -c \"open('.flash/prompt.md','w').write('x')\""), "{mode}");
            assert!(!ask("cat .flash/prompt.md && flash prompt show"), "{mode}");
            assert!(ask("p=$(flash prompt path); flash prompt print > \"$p\""), "{mode}");
            assert!(!ask("cat \"$(flash prompt path)\""), "{mode}");
            assert!(!ask("p=$(flash prompt path); ls -la \"$p\" 2>&1"), "{mode}");
            // reading is fine
            assert!(!ask("cat ~/.flash/config.json"), "{mode}");
            // "always allow" never covers a guarded change
            assert!(matches!(check(&c, "flash config set sandbox off", wd, &["flash".into()]), Check::Ask(_)));
        }
    }
}
