//! The one tool: bash. Same spec, same timeout and output rules as Freehand's tool_bash.

use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// Process group of the running command, so Ctrl+C can kill it from the signal handler thread.
pub static RUNNING_PGID: AtomicI32 = AtomicI32::new(0);

/// Kill the running command's whole process group, if one is running.
pub fn kill_running() {
    let pg = RUNNING_PGID.load(Ordering::SeqCst);
    if pg > 0 {
        unsafe { libc::killpg(pg, libc::SIGKILL) };
    }
}

pub fn spec(user: &str) -> Value {
    json!({
        "type": "function",
        "name": "bash",
        "description": format!(
            "Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr and the \
exit code; the process group is killed after timeout_s seconds (default from config.json). For a job that \
should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later."),
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"},
                "description": {"type": "string", "description": DESCRIPTION}
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }
    })
}

const DESCRIPTION: &str = "Required: a clear, concise description of what this command does, in active voice and in the \
person's language. Never use words like 'complex' or 'risk'; just describe what it does. \
Use plain words, not internal reasoning. Do not echo the command's text, flags or file paths: \
the person often reads this description without seeing the command. \
For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English words, \
or similarly concise in the person's language): \
ls → 'List files in current directory'; git status → 'Show working tree status'; \
npm install → 'Install package dependencies'. \
For commands harder to parse at a glance (pipes, obscure flags, etc.), add enough context to \
clarify what they do: find . -name '*.tmp' -delete → 'Find and delete temporary files recursively'; \
git reset --hard origin/main → 'Discard all local changes and match remote main'; \
curl -s url | jq '.data[]' → 'Fetch JSON from URL and extract data array elements'.";

/// Why a call cannot run as given, or None (streamed inputs can arrive truncated or mistyped).
pub fn invalid_arguments(name: &str, args: &Value) -> Option<String> {
    let Some(obj) = args.as_object() else {
        return Some(format!("{name}: arguments must be a JSON object; nothing was run"));
    };
    if name == "bash" {
        if !obj.get("command").map(|c| c.is_string()).unwrap_or(false) {
            let mut got = args.to_string();
            truncate_chars(&mut got, 500);
            return Some(format!(
                "{name}: missing or invalid argument(s) command; nothing was run. Received: {got}"
            ));
        }
        if let Some(t) = obj.get("timeout_s").filter(|t| !t.is_null()) {
            let ok = t.is_number() || t.as_str().map(|s| !s.trim().is_empty() && s.trim().chars().all(|c| c.is_ascii_digit())).unwrap_or(false);
            if !ok {
                return Some("bash: timeout_s must be a number of seconds; nothing was run".into());
            }
        }
    }
    None
}

fn truncate_chars(s: &mut String, n: usize) {
    if let Some((i, _)) = s.char_indices().nth(n) {
        s.truncate(i);
    }
}

/// Keep the head and tail of a long output, counting characters like Python's len().
pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    let n = text.chars().count();
    if limit == 0 || n <= limit {
        return text.to_string();
    }
    let head = limit / 2;
    let tail = limit - head;
    let removed = n - head - tail;
    let where_ = full_path.map(|p| format!("; full output: {p}")).unwrap_or_default();
    let h: String = text.chars().take(head).collect();
    let t: String = text.chars().skip(n - tail).collect();
    format!("{h}\n…[{removed} chars truncated{where_}]…\n{t}")
}

pub struct BashOutcome {
    pub text: String,
    pub exit_code: i32,
    pub killed: bool,
    pub duration: f64,
    pub chars: usize,
}

pub enum BashError {
    Usage(String),
    Cancelled,
    Io(std::io::Error),
}

/// Where and how one bash call runs: everything except the model's arguments.
pub struct BashRun<'a> {
    pub default_timeout: u64,
    pub workdir: &'a Path,
    pub outfile: &'a Path,
    pub session_dir: &'a Path,
    pub max_chars: usize,
    pub cancel: &'a AtomicBool,
    pub sandbox: &'a crate::sandbox::Sandbox,
}

/// PATH with the folder of the running flash binary in front.
fn path_with_flash() -> String {
    let path = std::env::var("PATH").unwrap_or_default();
    match std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.display().to_string())) {
        Some(dir) if path.split(':').next().is_none_or(|p| p != dir) => format!("{dir}:{path}"),
        _ => path,
    }
}

pub fn run_bash(args: &Value, run: &BashRun) -> Result<BashOutcome, BashError> {
    let BashRun { default_timeout, workdir, outfile, session_dir, max_chars, cancel, sandbox } = *run;
    let cmd = args.get("command").and_then(|c| c.as_str()).unwrap_or("").to_string();
    let timeout = match args.get("timeout_s").filter(|t| !t.is_null()) {
        None => default_timeout as i64,
        Some(t) => match t.as_f64().or_else(|| t.as_str().and_then(|s| s.trim().parse().ok())) {
            Some(x) => x as i64,
            None => {
                return Err(BashError::Usage(format!(
                    "bash: timeout_s must be a number of seconds, got {t}; the command was not run"
                )))
            }
        },
    };
    if !(1..=86400).contains(&timeout) {
        return Err(BashError::Usage(format!(
            "bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"
        )));
    }
    std::fs::create_dir_all(workdir).map_err(BashError::Io)?;
    let prefix = format!("$ {cmd}\n");
    let mut f = File::create(outfile).map_err(BashError::Io)?;
    f.write_all(prefix.as_bytes()).map_err(BashError::Io)?;
    f.flush().map_err(BashError::Io)?;
    let err = f.try_clone().map_err(BashError::Io)?;
    let shell = which("bash").or_else(|| which("sh")).unwrap_or_else(|| "bash".into());

    let argv = sandbox.wrap(&shell, &cmd).map_err(BashError::Usage)?;
    let t1 = Instant::now();
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(workdir)
        .env("FREEHAND_SESSION", session_dir)
        .env("FLASH_SESSION", session_dir)
        .env("PATH", path_with_flash()) // so `flash config ...` runs this same flash
        .env(if sandbox.mode != crate::sandbox::Mode::Off { "FLASH_SANDBOXED" } else { "FLASH_UNSANDBOXED" }, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(f))
        .stderr(Stdio::from(err))
        .process_group(0) // its own group: Ctrl+C in the terminal does not reach it; we kill the group ourselves
        .spawn()
        .map_err(BashError::Io)?;
    let pgid = child.id() as i32;
    RUNNING_PGID.store(pgid, Ordering::SeqCst);
    let kill = || unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    };
    let deadline = Duration::from_secs(timeout as u64);
    let mut killed = false;
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            kill();
            let _ = child.wait();
            RUNNING_PGID.store(0, Ordering::SeqCst);
            return Err(BashError::Cancelled);
        }
        match child.try_wait().map_err(BashError::Io)? {
            Some(s) => break s,
            None => {
                if t1.elapsed() >= deadline {
                    killed = true;
                    kill();
                    break child.wait().map_err(BashError::Io)?;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    RUNNING_PGID.store(0, Ordering::SeqCst);
    let dur = t1.elapsed().as_secs_f64();
    let rc = status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| -s).unwrap_or(-1)
    });

    let raw = read_capped(outfile).map_err(BashError::Io)?;
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    if text.starts_with(&prefix) {
        text.drain(..prefix.len());
    }
    let chars = text.chars().count();
    let shown = truncate_middle(&text, max_chars, Some(&outfile.display().to_string()));
    let tail = if killed {
        format!("[killed after {timeout}s timeout]")
    } else {
        format!("[exit {rc}, {dur:.1}s]")
    };
    let shown = match sandbox.hint(&text) {
        Some(h) if rc != 0 => format!("{shown}\n{h}"),
        _ => shown,
    };
    let body = if shown.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n", shown.trim_end_matches('\n'))
    };
    Ok(BashOutcome { text: body + &tail, exit_code: rc, killed, duration: dur, chars })
}

/// At most 4 MB of an output file: the first and last 2 MB of a bigger one.
fn read_capped(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    let mut raw = Vec::new();
    if size <= 4_000_000 {
        f.read_to_end(&mut raw)?;
    } else {
        raw.resize(2_000_000, 0);
        f.read_exact(&mut raw)?;
        raw.extend_from_slice(
            format!("\n…[{} bytes omitted here; full output: {}]…\n", size - 4_000_000, path.display()).as_bytes(),
        );
        f.seek(SeekFrom::Start(size - 2_000_000))?;
        f.read_to_end(&mut raw)?;
    }
    Ok(raw)
}

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .map(|p| p.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_like_python() {
        assert_eq!(truncate_middle("abcdef", 10, None), "abcdef");
        assert_eq!(truncate_middle("abcdefghij", 4, Some("/x")), "ab\n…[6 chars truncated; full output: /x]…\nij");
        assert_eq!(truncate_middle("ééééé", 2, None), "é\n…[3 chars truncated]…\né");
    }

    #[test]
    fn validates_args() {
        assert!(invalid_arguments("bash", &json!({"command": "ls"})).is_none());
        assert!(invalid_arguments("bash", &json!({})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "x"})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "30"})).is_none());
        assert!(invalid_arguments("bash", &json!([1])).is_some());
    }
}
