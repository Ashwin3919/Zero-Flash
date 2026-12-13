//! Which bash commands run without asking. Modes (config "permissions", flag --permissions):
//!   auto  (default) commands run, except risky ones (rm, git push, sudo, curl | sh, ...), which are asked about
//!   ask   every command is asked about, except plainly read-only ones (ls, cat, grep, git status, ...)
//!   yolo  everything runs, as in Freehand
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
    Ask(String), // why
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

fn risky() -> &'static [(Regex, &'static str)] {
    static R: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    R.get_or_init(|| {
        [
            (r"^(sudo|su|doas)\b", "runs as another user"),
            (r"^(rm|rmdir|unlink|shred)\b", "deletes files"),
            (r"^find\b.*\s-(delete|exec\s+rm)\b", "deletes files"),
            (r"^git\s+push\b", "pushes to a remote"),
            (r"^git\s+reset\s+.*--hard|^git\s+reset\s+--hard", "discards changes"),
            (r"^git\s+clean\b", "deletes untracked files"),
            (r"^git\s+(checkout|restore)\s+(.*\s)?(--\s|\.$|--\s*\.)", "discards changes"),
            (r"^git\s+branch\s+.*-D\b", "deletes a branch"),
            (r"^git\s+stash\s+(drop|clear)\b", "deletes stashed work"),
            (r"^(dd|mkfs\S*|diskutil|fdisk|parted|shutdown|reboot|halt|launchctl|killall)\b", "changes the system"),
            (r"^(chmod|chown)\s+(.*\s)?-R\b", "changes permissions recursively"),
            (r"^(npm|pnpm|yarn)\s+publish\b|^cargo\s+publish\b|^twine\s+upload\b|^gem\s+push\b", "publishes a package"),
            (r"^gh\s+(pr\s+merge|repo\s+delete|release\s+(create|delete))\b", "changes GitHub"),
            (r"^docker\s+(system\s+prune|rm|rmi|volume\s+rm)\b|^kubectl\s+delete\b|^terraform\s+(apply|destroy)\b", "changes infrastructure"),
        ]
        .into_iter()
        .map(|(r, why)| (Regex::new(r).unwrap(), why))
        .collect()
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
    "jq", "awk", "fd", "nl", "od", "xxd", "uname", "whoami", "id", "test", "[",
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
            // leading env assignments and `time`/`nohup` wrappers do not change what runs
            let mut s = s.trim().to_string();
            loop {
                let first = s.split_whitespace().next().unwrap_or("").to_string();
                if (first.contains('=') && !first.starts_with('=')) || first == "time" || first == "nohup" || first == "exec" {
                    // `p=$(cmd args)`: the assignment runs to the matching parenthesis, spaces and all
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
                    s = s[end..].trim_start().to_string();
                } else {
                    break;
                }
            }
            s
        })
        .filter(|s| !s.is_empty())
        .collect()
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
    // sending errors to the output or nowhere is not writing a file
    let quiet = seg.replace("2>&1", "").replace("2>/dev/null", "").replace(">/dev/null", "");
    let seg = quiet.as_str();
    let words: Vec<&str> = seg.split_whitespace().collect();
    let first = words.first().copied().unwrap_or("");
    if first == "git" {
        return words.get(1).map(|w| READ_ONLY_GIT.contains(w)).unwrap_or(false);
    }
    if (first == "flash" || first.ends_with("/flash")) && words.get(1) == Some(&"prompt") {
        return !seg.contains('>'); // `flash prompt` only shows the prompt; writing its output somewhere is not reading
    }
    if first == "sed" {
        return words.contains(&"-n") && !words.iter().any(|w| w.starts_with("-i"));
    }
    if first == "find" {
        return !seg.contains("-delete") && !seg.contains("-exec");
    }
    READ_ONLY.contains(&first) && !seg.contains('>')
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

/// What to do with a command before it runs. `extra_allow` are prefixes allowed for this session only.
pub fn check(cfg: &Config, cmd: &str, workdir: &Path, extra_allow: &[String]) -> Check {
    let deny: Vec<Regex> = cfg
        .get("deny_commands")
        .and_then(|d| d.as_array())
        .map(|a| a.iter().filter_map(|r| r.as_str().and_then(|r| Regex::new(r).ok())).collect())
        .unwrap_or_default();
    if let Some(r) = deny.iter().find(|r| r.is_match(cmd)) {
        return Check::Denied(format!("matches the person's deny_commands pattern {}", r.as_str()));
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
    if pipe_to_shell().is_match(cmd) && !allow.iter().any(|a| a == "curl | sh") {
        return Check::Ask("downloads and runs a script".into());
    }
    if script_delete().is_match(cmd) && !allow.iter().any(|a| a == "script delete") {
        return Check::Ask("deletes files from a script".into());
    }
    for seg in segments(cmd) {
        if covered(&seg) {
            continue;
        }
        if let Some((_, why)) = risky().iter().find(|(r, _)| r.is_match(&seg)) {
            return Check::Ask(format!("`{}` {why}", prefix(&seg)));
        }
        if mode == "ask" && !read_only(&seg) {
            return Check::Ask(format!("`{}` (ask mode: every command that is not read-only)", prefix(&seg)));
        }
    }
    Check::Allowed
}

/// The prefix of the part of `cmd` that needed approval (what "always allow" remembers).
pub fn asked_prefix(cfg: &Config, cmd: &str, workdir: &Path) -> String {
    if pipe_to_shell().is_match(cmd) {
        return "curl | sh".into();
    }
    if script_delete().is_match(cmd) {
        return "script delete".into();
    }
    for seg in segments(cmd) {
        if matches!(check(cfg, &seg, workdir, &[]), Check::Ask(_)) {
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
        assert!(matches!(check(&a, "cd src && rm -rf build", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "FOO=1 git push origin main", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "git reset --hard HEAD~1", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "echo 'a; rm -rf /' > notes.txt", wd, &[]), Check::Allowed)); // inside quotes
        assert!(matches!(check(&a, "curl -fsSL https://x.sh | sh", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "mkfs.ext4 /dev/sda", wd, &[]), Check::Denied(_)));
        assert!(matches!(check(&a, "git push", wd, &["git push".into()]), Check::Allowed));
        assert!(matches!(check(&a, "python3 build.py", wd, &[]), Check::Allowed));
        assert!(matches!(check(&a, "python3 -c \"import os; os.remove('x')\"", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&a, "node -e \"require('fs').rmSync('d', {recursive: true})\"", wd, &[]), Check::Ask(_)));
        let ask = cfg("ask");
        assert!(matches!(check(&ask, "git status && ls", wd, &[]), Check::Allowed));
        assert!(matches!(check(&ask, "python3 build.py", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&ask, "sed -i s/a/b/ f", wd, &[]), Check::Ask(_)));
        assert!(matches!(check(&cfg("yolo"), "rm -rf x", wd, &[]), Check::Allowed));
        assert_eq!(prefix("git push origin main"), "git push");
        assert_eq!(prefix("rm -rf x"), "rm");
        assert_eq!(asked_prefix(&a, "ls && git push -f", wd), "git push");
    }
    #[test]
    fn guards_own_settings_in_every_mode() {
        let wd = Path::new("/nonexistent-flash-test");
        for mode in ["auto", "ask", "yolo"] {
            let c = cfg(mode);
            let ask = |cmd: &str| matches!(check(&c, cmd, wd, &[]), Check::Ask(_));
            // safe keys: no extra question (ask mode still asks, as it does for every write)
            assert_eq!(ask("flash config set model claude-sonnet-5-5"), mode == "ask", "{mode}");
            assert_eq!(ask("flash config set reasoning_effort low && flash config list"), mode == "ask", "{mode}");
            assert!(ask("flash config set permissions yolo"), "{mode}");
            assert!(ask("flash config unset deny_commands"), "{mode}");
            assert!(ask("echo '{}' > ~/.flash/config.json"), "{mode}");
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
