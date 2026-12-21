//! Running bash inside a sandbox (config "sandbox", flag --sandbox):
//!   off              as Freehand: commands run with your permissions (default)
//!   workspace-write  writes only inside the working directory, the session and temp folders
//!   read-only        no writes outside the session and temp folders (plan mode uses this)
//! "sandbox_network": false also cuts network access. macOS uses sandbox-exec (Seatbelt); Linux uses bubblewrap
//! (`bwrap`) when it is installed. Where neither is available the command is refused rather than run unconfined.

use crate::config::Config;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Off,
    WorkspaceWrite,
    ReadOnly,
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    pub mode: Mode,
    pub network: bool,
    pub writable: Vec<PathBuf>,
    /// Kept read-only even inside a writable folder (the working directory, in read-only mode).
    pub protected: Vec<PathBuf>,
}

impl Sandbox {
    pub fn from_config(cfg: &Config, workdir: &Path, session: &Path, force_read_only: bool) -> Sandbox {
        let mode = if force_read_only {
            Mode::ReadOnly
        } else {
            match cfg.str("sandbox").as_deref() {
                Some("workspace-write") | Some("workspace") | Some("on") => Mode::WorkspaceWrite,
                Some("read-only") | Some("readonly") => Mode::ReadOnly,
                _ => Mode::Off,
            }
        };
        let mut writable = vec![session.to_path_buf()];
        if mode == Mode::WorkspaceWrite {
            writable.push(workdir.to_path_buf());
            for d in cfg.get("extra_dirs").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|d| d.as_str()) {
                writable.push(PathBuf::from(d));
            }
        }
        for t in [std::env::temp_dir(), PathBuf::from("/tmp"), PathBuf::from("/private/tmp"), PathBuf::from("/private/var/folders")] {
            if t.exists() {
                writable.push(t);
            }
        }
        let canon = |p: PathBuf| std::fs::canonicalize(&p).unwrap_or(p);
        let writable = writable.into_iter().map(canon).collect();
        let protected = if mode == Mode::ReadOnly { vec![canon(workdir.to_path_buf())] } else { vec![] };
        Sandbox { mode, network: cfg.bool("sandbox_network", true), writable, protected }
    }

    pub fn describe(&self) -> String {
        match self.mode {
            Mode::Off => "off".into(),
            Mode::WorkspaceWrite => format!("workspace-write{}", if self.network { "" } else { ", no network" }),
            Mode::ReadOnly => format!("read-only{}", if self.network { "" } else { ", no network" }),
        }
    }

    /// The argv that runs `shell -lc cmd` inside the sandbox, or why it cannot.
    pub fn wrap(&self, shell: &str, cmd: &str) -> Result<Vec<String>, String> {
        let plain = vec![shell.to_string(), "-lc".into(), cmd.to_string()];
        if self.mode == Mode::Off {
            return Ok(plain);
        }
        if cfg!(target_os = "macos") {
            return Ok([vec!["/usr/bin/sandbox-exec".to_string(), "-p".into(), self.seatbelt_profile()], plain].concat());
        }
        let bwrap = ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"].iter().find(|p| Path::new(p).exists());
        let Some(bwrap) = bwrap else {
            return Err("the sandbox needs bubblewrap (`bwrap`) on Linux; install it or set \"sandbox\": \"off\"".into());
        };
        let mut argv = vec![bwrap.to_string(), "--ro-bind".into(), "/".into(), "/".into(), "--dev".into(), "/dev".into(), "--proc".into(), "/proc".into()];
        for w in &self.writable {
            let w = w.display().to_string();
            argv.extend(["--bind".into(), w.clone(), w]);
        }
        for p in &self.protected {
            let p = p.display().to_string();
            argv.extend(["--ro-bind".into(), p.clone(), p]);
        }
        if !self.network {
            argv.push("--unshare-net".into());
        }
        argv.push("--die-with-parent".into());
        Ok([argv, plain].concat())
    }

    fn seatbelt_profile(&self) -> String {
        let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\").replace('"', "\\\"");
        let mut s = String::from("(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n");
        for w in &self.writable {
            s += &format!("  (subpath \"{}\")\n", esc(w));
        }
        s += "  (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\") (regex #\"^/dev/fd/\") (regex #\"^/dev/tty\"))\n";
        for p in &self.protected {
            s += &format!("(deny file-write* (subpath \"{}\"))\n", esc(p));
        }
        if !self.network {
            s += "(deny network*)\n(allow network* (remote unix-socket))\n";
        }
        s
    }

    /// What a command prints when the sandbox refused it something.
    pub const REFUSALS: [&'static str; 5] =
        ["Operation not permitted", "Read-only file system", "Permission denied", "Could not resolve host", "Network is unreachable"];

    /// A hint for the model when a sandboxed command was refused something.
    pub fn hint(&self, output: &str) -> Option<String> {
        self.hint_if(refused(output.as_bytes()))
    }

    /// The hint, when the output was seen to say a refusal (`refused`).
    pub fn hint_if(&self, refused: bool) -> Option<String> {
        if self.mode == Mode::Off {
            return None;
        }
        refused.then(|| {
            let what = match self.mode {
                Mode::ReadOnly => "writes are blocked (read-only sandbox; plan mode or \"sandbox\": \"read-only\")",
                _ => "writes outside the working directory are blocked (workspace-write sandbox)",
            };
            format!("[harness] this command ran in a sandbox: {what}{}. If it is needed, say so to the person.",
                    if self.network { "" } else { "; network access is off" })
        })
    }
}

/// Whether `output` says one of the sandbox's refusals (Sandbox::REFUSALS).
pub fn refused(output: &[u8]) -> bool {
    static RE: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::bytes::Regex::new(&Sandbox::REFUSALS.iter().map(|r| regex::escape(r)).collect::<Vec<_>>().join("|")).unwrap()
    });
    re.is_match(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sandbox_blocks_writes_outside() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let base = std::env::temp_dir().join(format!("flash-sbx-{}", std::process::id()));
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let mut cfg = Config::default();
        cfg.set("sandbox", serde_json::json!("workspace-write"));
        // writable: work and the session; the home directory is not
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let sb = Sandbox::from_config(&cfg, &work, &base.join("sess"), false);
        let outside = home.join(format!(".flash-sbx-probe-{}", std::process::id()));
        let cmd = format!("echo ok > {}/in.txt && echo bad > {} ; echo done", work.display(), outside.display());
        let argv = sb.wrap("/bin/bash", &cmd).unwrap();
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(work.join("in.txt").exists(), "{text}");
        assert!(!outside.exists(), "a write outside the workspace got through");
        assert!(sb.hint(&text).is_some(), "{text}");
        let ro = Sandbox::from_config(&cfg, &work, &base.join("sess"), true);
        let argv = ro.wrap("/bin/bash", &format!("echo x > {}/ro.txt", work.display())).unwrap();
        let _ = std::process::Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
        assert!(!work.join("ro.txt").exists());
    }
}
