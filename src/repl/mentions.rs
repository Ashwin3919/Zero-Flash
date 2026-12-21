//! What a typed message carries besides its text: `@path` mentions, image files, and the small path and
//! clipboard helpers the chat uses around it.

use std::path::{Path, PathBuf};

pub(super) fn expand_tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None if p == "~" => PathBuf::from(std::env::var("HOME").unwrap_or_default()),
        None => PathBuf::from(p),
    }
}

pub(super) fn short_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("");
    if l.chars().count() > 40 { l.chars().take(39).collect::<String>() + "…" } else { l.to_string() }
}

/// `@path` mentions: a file's text is added to the message (up to 256 KB), a folder's listing; images are
/// attached by find_images. Returns the message and what was included.
pub fn expand_mentions(text: &str, workdir: &Path) -> (String, Vec<String>) {
    static MENTION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = MENTION.get_or_init(|| regex::Regex::new(r"(^|\s)@([^\s]+)").unwrap());
    let mut extra = String::new();
    let mut names = vec![];
    for c in re.captures_iter(text) {
        let raw = c[2].trim_end_matches([',', '.', ')', ';', '?', '!', ':']);
        let p = workdir.join(raw);
        if names.contains(&raw.to_string()) {
            continue;
        }
        if p.is_dir() {
            let mut list: Vec<String> = std::fs::read_dir(&p).map(|d| d.flatten().map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                if e.path().is_dir() { n + "/" } else { n }
            }).collect()).unwrap_or_default();
            list.sort();
            list.truncate(300);
            extra += &format!("\n\n<folder path=\"{raw}\">\n{}\n</folder>", list.join("\n"));
            names.push(raw.to_string());
        } else if p.is_file() {
            let low = raw.to_lowercase();
            if ["png", "jpg", "jpeg", "gif", "webp"].iter().any(|e| low.ends_with(&format!(".{e}"))) {
                continue; // attached as an image
            }
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            match std::fs::read(&p).ok().and_then(|b| String::from_utf8(b).ok()) {
                Some(body) if size <= 256 * 1024 => {
                    extra += &format!("\n\n<file path=\"{raw}\">\n{}\n</file>", body.trim_end());
                    names.push(raw.to_string());
                }
                _ => {
                    extra += &format!("\n\n[{raw} is {size} bytes or not text; read it with bash if needed]");
                    names.push(format!("{raw} (path only)"));
                }
            }
        }
    }
    (format!("{text}{extra}"), names)
}

/// Image files a message names: plain or quoted paths, and paths with `\ ` escapes (a file dropped in a terminal).
pub fn find_images(text: &str, workdir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut tokens = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', None) if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ('"' | '\'', None) if cur.is_empty() => quote = Some(c),
            (q, Some(open)) if q == open => {
                quote = None;
                tokens.push(std::mem::take(&mut cur));
            }
            (c, None) if c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            (c, _) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    for t in tokens {
        let t = t.trim_end_matches([',', '.', ')', ';', '?', '!', ':', '"', '\'']);
        let t = t.strip_prefix('@').unwrap_or(t); // picked with @ in the menu
        let low = t.to_lowercase();
        if !["png", "jpg", "jpeg", "gif", "webp"].iter().any(|e| low.ends_with(&format!(".{e}"))) {
            continue;
        }
        let p = if let Some(rest) = t.strip_prefix("~/") { PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest) } else { PathBuf::from(t) };
        let p = if p.is_absolute() { p } else { workdir.join(p) };
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub(super) fn copy_to_clipboard(text: &str) -> bool {
    use std::io::Write;
    for (cmd, args) in [("pbcopy", vec![]), ("wl-copy", vec![]), ("xclip", vec!["-selection", "clipboard"])] {
        if let Ok(mut c) = std::process::Command::new(cmd).args(&args).stdin(std::process::Stdio::piped()).spawn() {
            if let Some(mut i) = c.stdin.take() {
                let _ = i.write_all(text.as_bytes());
            }
            if c.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_dropped_images() {
        let d = std::env::temp_dir().join(format!("flash-img-{}", std::process::id()));
        std::fs::create_dir_all(d.join("my dir")).unwrap();
        std::fs::write(d.join("my dir/shot one.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(d.join("a.jpg"), b"\xff\xd8\xff").unwrap();
        let msg = format!("look at {}/my\\ dir/shot\\ one.png and what is a.jpg? not b.png", d.display());
        let found = find_images(&msg, &d);
        assert_eq!(found, vec![d.join("my dir/shot one.png"), d.join("a.jpg")]);
        assert_eq!(find_images("see @a.jpg", &d), vec![d.join("a.jpg")], "an image picked with @ is attached");
    }
}
