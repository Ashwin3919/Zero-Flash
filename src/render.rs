//! Markdown in the terminal, line by line as the reply streams: headings, bold, inline code, links, bullet and
//! numbered lists, quotes, tables (drawn once their last row has arrived), and fenced code blocks with light syntax
//! colouring. Prose is wrapped to the reading width (at most 100 columns) with list items hanging under their text.
//! Only used on a colour terminal; everything else gets raw text.

use crate::ui::Theme;
use regex::Regex;
use std::sync::OnceLock;

#[derive(Default)]
pub struct Markdown {
    pending: String,
    in_code: bool,
    lang: String,
    /// Rows of a table being received.
    table: Vec<String>,
    /// The last line written was blank (or nothing was written yet), so a heading needs no blank line before it.
    after_blank: bool,
    started: bool,
    /// Columns to wrap at; None: the terminal's, at most `MAX_WIDTH`.
    width: Option<usize>,
}

/// Lines longer than this are hard to read, however wide the terminal.
const MAX_WIDTH: usize = 100;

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
        Markdown::default()
    }

    /// A renderer that wraps at exactly `cols` columns (tests, and fixed-width output).
    pub fn with_width(cols: usize) -> Markdown {
        Markdown { width: Some(cols.max(20)), ..Markdown::default() }
    }

    fn cols(&self) -> usize {
        self.width.unwrap_or_else(|| match crossterm::terminal::size() {
            Ok((w, _)) if w > 0 => (w as usize).saturating_sub(2).clamp(20, MAX_WIDTH),
            _ => MAX_WIDTH, // width unknown (no terminal, or one that does not say)
        })
    }

    /// Text in; whole rendered lines out (a partial last line waits for its newline).
    pub fn feed(&mut self, t: &str, theme: Theme) -> String {
        self.pending.push_str(t);
        let mut out = String::new();
        while let Some(i) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=i).collect();
            out += &self.line(line.trim_end_matches('\n'), theme);
        }
        out
    }

    /// The rest, at the end of a reply.
    pub fn flush(&mut self, theme: Theme) -> String {
        let line = std::mem::take(&mut self.pending);
        let mut s = if line.is_empty() { String::new() } else { self.line(&line, theme) };
        s += &self.end_table(theme);
        self.in_code = false;
        self.started = false;
        self.after_blank = false;
        if s.ends_with('\n') {
            s.pop();
        }
        s
    }

    /// One source line in; its rendered lines out, each ending in a newline (nothing while a table is arriving).
    fn line(&mut self, line: &str, theme: Theme) -> String {
        if theme == Theme::Mono {
            return format!("{line}\n");
        }
        let trimmed = line.trim();
        if !self.in_code && trimmed.starts_with('|') {
            self.table.push(trimmed.to_string());
            return String::new();
        }
        let mut out = self.end_table(theme);
        out += &self.styled(line, theme);
        out
    }

    fn styled(&mut self, line: &str, theme: Theme) -> String {
        let p = palette(theme);
        let trimmed = line.trim_start();
        let blank = trimmed.is_empty();
        let mut out = String::new();
        if !self.in_code && heading(trimmed).is_some() && self.started && !self.after_blank {
            out.push('\n'); // a heading opens a section: room above it
        }
        out += &self.styled_text(line, trimmed, &p);
        out.push('\n');
        self.started = true;
        self.after_blank = blank && !self.in_code;
        out
    }

    fn styled_text(&mut self, line: &str, trimmed: &str, p: &Palette) -> String {
        let p = p;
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
        let cols = self.cols();
        if let Some(rest) = heading(trimmed) {
            return format!("{}{}{RESET}", p.accent, wrap(&inline(rest, p, p.accent), "", "", cols));
        }
        if trimmed == "---" || trimmed == "***" {
            return format!("{}{}{RESET}", p.dim, "─".repeat(cols.min(40)));
        }
        if let Some(rest) = trimmed.strip_prefix("> ").or_else(|| (trimmed == ">").then_some("")) {
            let bar = format!("{}│ ", p.dim);
            return format!("{}{RESET}", wrap(&inline(rest, p, p.dim), &bar, &bar, cols));
        }
        let indent = &line[..line.len() - trimmed.len()];
        for b in ["- ", "* ", "+ "] {
            if let Some(rest) = trimmed.strip_prefix(b) {
                let (box_, rest) = match rest {
                    r if r.starts_with("[ ] ") => ("☐ ", &r[4..]),
                    r if r.starts_with("[x] ") || r.starts_with("[X] ") => ("☑ ", &r[4..]),
                    r => ("• ", r),
                };
                let first = format!("{indent}{}{box_}{RESET}", p.accent);
                let hang = " ".repeat(indent.len() + 2);
                return wrap(&inline(rest, p, ""), &first, &hang, cols);
            }
        }
        if let Some((num, rest)) = numbered(trimmed) {
            let first = format!("{indent}{}{num}{RESET} ", p.accent);
            let hang = " ".repeat(indent.len() + num.chars().count() + 1);
            return wrap(&inline(rest, p, ""), &first, &hang, cols);
        }
        wrap(&inline(trimmed, p, ""), indent, indent, cols)
    }

    /// Draw the table received so far (nothing when there is none).
    fn end_table(&mut self, theme: Theme) -> String {
        if self.table.is_empty() {
            return String::new();
        }
        let rows = std::mem::take(&mut self.table);
        let out = table(&rows, &palette(theme), self.cols());
        self.started = true;
        self.after_blank = false;
        out
    }
}

/// "1." or "2)" at the start of a line: the number with its mark, and the rest.
fn numbered(t: &str) -> Option<(&str, &str)> {
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let mark = t[digits..].chars().next()?;
    if mark != '.' && mark != ')' {
        return None;
    }
    t[digits + 1..].strip_prefix(' ').map(|rest| (&t[..digits + 1], rest))
}

/// Wrap styled text at `cols` visible columns: `first` in front of the first line, `hang` in front of the others.
/// Words are never split; a word longer than the line gets a line of its own.
fn wrap(text: &str, first: &str, hang: &str, cols: usize) -> String {
    use crate::tui::width;
    let mut out = first.to_string();
    let mut used = width(first);
    let start = used;
    let mut at_start = true;
    for word in text.split(' ') {
        let w = width(word);
        if !at_start && used + 1 + w > cols && used > start {
            out.push('\n');
            out += hang;
            used = width(hang);
            at_start = true;
        }
        if !at_start {
            out.push(' ');
            used += 1;
        }
        out += word;
        used += w;
        at_start = false;
    }
    out
}

fn table_cells(row: &str) -> Vec<String> {
    let inner = row.trim().trim_start_matches('|');
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    inner.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_rule(row: &str) -> bool {
    let cells = table_cells(row);
    !cells.is_empty() && cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

/// A Markdown table as a box with aligned columns; when it is wider than `cols`, each row as a short list instead.
fn table(rows: &[String], p: &Palette, cols: usize) -> String {
    use crate::tui::width;
    let has_header = rows.len() > 1 && is_rule(&rows[1]);
    let body: Vec<Vec<String>> = rows.iter().enumerate()
        .filter(|(i, r)| !(has_header && *i == 1) && !is_rule(r))
        .map(|(_, r)| table_cells(r).iter().map(|c| inline(c, p, "")).collect())
        .collect();
    let n = body.iter().map(|r| r.len()).max().unwrap_or(0);
    if n == 0 {
        return String::new();
    }
    let mut widths = vec![0; n];
    for r in &body {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(width(c));
        }
    }
    let total: usize = widths.iter().sum::<usize>() + 3 * n + 1;
    let mut out = String::new();
    if total > cols {
        // too wide to draw: one block per row, the first cell as its title
        let header: Vec<String> = if has_header { body[0].clone() } else { vec![] };
        for r in body.iter().skip(has_header as usize) {
            out += &format!("{}•{RESET} \x1b[1m{}\x1b[22m\n", p.accent, r.first().cloned().unwrap_or_default());
            for (i, c) in r.iter().enumerate().skip(1) {
                let label = header.get(i).map(|h| format!("{}{}:{RESET} ", p.dim, crate::tui::strip_ansi(h))).unwrap_or_default();
                out += &wrap(c, &format!("  {label}"), "    ", cols);
                out.push('\n');
            }
        }
        return out;
    }
    let line = |l: &str, m: &str, r: &str| {
        format!("{}{l}{}{r}{RESET}\n", p.dim, widths.iter().map(|w| "─".repeat(w + 2)).collect::<Vec<_>>().join(m))
    };
    out += &line("┌", "┬", "┐");
    for (k, r) in body.iter().enumerate() {
        out += &format!("{}│{RESET}", p.dim);
        for (i, w) in widths.iter().enumerate() {
            let c = r.get(i).cloned().unwrap_or_default();
            let pad = " ".repeat(w - width(&c));
            let cell = if has_header && k == 0 { format!("\x1b[1m{c}\x1b[22m") } else { c };
            out += &format!(" {cell}{pad} {}│{RESET}", p.dim);
        }
        out.push('\n');
        if has_header && k == 0 {
            out += &line("├", "┼", "┤");
        }
    }
    out += &line("└", "┴", "┘");
    out
}

fn heading(t: &str) -> Option<&str> {
    let n = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&n).then(|| t[n..].strip_prefix(' ')).flatten()
}

/// **bold**, `code` and [links](url) inside a line; `restore` is the colour the line itself is in.
fn inline(s: &str, p: &Palette, restore: &str) -> String {
    static CODE: OnceLock<Regex> = OnceLock::new();
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    let code = CODE.get_or_init(|| Regex::new(r"`([^`]+)`").unwrap());
    let bold = BOLD.get_or_init(|| Regex::new(r"\*\*([^*]+)\*\*|__([^_]+)__").unwrap());
    let link = LINK.get_or_init(|| Regex::new(r"\[([^\]]+)\]\(([^)\s]+)\)").unwrap());
    // a link shows its text, underlined, and its address dimmed after it
    let linked = |t: &str| link.replace_all(t, |c: &regex::Captures| {
        format!("\x1b[4m{}\x1b[24m {}({}){RESET}{restore}", &c[1], p.dim, &c[2])
    }).into_owned();
    // code spans first, kept apart so bold markers inside them are left alone
    let mut out = String::new();
    let mut last = 0;
    for m in code.captures_iter(s) {
        let whole = m.get(0).unwrap();
        out += &bold.replace_all(&linked(&s[last..whole.start()]), |c: &regex::Captures| {
            format!("\x1b[1m{}\x1b[22m", c.get(1).or(c.get(2)).unwrap().as_str())
        });
        out += &format!("{}{}{RESET}{restore}", p.code, &m[1]);
        last = whole.end();
    }
    out += &bold.replace_all(&linked(&s[last..]), |c: &regex::Captures| format!("\x1b[1m{}\x1b[22m", c.get(1).or(c.get(2)).unwrap().as_str()));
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

    #[test]
    fn draws_tables_once_complete() {
        let mut m = Markdown::with_width(80);
        assert_eq!(m.feed("| Name | Score |\n|---|---:|\n| flash | 14/14 |\n", Theme::Dark), "", "rows wait for the table's end");
        let out = plain(&m.feed("| Claude Code | 14/14 |\nAfter.\n", Theme::Dark));
        assert_eq!(out, "┌─────────────┬───────┐\n│ Name        │ Score │\n├─────────────┼───────┤\n\
│ flash       │ 14/14 │\n│ Claude Code │ 14/14 │\n└─────────────┴───────┘\nAfter.\n");
        // a table at the very end is drawn by flush
        let mut m = Markdown::with_width(80);
        m.feed("| a | b |\n|---|---|\n| 1 | 2 |", Theme::Dark);
        assert!(plain(&m.flush(Theme::Dark)).ends_with("└───┴───┘"));
    }

    #[test]
    fn a_table_too_wide_becomes_a_list() {
        let mut m = Markdown::with_width(30);
        m.feed("| Harness | Time | Notes |\n|---|---|---|\n| flash | 46 s | fastest of the two on this task |\n", Theme::Dark);
        let out = plain(&m.flush(Theme::Dark));
        assert!(out.starts_with("• flash\n  Time: 46 s\n  Notes: fastest of the two"), "{out}");
    }

    #[test]
    fn wraps_prose_and_hangs_list_items() {
        let mut m = Markdown::with_width(24);
        let out = plain(&m.feed("- one two three four five six seven\n12. alpha beta gamma delta epsilon\n", Theme::Dark));
        assert_eq!(out, "• one two three four\n  five six seven\n12. alpha beta gamma\n    delta epsilon\n");
        let mut m = Markdown::with_width(20);
        assert_eq!(plain(&m.feed("a-very-long-word-that-cannot-wrap and more\n", Theme::Dark)),
                   "a-very-long-word-that-cannot-wrap\nand more\n", "a long word gets its own line");
    }

    #[test]
    fn headings_get_room_and_links_show_their_text() {
        let mut m = Markdown::with_width(80);
        let out = plain(&m.feed("# Top\nText.\n## Next\n\n## After blank\nSee [the docs](https://x.dev/a).\n", Theme::Dark));
        assert_eq!(out, "Top\nText.\n\nNext\n\nAfter blank\nSee the docs (https://x.dev/a).\n");
        let mut m = Markdown::with_width(80);
        assert_eq!(plain(&m.feed("```\n| not | a table |\n```\n", Theme::Dark)), "╭─\n│ | not | a table |\n╰─\n", "code stays code");
    }
}
