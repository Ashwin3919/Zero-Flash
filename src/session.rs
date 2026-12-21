//! The Transcript block: a session directory laid out like Freehand's, so the two can be diffed.
//!
//!   prompt.md  config.json  task.md  transcript.json
//!   log/journal.jsonl  log/harness.log  log/outputs/  log/result.md
//!   .state/meta.json  .state/transcript.last_good.json  .state/session.lock

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn sha(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex(h)
}

/// What tells a file was written again: size, modified and changed times, and which file it is.
type Stamp = (u64, i64, i64, i64, i64, u64, u64);

/// `path`'s stamp, or None when it cannot be trusted, so the file is read. File times move in steps (a few
/// milliseconds on Linux, whole seconds on some file systems): a same-size edit within the step of the last write
/// would leave the stamp as it was. So a stamp counts only once the last write is more than a step in the past
/// (as git treats "racily clean" files), and never on a file system that keeps whole seconds.
fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    const STEP: Duration = Duration::from_millis(50);
    let taken = SystemTime::now();
    let m = std::fs::metadata(path).ok()?;
    if m.mtime_nsec() == 0 && m.ctime_nsec() == 0 {
        return None;
    }
    let settled = |t: std::io::Result<SystemTime>| t.ok().and_then(|t| taken.duration_since(t).ok()).is_some_and(|age| age > STEP);
    if !settled(m.modified()) || !settled(Ok(UNIX_EPOCH + Duration::new(m.ctime() as u64, m.ctime_nsec() as u32))) {
        return None;
    }
    Some((m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.ino(), m.dev()))
}

/// Python's json.dumps(indent=1, ensure_ascii=False) + "\n", written atomically. Returns the file's sha256.
/// Written as it is serialized, so a big transcript is never held a second time as text.
pub fn write_json<T: serde::Serialize + ?Sized>(path: &Path, data: &T) -> Result<String> {
    let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
    let mut w = Hashing { out: std::io::BufWriter::new(File::create(&tmp)?), hash: Sha256::new() };
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    data.serialize(&mut serde_json::Serializer::with_formatter(&mut w, fmt))?;
    w.write_all(b"\n")?;
    w.out.into_inner().map_err(|e| e.into_error())?;
    std::fs::rename(&tmp, path)?;
    Ok(hex(w.hash))
}

/// A writer that hashes what goes through it.
struct Hashing<W: Write> {
    out: W,
    hash: Sha256,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(b)?;
        self.hash.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

fn hex(h: Sha256) -> String {
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `sha(serde_json::to_string(data))`, without making that string.
pub fn sha_json<T: serde::Serialize + ?Sized>(data: &T) -> String {
    let mut w = Hashing { out: std::io::sink(), hash: Sha256::new() };
    let _ = serde_json::to_writer(&mut w, data);
    hex(w.hash)
}

/// `{"<key>": value}` for write_json, without copying the value into a new JSON object first.
pub struct Keyed<'a, T: ?Sized>(pub &'a str, pub &'a T);

impl<T: serde::Serialize + ?Sized> serde::Serialize for Keyed<'_, T> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(1))?;
        m.serialize_entry(self.0, self.1)?;
        m.end()
    }
}

/// The local time, formatted with strftime.
pub fn local_stamp(fmt: &str) -> String {
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let mut buf = [0u8; 64];
    let cfmt = std::ffi::CString::new(fmt).unwrap();
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), cfmt.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

pub fn new_session_id() -> String {
    let seed = format!("{}{}{:?}", now(), std::process::id(), std::thread::current().id());
    format!("{}-{}", local_stamp("%Y%m%d-%H%M%S"), &sha(seed.as_bytes())[..6])
}

/// The fields of `.state/meta.json`. The names are the on-disk keys (shared with Freehand); the enum makes a
/// misspelt key a compile error instead of a silent zero.
macro_rules! meta_keys {
    ($($variant:ident => $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Meta { $($variant,)* }
        impl Meta {
            pub fn key(self) -> &'static str {
                match self { $(Meta::$variant => $name,)* }
            }
        }
        #[cfg(test)]
        const META_KEYS: &[Meta] = &[$(Meta::$variant,)*];
    };
}

meta_keys! {
    Turn => "turn",
    T0 => "t0",
    Status => "status",
    FinishSummary => "finish_summary",
    ModelCalls => "model_calls",
    InputTokens => "input_tokens",
    CachedTokens => "cached_tokens",
    CacheWriteTokens => "cache_write_tokens",
    OutputTokens => "output_tokens",
    ReasoningTokens => "reasoning_tokens",
    CostUsd => "cost_usd",
    CostKnown => "cost_known",
    LastContextTokens => "last_context_tokens",
    ModelLatencyS => "model_latency_s",
    ToolCalls => "tool_calls",
    BashCalls => "bash_calls",
    Restarts => "restarts",
    Crashes => "crashes",
    TranscriptEdits => "transcript_edits",
    TranscriptSha => "transcript_sha",
    TranscriptEditPending => "transcript_edit_pending",
    Version => "version",
    SessionId => "session_id",
    ElapsedS => "elapsed_s",
    Subagent => "subagent",
    Parent => "parent",
    Subagents => "subagents",
    SubagentLines => "subagent_lines",
    SubagentInputTokens => "subagent_input_tokens",
    SubagentCachedTokens => "subagent_cached_tokens",
    SubagentOutputTokens => "subagent_output_tokens",
    SubagentCostUsd => "subagent_cost_usd",
    Title => "title",
    Goal => "goal",
    Plan => "plan",
    CompactionUsage => "compaction_usage",
    InboxFileLines => "inbox_file_lines",
    ForkedFrom => "forked_from",
    CacheMisses => "cache_misses",
}

pub enum Loaded {
    Same,
    Edited { before: usize, after: usize, tail: usize },
    Broken(String),
}

pub struct Session {
    pub dir: PathBuf,
    pub log_dir: PathBuf,
    pub state_dir: PathBuf,
    pub out_dir: PathBuf,
    meta: Map<String, Value>,
    pub edited_pending: bool,
    transcript_sha: String,
    saved_len: usize,
    /// transcript.json's file stamp when its hash was last taken: while it is the same, the file is not read again.
    seen: Option<Stamp>,
    _lock: Option<File>,
}

impl Session {
    pub fn open(dir: &Path) -> Result<Session> {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let log_dir = dir.join("log");
        let state_dir = dir.join(".state");
        let out_dir = log_dir.join("outputs");
        for d in [&log_dir, &state_dir, &out_dir] {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        let meta = match json!({
            "turn": 0, "t0": now(), "status": "running", "finish_summary": null, "model_calls": 0,
            "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0,
            "reasoning_tokens": 0, "cost_usd": 0.0, "last_context_tokens": 0, "model_latency_s": 0.0,
            "tool_calls": 0, "bash_calls": 0, "restarts": 0, "crashes": 0, "transcript_edits": 0,
            "transcript_sha": "", "version": format!("flash-{}", env!("CARGO_PKG_VERSION")), "cost_known": true,
            "session_id": new_session_id(),
        }) {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        Ok(Session { dir, log_dir, state_dir, out_dir, meta, edited_pending: false, transcript_sha: String::new(), saved_len: 0, seen: None, _lock: None })
    }

    /// One process per session: an advisory lock, like Freehand's.
    pub fn lock(&mut self) -> Result<()> {
        let f = OpenOptions::new().create(true).append(true).open(self.state_dir.join("session.lock"))?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            anyhow::bail!("session {} is already running in another process", self.dir.display());
        }
        self._lock = Some(f);
        Ok(())
    }

    /// Let go of the lock, so this process can open the session again (`/restart`).
    pub fn unlock(&mut self) {
        self._lock = None;
    }

    pub fn transcript_sha(&self) -> String {
        self.transcript_sha.clone()
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    // ---- meta ---------------------------------------------------------------------------------------------- //
    pub fn get(&self, k: Meta) -> Option<&Value> {
        self.meta.get(k.key()).filter(|v| !v.is_null())
    }
    pub fn n(&self, k: Meta) -> u64 {
        self.get(k).and_then(|v| v.as_u64()).unwrap_or(0)
    }
    pub fn f(&self, k: Meta) -> f64 {
        self.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0)
    }
    pub fn str(&self, k: Meta) -> Option<&str> {
        self.get(k).and_then(|v| v.as_str())
    }
    pub fn flag(&self, k: Meta, default: bool) -> bool {
        self.get(k).and_then(|v| v.as_bool()).unwrap_or(default)
    }
    pub fn add(&mut self, k: Meta, by: u64) {
        let v = self.n(k) + by;
        self.meta.insert(k.key().into(), json!(v));
    }
    pub fn set(&mut self, k: Meta, v: Value) {
        self.meta.insert(k.key().into(), v);
    }
    pub fn remove(&mut self, k: Meta) {
        self.meta.remove(k.key());
    }
    /// A copy of every field, for writing a derived session (/fork).
    pub fn meta_snapshot(&self) -> Map<String, Value> {
        self.meta.clone()
    }

    pub fn save_meta(&mut self) -> Result<()> {
        let elapsed = ((now() - self.f(Meta::T0)) * 10.0).round() / 10.0;
        self.set(Meta::ElapsedS, json!(elapsed));
        self.set(Meta::TranscriptEditPending, json!(self.edited_pending));
        write_json(&self.state_dir.join("meta.json"), &Value::Object(self.meta.clone()))?;
        Ok(())
    }

    /// Resume: returns the saved transcript, or None for a new session.
    pub fn load_state(&mut self) -> Result<Option<Vec<Value>>> {
        let Ok(raw) = std::fs::read(self.state_dir.join("meta.json")) else { return Ok(None) };
        if let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&raw) {
            for (k, v) in m {
                self.meta.insert(k, v);
            }
        }
        self.edited_pending = self.flag(Meta::TranscriptEditPending, false);
        let p = self.transcript_path();
        let items = match std::fs::read(&p) {
            Ok(raw) => match parse_items(&raw) {
                Ok(items) => {
                    self.transcript_sha = sha(&raw);
                    self.seen = stamp(&p);
                    items
                }
                Err(_) => {
                    let good = std::fs::read(self.state_dir.join("transcript.last_good.json"))?;
                    self.transcript_sha = String::new();
                    parse_items(&good)?
                }
            },
            Err(_) => vec![],
        };
        self.saved_len = items.len();
        Ok(Some(items))
    }

    // ---- transcript ---------------------------------------------------------------------------------------- //
    pub fn save_transcript(&mut self, items: &[Value], good: bool) -> Result<()> {
        self.transcript_sha = write_json(&self.transcript_path(), &Keyed("items", items))?;
        self.seen = stamp(&self.transcript_path());
        self.saved_len = items.len();
        self.set(Meta::TranscriptSha, json!(self.transcript_sha));
        // An edited transcript becomes "last good" only once the API has accepted it.
        if good && !self.edited_pending {
            std::fs::copy(self.transcript_path(), self.state_dir.join("transcript.last_good.json"))?;
        }
        Ok(())
    }

    /// Adopt transcript.json if someone (usually the model, through bash) changed it since we wrote it. Items
    /// appended in memory since then (this turn's output and tool results) are kept after the edited ones.
    pub fn load_if_edited(&mut self, items: &mut Vec<Value>) -> Loaded {
        let path = self.transcript_path();
        let now = stamp(&path);
        if now.is_some() && now == self.seen {
            return Loaded::Same; // not written since: no need to read and hash it
        }
        let Ok(raw) = std::fs::read(&path) else { return Loaded::Same };
        self.seen = now;
        let h = sha(&raw);
        if h == self.transcript_sha {
            return Loaded::Same;
        }
        self.transcript_sha = h;
        match parse_items(&raw) {
            Err(e) => Loaded::Broken(e.to_string()),
            Ok(edited) => {
                let before = self.saved_len.min(items.len());
                let tail: Vec<Value> = items.split_off(before);
                let after = edited.len();
                let tail_n = tail.len();
                *items = edited;
                items.extend(tail);
                self.edited_pending = true;
                self.add(Meta::TranscriptEdits, 1);
                Loaded::Edited { before, after, tail: tail_n }
            }
        }
    }

    pub fn last_good(&self) -> Option<Vec<Value>> {
        std::fs::read(self.state_dir.join("transcript.last_good.json")).ok().and_then(|r| parse_items(&r).ok())
    }

    // ---- logs ---------------------------------------------------------------------------------------------- //
    pub fn journal(&self, kind: &str, fields: Value) {
        let mut rec = Map::new();
        rec.insert("ts".into(), json!((now() * 1000.0).round() / 1000.0));
        rec.insert("turn".into(), json!(self.n(Meta::Turn)));
        rec.insert("kind".into(), json!(kind));
        if let Value::Object(f) = fields {
            rec.extend(f);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(self.log_dir.join("journal.jsonl")) {
            let _ = writeln!(f, "{}", Value::Object(rec));
        }
    }

    /// The person's own latest messages (at most `n`, oldest first), from the journal: what they typed, without
    /// shared command output or anything a model wrote.
    pub fn person_messages(&self, n: usize) -> Vec<String> {
        let raw = std::fs::read_to_string(self.log_dir.join("journal.jsonl")).unwrap_or_default();
        let mut all: Vec<String> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|r| r["kind"] == "user" && r["context_only"] != json!(true))
            .filter_map(|r| r["text"].as_str().map(String::from))
            .collect();
        let skip = all.len().saturating_sub(n);
        all.drain(..skip);
        all
    }

    pub fn log(&self, msg: &str) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(self.log_dir.join("harness.log")) {
            let _ = writeln!(f, "{} {msg}", local_stamp("%H:%M:%S"));
        }
    }
}

pub fn parse_items(raw: &[u8]) -> Result<Vec<Value>> {
    let v: Value = serde_json::from_slice(raw)?;
    let items = match v {
        Value::Object(mut m) => m.remove("items").unwrap_or(Value::Null),
        other => other,
    };
    match items {
        Value::Array(a) if a.iter().all(|i| i.is_object()) => Ok(a),
        _ => anyhow::bail!("expected {{\"items\": [ {{...}}, ... ]}}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_matches_python_layout() {
        let dir = std::env::temp_dir().join(format!("flash-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hash = write_json(&dir.join("t.json"), &json!({"items": [{"role": "user", "content": "é"}], "e": []})).unwrap();
        let raw = std::fs::read(dir.join("t.json")).unwrap();
        assert_eq!(hash, sha(&raw));
        let v = json!([{"a": "é", "b": [1, 2.5, null]}]);
        assert_eq!(sha_json(&v), sha(serde_json::to_string(&v).unwrap().as_bytes()));
        let items = [json!({"role": "user", "content": "é"})];
        write_json(&dir.join("k.json"), &Keyed("items", &items[..])).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("k.json")).unwrap(), "{\n \"items\": [\n  {\n   \"role\": \"user\",\n   \"content\": \"é\"\n  }\n ]\n}\n");
        // python3 -c 'import json;print(json.dumps({"items":[{"role":"user","content":"é"}],"e":[]},indent=1,ensure_ascii=False))'
        assert_eq!(String::from_utf8(raw).unwrap(), "{\n \"items\": [\n  {\n   \"role\": \"user\",\n   \"content\": \"é\"\n  }\n ],\n \"e\": []\n}\n");
    }

    #[test]
    fn adopts_edits_and_keeps_tail() {
        let dir = std::env::temp_dir().join(format!("flash-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::open(&dir).unwrap();
        let mut items = vec![json!({"n": 1}), json!({"n": 2}), json!({"n": 3})];
        s.save_transcript(&items, true).unwrap();
        assert!(matches!(s.load_if_edited(&mut items), Loaded::Same));
        items.push(json!({"n": 4})); // appended in memory this turn
        std::fs::write(s.transcript_path(), r#"{"items": [{"n": 3}]}"#).unwrap();
        match s.load_if_edited(&mut items) {
            Loaded::Edited { before: 3, after: 1, tail: 1 } => {}
            _ => panic!("edit not adopted"),
        }
        assert_eq!(items, vec![json!({"n": 3}), json!({"n": 4})]);
        assert!(s.edited_pending);
        // An edit of the same size, in place and at once, is still seen.
        s.save_transcript(&items, true).unwrap();
        assert!(matches!(s.load_if_edited(&mut items), Loaded::Same));
        let text = std::fs::read_to_string(s.transcript_path()).unwrap();
        std::fs::write(s.transcript_path(), text.replace("\"n\": 4", "\"n\": 5")).unwrap();
        assert!(matches!(s.load_if_edited(&mut items), Loaded::Edited { .. }), "a same-size edit was missed");
        assert_eq!(items[1], json!({"n": 5}));
        // A file just written has no stamp (it is read); one written a while ago has.
        assert!(stamp(&s.transcript_path()).is_none());
        std::thread::sleep(Duration::from_millis(120));
        assert!(stamp(&s.transcript_path()).is_some(), "a settled file should be trusted by its stamp");
    }

    #[test]
    fn every_field_a_new_session_writes_has_a_meta_key() {
        let d = std::env::temp_dir().join(format!("flash-meta-{}", std::process::id()));
        let s = Session::open(&d).unwrap();
        for k in s.meta.keys() {
            let named = META_KEYS.iter().any(|m| m.key() == k);
            assert!(named, "meta.json field {k:?} has no Meta variant");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
