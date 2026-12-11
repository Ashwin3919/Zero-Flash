//! Markdown in the terminal, line by line as the reply streams: headings, bold, inline code, lists, quotes, and
//! fenced code blocks with light syntax colouring. Only used on a colour terminal; everything else gets raw text.

use crate::ui::Theme;
use regex::Regex;
use std::sync::OnceLock;

pub struct Markdown {
    pending: String,
    in_code: bool,
    lang: String,
}

const RESET: &str = "\x1b[0m";

struct Palette {
    accent: &'static str,
    code: &'static str,
    dim: &'static str,
    string: &'static str,
    keyword: &'static str,
}

fn palette(t: Theme) -> Palette {
    match t {
        Theme::Light => Palette { accent: "\x1b[1;34m", code: "\x1b[35m", dim: "\x1b[90m", string: "\x1b[32m", keyword: "\x1b[34m" },
        _ => Palette { accent: "\x1b[1;36m", code: "\x1b[33m", dim: "\x1b[2m", string: "\x1b[32m", keyword: "\x1b[35m" },
    }
}

fn keywords() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"\b(fn|let|mut|pub|use|impl|struct|enum|match|if|else|for|while|loop|return|async|await|def|class|import|from|as|with|try|except|finally|raise|lambda|function|const|var|export|interface|type|new|this|self|None|True|False|null|true|false|nil|go|func|package|defer|select|case|switch|break|continue|in|of|do|then|fi|esac|echo|local)\b").unwrap()
    })
}

impl Markdown {
    pub fn new() -> Markdown {
        Markdown { pending: String::new(), in_code: false, lang: String::new() }
    }

    /// Text in; whole rendered lines out (a partial last line waits for its newline).
    pub fn feed(&mut self, t: &str, theme: Theme) -> String {
        self.pending.push_str(t);
        let mut out = String::new();
        while let Some(i) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=i).collect();
            out += &self.line(line.trim_end_matches('\n'), theme);
            out.push('\n');
        }
        out
    }

    /// The rest, at the end of a reply.
    pub fn flush(&mut self, theme: Theme) -> String {
        if self.pending.is_empty() {
            self.in_code = false;
            return String::new();
        }
        let line = std::mem::take(&mut self.pending);
        let s = self.line(&line, theme);
        self.in_code = false;
        s
    }

    fn line(&mut self, line: &str, theme: Theme) -> String {
        if theme == Theme::Mono {
            return line.to_string();
        }
        let p = palette(theme);
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            self.in_code = !self.in_code;
            if self.in_code {
                self.lang = trimmed.trim_start_matches('`').trim().to_string();
                let label = if self.lang.is_empty() { String::new() } else { format!(" {}", self.lang) };
                return format!("{}╭─{label}{RESET}", p.dim);
            }
            return format!("{}╰─{RESET}", p.dim);
        }
        if self.in_code {
            return format!("{}│{RESET} {}", p.dim, code_line(line, &self.lang, &p));
        }
        if let Some(rest) = heading(trimmed) {
            return format!("{}{}{RESET}", p.accent, inline(rest, &p, p.accent));
        }
        if trimmed == "---" || trimmed == "***" {
            return format!("{}{}{RESET}", p.dim, "─".repeat(40));
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            return format!("{}│ {}{RESET}", p.dim, inline(rest, &p, p.dim));
        }
        let indent = &line[..line.len() - trimmed.len()];
        for b in ["- ", "* ", "+ "] {
            if let Some(rest) = trimmed.strip_prefix(b) {
                let (box_, rest) = match rest {
                    r if r.starts_with("[ ] ") => ("☐ ", &r[4..]),
                    r if r.starts_with("[x] ") || r.starts_with("[X] ") => ("☑ ", &r[4..]),
                    r => ("• ", r),
                };
                return format!("{indent}{}{box_}{RESET}{}", p.accent, inline(rest, &p, ""));
            }
        }
        format!("{indent}{}", inline(trimmed, &p, ""))
    }
}

fn heading(t: &str) -> Option<&str> {
    let n = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&n).then(|| t[n..].strip_prefix(' ')).flatten()
}

/// **bold**, `code`, and *italic* inside a line; `restore` is the colour the line itself is in.
fn inline(s: &str, p: &Palette, restore: &str) -> String {
    static CODE: OnceLock<Regex> = OnceLock::new();
    static BOLD: OnceLock<Regex> = OnceLock::new();
    let code = CODE.get_or_init(|| Regex::new(r"`([^`]+)`").unwrap());
    let bold = BOLD.get_or_init(|| Regex::new(r"\*\*([^*]+)\*\*|__([^_]+)__").unwrap());
    // code spans first, kept apart so bold markers inside them are left alone
    let mut out = String::new();
    let mut last = 0;
    for m in code.captures_iter(s) {
        let whole = m.get(0).unwrap();
        out += &bold.replace_all(&s[last..whole.start()], |c: &regex::Captures| {
            format!("\x1b[1m{}\x1b[22m", c.get(1).or(c.get(2)).unwrap().as_str())
        });
        out += &format!("{}{}{RESET}{restore}", p.code, &m[1]);
        last = whole.end();
    }
    out += &bold.replace_all(&s[last..], |c: &regex::Captures| format!("\x1b[1m{}\x1b[22m", c.get(1).or(c.get(2)).unwrap().as_str()));
    out
}

fn code_line(line: &str, lang: &str, p: &Palette) -> String {
    let comment = match lang {
        "py" | "python" | "sh" | "bash" | "shell" | "zsh" | "ruby" | "rb" | "yaml" | "yml" | "toml" | "" => Some("#"),
        _ => Some("//"),
    };
    let (code, rest) = match comment.and_then(|c| find_comment(line, c)) {
        Some(i) => (&line[..i], &line[i..]),
        None => (line, ""),
    };
    // strings, then keywords outside them
    let mut out = String::new();
    let mut in_str: Option<char> = None;
    let mut word = String::new();
    let flush_word = |w: &mut String, out: &mut String| {
        if !w.is_empty() {
            if keywords().is_match(w) && keywords().find(w).map(|m| m.as_str().len() == w.len()).unwrap_or(false) {
                *out += &format!("{}{w}{RESET}", p.keyword);
            } else {
                *out += w;
            }
            w.clear();
        }
    };
    for c in code.chars() {
        match in_str {
            Some(q) => {
                out.push(c);
                if c == q {
                    out += RESET;
                    in_str = None;
                }
            }
            None if c == '"' || c == '\'' || c == '`' => {
                flush_word(&mut word, &mut out);
                out += p.string;
                out.push(c);
                in_str = Some(c);
            }
            None if c.is_alphanumeric() || c == '_' => word.push(c),
            None => {
                flush_word(&mut word, &mut out);
                out.push(c);
            }
        }
    }
    flush_word(&mut word, &mut out);
    if in_str.is_some() {
        out += RESET;
    }
    if !rest.is_empty() {
        out += &format!("{}{rest}{RESET}", p.dim);
    }
    out
}

/// Where a comment starts, outside strings.
fn find_comment(line: &str, marker: &str) -> Option<usize> {
    let mut q: Option<char> = None;
    for (i, c) in line.char_indices() {
        match q {
            Some(x) if c == x => q = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => q = Some(c),
            None if line[i..].starts_with(marker) && (marker != "#" || i == 0 || line[..i].ends_with(' ')) => return Some(i),
            None => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plain(s: &str) -> String {
        Regex::new(r"\x1b\[[0-9;]*m").unwrap().replace_all(s, "").into_owned()
    }
    #[test]
    fn renders_lines() {
        let mut m = Markdown::new();
        let out = m.feed("# Title\nSome **bold** and `code`.\n- item\n```py\nx = 'a'  # note\n```\nrest", Theme::Dark);
        assert_eq!(plain(&out), "Title\nSome bold and code.\n• item\n╭─ py\n│ x = 'a'  # note\n╰─\n");
        assert!(out.contains("\x1b[1mbold\x1b[22m"));
        assert_eq!(plain(&m.flush(Theme::Dark)), "rest");
        // a line split across deltas waits for its end
        let mut m = Markdown::new();
        assert_eq!(m.feed("hel", Theme::Dark), "");
        assert_eq!(plain(&m.feed("lo\n", Theme::Dark)), "hello\n");
    }
}
