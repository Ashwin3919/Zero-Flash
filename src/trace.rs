//! The call trace: every request as it went out and what came back, kept outside the session directory
//! (~/.flash/trace/<session>/) so the model, which looks in the session for its context, never finds what it
//! removed. `flash trace <session>` reads it.

use crate::config::flash_home;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub struct Trace {
    dir: PathBuf,
    n: u64,
}

pub fn dir_for(session: &Path) -> PathBuf {
    flash_home().join("trace").join(session.file_name().map(|n| n.to_os_string()).unwrap_or_default())
}

impl Trace {
    pub fn new(session: &Path) -> Trace {
        let dir = dir_for(session);
        let _ = std::fs::create_dir_all(&dir);
        let n = std::fs::read_dir(&dir).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".request.json")).count() as u64).unwrap_or(0);
        Trace { dir, n }
    }

    pub fn request(&mut self, turn: u64, purpose: &str, body: &Value) -> u64 {
        self.n += 1;
        let rec = json!({"n": self.n, "turn": turn, "purpose": purpose, "ts": crate::session::now(), "body": body});
        let _ = crate::session::write_json(&self.dir.join(format!("{:04}.request.json", self.n)), &rec);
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
