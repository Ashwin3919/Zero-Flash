//! The one tool: bash. Same spec, same timeout and output rules as Freehand's tool_bash.

use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

impl BashOutcome {
    /// Compare failures without the elapsed time in the final exit line.
    pub fn output_without_timing(&self) -> &str {
        if self.killed { &self.text } else { self.text.rsplit_once('\n').map_or("", |(output, _)| output) }
    }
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
    // Stopping is per run: the caller's `cancel` flag (one per session) is watched below, and only this command's
    // group is killed, so stopping one session never stops another's command.
    let pgid = child.id() as i32;
    let kill = || unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    };
    let deadline = Duration::from_secs(timeout as u64);
    let mut killed = false;
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            kill();
            let _ = child.wait();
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
    let dur = t1.elapsed().as_secs_f64();
    let rc = status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|s| -s).unwrap_or(-1)
    });

    let Output { shown, chars, refused } = read_output(outfile, prefix.as_bytes(), max_chars).map_err(BashError::Io)?;
    let tail = if killed {
        format!("[killed after {timeout}s timeout]")
    } else {
        format!("[exit {rc}, {dur:.1}s]")
    };
    let shown = match sandbox.hint_if(refused) {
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

/// A command's output as the model sees it.
struct Output {
    shown: String,
    chars: usize,  // the whole output's characters (estimated past COUNT_LIMIT bytes)
    refused: bool, // it says a sandbox refusal (sandbox::refused) in what was read of it
}

/// Bytes of an output whose characters are counted exactly; past them each byte counts as one, so a command that
/// printed gigabytes costs a bounded read.
const COUNT_LIMIT: u64 = 32 * 1024 * 1024;

/// What the model sees of a command's output file (after `prefix`, the command line written first): all of it when
/// it has at most `max_chars` characters, else its first and last characters around a note (as `truncate_middle`).
/// A big output is never held whole: its two ends are read, and its characters counted (and refusals looked for) a
/// piece at a time, up to COUNT_LIMIT bytes.
fn read_output(path: &Path, prefix: &[u8], max_chars: usize) -> std::io::Result<Output> {
    let full = path.display().to_string();
    if max_chars == 0 {
        let raw = read_capped(path)?;
        let body = raw.strip_prefix(prefix).unwrap_or(&raw);
        let text = String::from_utf8_lossy(body).into_owned();
        let (chars, refused) = (text.chars().count(), crate::sandbox::refused(body));
        return Ok(Output { shown: text, chars, refused });
    }
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    let mut start = vec![0u8; prefix.len().min(size as usize)];
    f.read_exact(&mut start)?;
    let skip = if start == prefix { prefix.len() as u64 } else { 0 };
    let body = size - skip;
    let (head_n, tail_n) = (max_chars / 2, max_chars - max_chars / 2);
    // Bytes that always hold this many characters, at most 4 bytes each.
    let end = (tail_n as u64 + 1) * 4;
    f.seek(SeekFrom::Start(skip))?;
    if body <= 2 * end {
        let mut raw = Vec::with_capacity(body as usize);
        f.read_to_end(&mut raw)?;
        let text = String::from_utf8_lossy(&raw);
        let shown = truncate_middle(&text, max_chars, Some(&full));
        return Ok(Output { shown, chars: text.chars().count(), refused: crate::sandbox::refused(&raw) });
    }
    // More than max_chars: the body is over 4 bytes a character.
    let (counted, mut refused) = count_chars(&mut f, body.min(COUNT_LIMIT))?;
    let chars = counted + body.saturating_sub(COUNT_LIMIT) as usize;
    let mut head = vec![0u8; end as usize];
    f.seek(SeekFrom::Start(skip))?;
    f.read_exact(&mut head)?;
    let h: String = String::from_utf8_lossy(&head).chars().take(head_n).collect();
    let mut tail = vec![0u8; end as usize];
    f.seek(SeekFrom::Start(size - end))?;
    f.read_exact(&mut tail)?;
    refused |= crate::sandbox::refused(&tail);
    let from = tail.iter().take(4).position(|b| b & 0xC0 != 0x80).unwrap_or(0); // start on a character
    let tail = String::from_utf8_lossy(&tail[from..]);
    let t: String = tail.chars().skip(tail.chars().count().saturating_sub(tail_n)).collect();
    let removed = chars.saturating_sub(head_n + tail_n);
    let about = if body > COUNT_LIMIT { "about " } else { "" };
    Ok(Output { shown: format!("{h}\n…[{about}{removed} chars truncated; full output: {full}]…\n{t}"), chars, refused })
}

/// The characters in the next `limit` bytes of `f`, as `String::from_utf8_lossy` would make them, and whether they
/// say a sandbox refusal; read 64 KB at a time.
fn count_chars(f: &mut File, limit: u64) -> std::io::Result<(usize, bool)> {
    const SEAM: usize = 64; // longer than any refusal: kept from the end of each read, so one cut in two is found
    let mut buf = vec![0u8; 64 * 1024];
    let mut seam: Vec<u8> = Vec::new();
    let mut f = f.take(limit);
    let (mut n, mut kept, mut refused) = (0usize, 0usize, false); // `kept`: bytes of a character cut by the last read
    loop {
        let got = f.read(&mut buf[kept..])?;
        let len = kept + got;
        if !refused {
            seam.extend_from_slice(&buf[kept..len.min(kept + SEAM)]);
            refused = crate::sandbox::refused(&seam) || crate::sandbox::refused(&buf[kept..len]);
            seam.clear();
            seam.extend_from_slice(&buf[len.saturating_sub(SEAM).max(kept)..len]);
        }
        kept = 0;
        let mut chunks = buf[..len].utf8_chunks().peekable();
        while let Some(c) = chunks.next() {
            n += c.valid().chars().count();
            let bad = c.invalid().len();
            if bad == 0 {
                continue;
            }
            if got > 0 && chunks.peek().is_none() {
                kept = bad; // at the end of a read it may be a character cut in two: decode it with what follows
            } else {
                n += 1; // one U+FFFD, as from_utf8_lossy
            }
        }
        if kept > 0 {
            buf.copy_within(len - kept..len, 0);
        }
        if got == 0 {
            return Ok((n, refused));
        }
    }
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
    fn output_is_read_by_its_ends_as_it_was_read_whole() {
        let dir = std::env::temp_dir().join(format!("flash-out-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.txt");
        let prefix = b"$ cmd\n";
        // The old way: the whole file as text, then truncate_middle.
        let whole = |body: &[u8], max: usize| {
            let text = String::from_utf8_lossy(body).into_owned();
            (truncate_middle(&text, max, Some(&path.display().to_string())), text.chars().count())
        };
        let mut bodies: Vec<Vec<u8>> = vec![b"".to_vec(), b"short".to_vec()];
        bodies.push("x".repeat(500_000).into_bytes());
        bodies.push("aé€😀".repeat(40_000).into_bytes()); // 1-4 byte characters, cut across 64 KB reads
        let mut bad = "ok ".repeat(30_000).into_bytes();
        bad.extend_from_slice(&[0xff, 0xe2, 0x82, b'z', 0x80, 0xf0, 0x9f]);
        bad.extend("é".repeat(30_000).bytes());
        bad.push(0xe2);
        bodies.push(bad);
        for body in &bodies {
            for max in [10, 101, 4000, 40_000, 2_000_000] {
                let mut file = prefix.to_vec();
                file.extend_from_slice(body);
                std::fs::write(&path, &file).unwrap();
                let o = read_output(&path, prefix, max).unwrap();
                assert_eq!((o.shown, o.chars), whole(body, max), "{} bytes, max {max}", body.len());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refusal_anywhere_is_seen_and_a_huge_output_costs_a_bounded_read() {
        let dir = std::env::temp_dir().join(format!("flash-refused-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.txt");
        let prefix = b"$ cmd\n";
        let write = |body: &[u8]| {
            let mut file = prefix.to_vec();
            file.extend_from_slice(body);
            std::fs::write(&path, file).unwrap();
        };
        // In the middle, cut out of what is shown.
        write(format!("{}Permission denied{}", "a".repeat(200_000), "b".repeat(200_000)).as_bytes());
        let o = read_output(&path, prefix, 40_000).unwrap();
        assert!(o.refused && !o.shown.contains("Permission denied"));
        // Cut in two by a 64 KB read.
        let at = 64 * 1024 - prefix.len() - 7;
        write(format!("{}Read-only file system{}", "a".repeat(at), "b".repeat(300_000)).as_bytes());
        assert!(read_output(&path, prefix, 40_000).unwrap().refused);
        write("c".repeat(300_000).as_bytes());
        assert!(!read_output(&path, prefix, 40_000).unwrap().refused);
        // Past COUNT_LIMIT the rest is estimated, and the note says so.
        let big = COUNT_LIMIT as usize + 8 * 1024 * 1024;
        write(&vec![b'x'; big]);
        let o = read_output(&path, prefix, 40_000).unwrap();
        assert_eq!(o.chars, big);
        assert!(o.shown.contains(&format!("…[about {} chars truncated", big - 40_000)), "{}", &o.shown[19_990..20_100]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_args() {
        assert!(invalid_arguments("bash", &json!({"command": "ls"})).is_none());
        assert!(invalid_arguments("bash", &json!({})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "x"})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "30"})).is_none());
        assert!(invalid_arguments("bash", &json!([1])).is_some());
    }

    #[test]
    fn stopping_one_session_leaves_another_sessions_command_running() {
        let d = std::env::temp_dir().join(format!("flash-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sandbox = crate::sandbox::Sandbox::from_config(&crate::config::Config::default(), &d, &d, false);
        let (stop_a, stop_b) = (AtomicBool::new(false), AtomicBool::new(false));
        let run = |name: &str, cmd: &str, cancel: &AtomicBool| {
            let out = d.join(name);
            run_bash(&json!({"command": cmd}), &BashRun { default_timeout: 30, workdir: &d, outfile: &out, session_dir: &d,
                                                          max_chars: 1000, cancel, sandbox: &sandbox })
        };
        std::thread::scope(|s| {
            let a = s.spawn(|| run("a", "sleep 5", &stop_a));
            let b = s.spawn(|| run("b", "sleep 1; echo b-finished", &stop_b));
            std::thread::sleep(Duration::from_millis(300));
            stop_a.store(true, Ordering::SeqCst); // session A is stopped while both commands run
            assert!(matches!(a.join().unwrap(), Err(BashError::Cancelled)));
            let b = b.join().unwrap().ok().expect("session B's command finished");
            assert_eq!(b.exit_code, 0);
            assert!(b.text.contains("b-finished"), "{}", b.text);
        });
        let _ = std::fs::remove_dir_all(&d);
    }
}
