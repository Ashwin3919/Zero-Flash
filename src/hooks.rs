//! The person's lifecycle hooks, configured only in ~/.flash/config.json (never from a repository or a session):
//!   {"hooks": {"pre_bash": [{"command": "~/.flash/hooks/check.sh", "timeout_s": 10}],
//!              "post_bash": ["~/.flash/hooks/log.sh"], "post_turn": ["notify.sh"], "on_session_start": [...]}}
//! Each hook gets a JSON event on stdin. A non-zero `pre_bash` blocks the command and its stderr (or stdout) is the
//! reason the model sees; the other hooks only observe. Same format as Freehand's.

use crate::config::{flash_home, read_object};
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_S: f64 = 15.0;
const MAX_TIMEOUT_S: f64 = 120.0;

fn configured(event: &str) -> Vec<(String, f64)> {
    let cfg = read_object(&flash_home().join("config.json")).unwrap_or_default();
    let entries = match cfg.get("hooks").and_then(|h| h.get(event)) {
        Some(Value::Array(a)) => a.clone(),
        Some(v @ (Value::String(_) | Value::Object(_))) => vec![v.clone()],
        _ => return vec![],
    };
    entries
        .into_iter()
        .filter_map(|e| match e {
            Value::String(s) if !s.trim().is_empty() => Some((s.trim().to_string(), DEFAULT_TIMEOUT_S)),
            Value::Object(o) => {
                let c = o.get("command")?.as_str()?.trim().to_string();
                let t = o.get("timeout_s").and_then(|t| t.as_f64()).unwrap_or(DEFAULT_TIMEOUT_S).clamp(1.0, MAX_TIMEOUT_S);
                (!c.is_empty()).then_some((c, t))
            }
            _ => None,
        })
        .collect()
}

/// Run the hooks for `event`. With `blocking`, the first non-zero exit returns its reason.
pub fn run(event: &str, payload: Value, cwd: &Path, blocking: bool) -> Option<String> {
    let specs = configured(event);
    if specs.is_empty() {
        return None;
    }
    let mut body = json!({"event": event});
    if let (Some(b), Value::Object(p)) = (body.as_object_mut(), payload) {
        b.extend(p);
    }
    let body = body.to_string() + "\n";
    for (cmd, timeout) in specs {
        // Files, not pipes: a background process the hook starts would hold a pipe open past the hook's exit.
        let (Ok(mut input), Ok(out), Ok(err)) = (tempfile(), tempfile(), tempfile()) else { continue };
        let _ = input.write_all(body.as_bytes());
        let _ = input.seek(SeekFrom::Start(0));
        let child = Command::new("sh")
            .arg("-c")
            .arg(expand_home(&cmd))
            .current_dir(if cwd.is_dir() { cwd } else { Path::new("/") })
            .stdin(Stdio::from(input))
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(err.try_clone().unwrap()))
            .spawn();
        let Ok(mut child) = child else {
            if blocking {
                return Some(format!("hook could not start: {cmd}"));
            }
            continue;
        };
        let t0 = Instant::now();
        let status = loop {
            if let Ok(Some(s)) = child.try_wait() {
                break Some(s);
            }
            if t0.elapsed() > Duration::from_secs_f64(timeout) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        match status {
            None if blocking => return Some(format!("hook timed out after {timeout}s")),
            Some(s) if blocking && !s.success() => {
                let reason = [err, out]
                    .into_iter()
                    .map(|mut f| {
                        let _ = f.seek(SeekFrom::Start(0));
                        let mut s = String::new();
                        let _ = f.take(64 * 1024).read_to_string(&mut s);
                        s.trim().chars().take(1000).collect::<String>()
                    })
                    .find(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("exit status {}", s.code().unwrap_or(-1)));
                return Some(reason);
            }
            _ => {}
        }
    }
    None
}

fn expand_home(cmd: &str) -> String {
    match (cmd.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(h)) => format!("{h}/{rest}"),
        _ => cmd.to_string(),
    }
}

fn tempfile() -> std::io::Result<std::fs::File> {
    let p = std::env::temp_dir().join(format!("flash-hook-{}-{}", std::process::id(), crate::session::sha(format!("{:?}", Instant::now()).as_bytes())));
    let f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&p)?;
    let _ = std::fs::remove_file(&p); // unlinked: gone when closed
    Ok(f)
}
