//! The engine reports only through `ui::Display` (events, and the terminal behind them); it never draws on the
//! terminal itself. That is what lets an SDK, a cloud job, ACP or the web page run it with no terminal at all.
//! This test keeps it so: the engine's files may not reach for the interface, the keyboard or stdout.

use std::path::{Path, PathBuf};

/// The engine: the loop, the app layer every front end shares, and the blocks under them.
const ENGINE: &[&str] = &[
    "src/agent", "src/app.rs", "src/provider", "src/tool.rs", "src/session.rs", "src/permissions.rs", "src/sandbox.rs",
    "src/hooks.rs", "src/compaction.rs", "src/context.rs", "src/snapshots.rs", "src/retry.rs", "src/meter.rs",
    "src/trace.rs", "src/judge.rs", "src/config.rs",
];

/// What only a front end may use.
const FRONT_END: &[&str] = &[
    "crate::tui", "crate::repl", "crate::render", "crate::keys", "crate::web", "crate::acp", "crossterm", "rustyline",
    "out!(", "println!(", "print!(", "eprintln!(", "eprint!(",
];

fn rust_files(p: &Path, into: &mut Vec<PathBuf>) {
    if p.is_dir() {
        for e in std::fs::read_dir(p).unwrap().flatten() {
            rust_files(&e.path(), into);
        }
    } else if p.extension().is_some_and(|e| e == "rs") {
        into.push(p.to_path_buf());
    }
}

#[test]
fn the_engine_never_draws_on_the_terminal() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![];
    for e in ENGINE {
        let p = root.join(e);
        assert!(p.exists(), "{e} moved: update ENGINE in this test");
        rust_files(&p, &mut files);
    }
    let mut found = vec![];
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            for word in FRONT_END {
                if code.contains(word) {
                    found.push(format!("{}:{}: {}", f.strip_prefix(root).unwrap().display(), n + 1, line.trim()));
                }
            }
        }
    }
    assert!(found.is_empty(), "the engine reaches for the terminal; report through agent.ui (ui::Display) instead:\n{}", found.join("\n"));
}
