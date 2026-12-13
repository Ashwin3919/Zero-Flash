//! Tab completion in the classic chat and the menu under the input box: /commands, their arguments, session ids
//! for /resume, and `@path`s.

use super::slash;
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Helper};
use std::borrow::Cow;
use std::path::Path;

/// Tab completion: /commands, their arguments, session ids for /resume, and file paths anywhere else.
/// A grey hint shows the rest of the one command a prefix matches.
pub struct Complete {
    pub(super) files: FilenameCompleter,
    pub(super) sessions: Vec<String>,
}

impl Completer for Complete {
    type Candidate = Pair;
    fn complete(&self, line: &str, pos: usize, ctx: &Context<'_>) -> rustyline::Result<(usize, Vec<Pair>)> {
        let head = &line[..pos];
        let pair = |s: &str, d: String| Pair { display: d, replacement: s.to_string() };
        if head.starts_with('/') && !head.contains(' ') {
            let found = slash::completion_names().into_iter().filter(|c| c.starts_with(head)).map(|c| {
                let about = slash::about(c);
                pair(&format!("{c} "), format!("{c:<10} {}", about.chars().take(60).collect::<String>()))
            }).collect();
            return Ok((0, found));
        }
        if let Some((cmd, arg)) = head.split_once(' ') {
            if cmd.starts_with('/') && !arg.contains(' ') {
                let start = cmd.len() + 1;
                let mut opts: Vec<String> = slash::args_for(cmd).iter().map(|s| s.to_string()).collect();
                if cmd == "/resume" {
                    opts.extend(self.sessions.iter().cloned());
                }
                if !opts.is_empty() {
                    return Ok((start, opts.iter().filter(|o| o.starts_with(arg)).map(|o| pair(o, o.clone())).collect()));
                }
            }
        }
        let word_start = head.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        if let Some(w) = head[word_start..].strip_prefix('@') {
            let wd = std::env::current_dir().unwrap_or_default();
            return Ok((word_start, complete_at(w, &wd).into_iter().map(|c| pair(&c, c.clone())).collect()));
        }
        self.files.complete(line, pos, ctx)
    }
}

impl Hinter for Complete {
    type Hint = String;
    fn hint(&self, line: &str, pos: usize, _: &Context<'_>) -> Option<String> {
        if pos != line.len() || !line.starts_with('/') || line.contains(' ') || line.len() < 2 {
            return None;
        }
        let m: Vec<&str> = slash::completion_names().into_iter().filter(|c| c.starts_with(line)).collect();
        (m.len() == 1 && m[0] != line).then(|| m[0][line.len()..].to_string())
    }
}

impl Highlighter for Complete {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Cow::Owned(format!("\x1b[2m{hint}\x1b[0m"))
    }
}
impl Validator for Complete {}
impl Helper for Complete {}

/// The menu under the input: /commands, their arguments, @paths.
pub(super) fn popup_for(before: &str, workdir: &Path, sessions: &[String]) -> Vec<(String, String)> {
    let word_start = before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
    let word = &before[word_start..];
    if let Some(w) = word.strip_prefix('@') {
        return complete_at(w, workdir).into_iter().take(8).map(|c| (c, String::new())).collect();
    }
    if !before.starts_with('/') {
        return vec![];
    }
    match before.split_once(' ') {
        None => slash::menu_matches(before).into_iter().map(|c| (c.to_string(), slash::menu_about(c))).collect(),
        Some((cmd, arg)) if !arg.contains(' ') => {
            let mut opts: Vec<String> = slash::args_for(cmd).iter().map(|s| s.to_string()).collect();
            if cmd == "/resume" {
                opts.extend(sessions.iter().cloned());
            }
            opts.into_iter().filter(|o| o.starts_with(arg) && o != arg).map(|o| (o, String::new())).collect()
        }
        _ => vec![],
    }
}

/// Completions for a path being typed after `@`.
pub(super) fn complete_at(word: &str, workdir: &Path) -> Vec<String> {
    let (dir, prefix) = match word.rfind('/') {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word),
    };
    let base = workdir.join(dir);
    let mut out: Vec<String> = std::fs::read_dir(&base).map(|d| d.flatten().filter_map(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        if !n.starts_with(prefix) || (n.starts_with('.') && !prefix.starts_with('.')) {
            return None;
        }
        Some(format!("@{dir}{n}{}", if e.path().is_dir() { "/" } else { "" }))
    }).collect()).unwrap_or_default();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyline::history::DefaultHistory;

    #[test]
    fn completes_commands_and_args() {
        let c = Complete { files: FilenameCompleter::new(), sessions: vec!["20261211-000000-abcdef".into()] };
        let h = DefaultHistory::new();
        let ctx = Context::new(&h);
        let (start, m) = c.complete("/ef", 3, &ctx).unwrap();
        assert_eq!((start, m.iter().map(|p| p.replacement.as_str()).collect::<Vec<_>>()), (0, vec!["/effort "]));
        let (_, m) = c.complete("/di", 3, &ctx).unwrap();
        assert_eq!(m.len(), 1); // /diff
        let (_, m) = c.complete("/d", 2, &ctx).unwrap();
        assert_eq!(m.len(), 2); // /diff, /doctor
        let (start, m) = c.complete("/theme l", 8, &ctx).unwrap();
        assert_eq!((start, m[0].replacement.as_str()), (7, "light"));
        let (_, m) = c.complete("/resume 2026", 12, &ctx).unwrap();
        assert_eq!(m[0].replacement, "20261211-000000-abcdef");
        assert_eq!(c.hint("/und", 4, &ctx).as_deref(), Some("o"));
        assert_eq!(c.hint("/e", 2, &ctx), None); // /effort, /exit, /export: no single match
    }

    #[test]
    fn the_menu_finds_commands_by_what_they_do() {
        let names = |q: &str| popup_for(q, Path::new("."), &[]).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(names("/di")[0], "/diff", "names that start with the text come first");
        assert!(names("/undo").contains(&"/rewind".to_string()), "\"undo\" also finds /rewind: {:?}", names("/undo"));
        assert_eq!(names("/undo")[0], "/undo");
        assert!(names("/cost").first().map(|n| n == "/status").unwrap_or(false), "an alias typed in full runs its command: {:?}", names("/cost"));
        assert_eq!(names("/reset")[0], "/new", "a hidden alias is not replaced by a description match");
        assert!(names("/zzzz").is_empty());
    }
}
