//! The context block sent once, in front of the first message, as Freehand does (session.context_block):
//! where the model is (cwd, OS, shell, date, git repository) and the person's and project's instruction files.
//! Without it the model has to discover its working directory, which costs turns.

use crate::config::flash_home;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROJECT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"]; // per directory, the first that exists
const MAX_CHARS: usize = 40_000;

/// Context windows Freehand knows by name (session.CONTEXT_WINDOWS), for the status line.
pub const CONTEXT_WINDOWS: &[(&str, u64)] = &[
    ("gpt-6.2-astra", 1050000), ("gpt-6.2-sol", 1050000), ("gpt-6.1-terra", 1050000), ("gpt-6.1-sol", 500000),
    ("gpt-6-astra", 272000), ("gpt-6-sol", 272000), ("gpt-6-luna", 272000), ("gpt-5.6-sol", 272000),
    ("gpt-5.6-terra", 272000), ("gpt-5.6-luna", 272000),
    ("claude-fable-5-2", 1000000), ("claude-fable-5-1", 1000000), ("claude-fable-5", 1000000),
    ("claude-opus-5-5", 1000000), ("claude-opus-5", 1000000), ("claude-opus-4-8", 1000000),
    ("claude-opus-4-7", 1000000), ("claude-opus-4-6", 1000000), ("claude-sonnet-4-6", 1000000),
    ("claude-sonnet-5-5", 1000000), ("claude-sonnet-5", 1000000), ("claude-haiku-5-5", 1000000),
    ("claude-haiku-4-5", 200000), ("claude-sonnet-4-5", 200000), ("claude-opus-4-5", 200000),
    ("gemini-4-neon", 1048576), ("gemini-4-hydrogen", 1048576), ("gemini-4-carbon", 1048576),
    ("gemini-4-argon", 1048576), ("gemini-3.8-flash", 1048576), ("gemini-3.1-pro-preview", 1048576),
    ("gemini-2.5-pro", 1048576), ("gemini-2.5-flash", 1048576),
    ("deepseek-v4-pro", 1048576), ("deepseek-v4.1-flash", 1048576), ("deepseek-v4-flash", 1048576),
    ("deepseek-chat", 128000), ("deepseek-reasoner", 128000),
    ("kimi-k3.1-pro", 1048576), ("kimi-k3", 1048576), ("kimi-k2.7-code", 262144), ("kimi-k2.6", 262144),
    ("qwen4-max", 1000000), ("qwen3.8-max", 1000000), ("qwen3.8-flash", 1000000),
    ("glm-5.3", 1048576), ("glm-5.3-flash", 1048576), ("glm-5", 200000), ("glm-4.7", 200000),
    ("minimax-m3", 1000000), ("minimax-m3.1-flash", 1048576),
    // From Freehand's bundled model metadata (model-metadata.json), which it consults after this table.
    ("deepseek-v4.1-flash-1017", 256000),
];

/// The model's own name without a gateway or provider prefix: gw-gpt-6-astra -> gpt-6-astra.
pub fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or("");
    let slug = name.rsplit('/').next().unwrap_or("").split(':').next().unwrap_or("");
    let low = slug.to_lowercase();
    if CONTEXT_WINDOWS.iter().any(|(k, _)| *k == low) {
        return low;
    }
    for fam in ["claude-", "gemini-", "deepseek-", "kimi-", "qwen", "glm-", "minimax-", "grok-"] {
        if let Some(i) = low.find(fam) {
            return low[i..].to_string();
        }
    }
    CONTEXT_WINDOWS
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| low.ends_with(&format!("-{k}")))
        .max_by_key(|k| k.len())
        .map(String::from)
        .unwrap_or_else(|| slug.to_string())
}

pub fn context_window(model: &str) -> Option<u64> {
    let bm = base_model(model);
    CONTEXT_WINDOWS.iter().find(|(k, _)| *k == model || *k == bm).map(|(_, w)| *w)
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = Command::new("git").arg("-C").arg(cwd).args(["rev-parse", "--show-toplevel"]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then(|| PathBuf::from(s))
}

fn os_name() -> String {
    let arch = std::env::consts::ARCH.replace("aarch64", "arm64");
    if cfg!(target_os = "macos") {
        let v = Command::new("sw_vers").arg("-productVersion").output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        format!("macOS {v} ({arch})")
    } else {
        let r = Command::new("uname").arg("-r").output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        format!("Linux {r} ({arch})")
    }
}

fn today() -> String {
    let out = Command::new("date").arg("+%Y-%m-%d").output().ok();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

pub fn environment(cwd: &Path) -> String {
    let shell = std::env::var("SHELL").ok().and_then(|s| s.rsplit('/').next().map(String::from)).unwrap_or_else(|| "sh".into());
    let mut lines = vec![
        format!("cwd: {}", cwd.display()),
        format!("os: {}", os_name()),
        format!("shell: {shell} (commands run in bash -lc)"),
        format!("date: {}", today()),
    ];
    if let Some(root) = git_root(cwd) {
        lines.push(format!("git repository: {}", root.display()));
    }
    lines.join("\n")
}

/// AGENTS.md (or CLAUDE.md) from the repository root down to cwd, outermost first.
fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let root = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut dirs: Vec<&Path> = cwd.ancestors().take_while(|p| p.starts_with(&root)).collect();
    dirs.reverse();
    dirs.into_iter()
        .filter_map(|d| PROJECT_FILES.iter().map(|n| d.join(n)).find(|f| f.is_file()))
        .collect()
}

/// The `key: value` lines of a SKILL.md's front matter (name, description, disable-model-invocation).
fn front_matter(text: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut lines = text.lines();
    if lines.next().map(|l| l.trim()) != Some("---") {
        return out;
    }
    let mut key: Option<String> = None;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let (Some(k), true) = (&key, line.starts_with(' ') || line.starts_with('\t')) {
            let v = out.get(k).cloned().unwrap_or_default();
            out.insert(k.clone(), format!("{v} {}", line.trim()).trim().to_string());
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().is_empty() || k.trim_start().starts_with('#') {
                continue;
            }
            let v = v.trim();
            let v = if matches!(v, ">" | "|" | ">-" | "|-") { "" } else { v.trim_matches(|c| c == '"' || c == '\'') };
            key = Some(k.trim().to_string());
            out.insert(k.trim().to_string(), v.to_string());
        }
    }
    out
}

pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub model_invocation: bool,
}

/// Skills (a directory with a SKILL.md): the person's own, then the repository's and cwd's. A later one with the
/// same name replaces an earlier one.
pub fn skills(cwd: &Path) -> Vec<Skill> {
    let base = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut dirs = vec![flash_home().join("skills")];
    for b in [base.clone(), cwd.to_path_buf()] {
        for sub in [".agents/skills", ".flash/skills", ".freehand/skills"] {
            let d = b.join(sub);
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    let mut found: Vec<Skill> = vec![];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect();
        entries.sort();
        for f in entries {
            let text: String = std::fs::read_to_string(&f).unwrap_or_default().chars().take(8000).collect();
            let meta = front_matter(&text);
            let name = meta.get("name").filter(|n| !n.is_empty()).cloned()
                .unwrap_or_else(|| f.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            let description: String = meta.get("description").cloned().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ").chars().take(500).collect();
            let off = meta.get("disable-model-invocation").map(|v| matches!(v.trim().to_lowercase().as_str(), "true" | "yes" | "1")).unwrap_or(false);
            found.retain(|s| s.name != name);
            found.push(Skill { name, description, path: f, model_invocation: !off });
        }
    }
    found
}

pub fn block(cwd: &Path, cfg: &crate::config::Config) -> String {
    let mut parts = vec![format!("<environment>\n{}\n</environment>", environment(cwd))];
    let mine = flash_home().join("AGENTS.md");
    let files: Vec<(PathBuf, &str)> = mine
        .is_file()
        .then(|| (mine.clone(), "user_instructions"))
        .into_iter()
        .chain(project_files(cwd).into_iter().map(|f| (f, "project_instructions")))
        .collect();
    for (f, tag) in files {
        let Ok(mut text) = std::fs::read_to_string(&f) else { continue };
        if text.chars().count() > MAX_CHARS {
            text = text.chars().take(MAX_CHARS).collect::<String>() + &format!("\n…[truncated; full file: {}]", f.display());
        }
        parts.push(format!("<{tag} path=\"{}\">\n{}\n</{tag}>", f.display(), text.trim()));
    }
    let listed: Vec<Skill> = skills(cwd).into_iter().filter(|s| s.model_invocation).collect();
    if !listed.is_empty() {
        let rows: Vec<String> = listed.iter().map(|s| format!("- {}: {} ({})", s.name, s.description, s.path.display())).collect();
        parts.push(format!("<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a \
file when your task matches its description.\n{}\n</skills>", rows.join("\n")));
    }
    let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "flash".into());
    let me = if me.contains(' ') { format!("'{me}'") } else { me };
    if cfg.bool("subagents", true) && crate::subagent::depth() < cfg.u64("subagent_max_depth").unwrap_or(2) {
        parts.push(format!("<subagents>\nFor a side question that needs much reading (where something is defined or used, how a \
module works, what a long log says), you can start a helper agent from bash: `{me} sub \"QUESTION\"`. It works in the current \
directory with read-only access and prints only its answer, so your own context holds the answer, not the files it read. \
Several can run at once (`{me} sub \"A\" > a.txt & {me} sub \"B\" > b.txt & wait`). A helper can take minutes: give \
that bash call a timeout_s of 900. Add `--write` only for a task it must \
change files for. It costs tokens as well; use it when it saves you reading, not for small lookups.\n</subagents>"));
    }
    let names = crate::mcp::server_names();
    if !names.is_empty() {
        // This binary by its path: a `flash` on PATH may be another (older) build.
        parts.push(crate::mcp::note(&names, &format!("{me} mcp")));
    }
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn block_names_cwd() {
        let b = block(Path::new("/tmp"), &crate::config::Config::default());
        assert!(b.starts_with("<context>\n<environment>\ncwd: /tmp\nos: "));
        assert!(b.contains("</environment>\n<subagents>") && b.ends_with("</subagents>\n</context>\n\n"), "{b}");
        assert_eq!(context_window("nebius/x/claude-opus-5-5"), Some(1000000));
    }
}

#[cfg(test)]
mod model_name_tests {
    use super::*;
    #[test]
    fn strips_gateway_prefixes() {
        assert_eq!(base_model("gw-gpt-6-astra"), "gpt-6-astra");
        assert_eq!(base_model("my-gateway-claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(base_model("nebius/deepseek-ai/DeepSeek-V4.1-Flash-1017"), "deepseek-v4.1-flash-1017");
    }
}
