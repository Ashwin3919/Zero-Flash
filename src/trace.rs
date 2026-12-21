//! The call trace: every request as it went out and what came back, kept outside the session directory
//! (~/.flash/trace/<session>/) so the model, which looks in the session for its context, never finds what it
//! removed. `flash trace <session>` reads it.

use crate::config::flash_home;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Expand the previous requests only when someone asks to see this call. Old traces
/// and the first call after a restart already contain the complete request.
pub fn read_request(dir: &Path, mut n: u64) -> anyhow::Result<Value> {
    let read = |n| -> anyhow::Result<Value> {
        Ok(serde_json::from_slice(&std::fs::read(dir.join(format!("{n:04}.request.json")))?)?)
    };
    let mut record = read(n)?;
    let mut parts = Vec::new();
    let mut count = record["previous_messages"].as_u64().unwrap_or(0);
    while count > 0 {
        n = n.checked_sub(1).ok_or_else(|| anyhow::anyhow!("invalid trace prefix"))?;
        let mut previous = read(n)?;
        let prefix = previous["previous_messages"].as_u64().unwrap_or(0);
        let Value::Array(messages) = previous["body"]["messages"].take() else { anyhow::bail!("missing messages in trace {n}") };
        anyhow::ensure!(prefix + messages.len() as u64 == count, "incomplete trace at request {n}");
        parts.push(messages);
        count = prefix;
    }
    if !parts.is_empty() {
        let messages = record["body"]["messages"].as_array_mut().ok_or_else(|| anyhow::anyhow!("missing trace messages"))?;
        *messages = parts.into_iter().rev().flatten().chain(std::mem::take(messages)).collect();
        record.as_object_mut().unwrap().remove("previous_messages");
    }
    Ok(record)
}

pub struct Trace {
    dir: PathBuf,
    n: u64,
    previous: Option<(usize, String)>,
}

pub fn dir_for(session: &Path) -> PathBuf {
    flash_home().join("trace").join(session.file_name().map(|n| n.to_os_string()).unwrap_or_default())
}

impl Trace {
    pub fn new(session: &Path) -> Trace {
        let dir = dir_for(session);
        let _ = std::fs::create_dir_all(&dir);
        let n = std::fs::read_dir(&dir).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".request.json")).count() as u64).unwrap_or(0);
        Trace { dir, n, previous: None }
    }

    pub fn request(&mut self, turn: u64, purpose: &str, mut body: Value) -> u64 {
        self.n += 1;
        let mut rec = json!({"n": self.n, "turn": turn, "purpose": purpose, "ts": crate::session::now()});
        // Only omit the last call's messages when they are an exact prefix. Edits,
        // compaction and changes of provider naturally start a new full record.
        let previous = self.previous.take();
        if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
            self.previous = Some((messages.len(), crate::session::sha_json(messages)));
            if let Some((count, hash)) = previous {
                if count > 0 && count <= messages.len() && crate::session::sha_json(&messages[..count]) == hash {
                    rec["previous_messages"] = json!(count);
                    messages.drain(..count);
                }
            }
        }
        rec["body"] = body;
        if crate::session::write_json(&self.dir.join(format!("{:04}.request.json", self.n)), &rec).is_err() {
            self.previous = None;
        }
        self.n
    }

    pub fn response(&self, n: u64, ok: bool, fields: Value) {
        let mut rec = json!({"n": n, "ok": ok, "ts": crate::session::now()});
        if let (Some(r), Value::Object(f)) = (rec.as_object_mut(), fields) {
            r.extend(f);
        }
        let _ = crate::session::write_json(&self.dir.join(format!("{n:04}.response.json")), &rec);
    }
}
