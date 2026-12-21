//! /goal: a standing goal the chat works toward, turn after turn. Only the chat has it; the engine knows nothing of
//! goals. This file reads the model's verdict from a reply.

/// What a reply says about the goal, read from its last line only.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum GoalVerdict {
    Met,
    Blocked(String),
    Continue,
}

/// The verdict on the reply's last non-empty line: exactly `GOAL MET` (markdown and trailing punctuation aside), or a
/// line that starts with `GOAL BLOCKED`. The words anywhere else ("I cannot say GOAL MET yet") are no verdict.
pub(super) fn goal_verdict(reply: &str) -> GoalVerdict {
    let lines: Vec<&str> = reply.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let Some(last) = lines.last() else { return GoalVerdict::Continue };
    let bare = last.trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '#' | '>' | ' '));
    if let Some(rest) = bare.strip_prefix("GOAL MET") {
        if rest.chars().all(|c| c.is_whitespace() || c.is_ascii_punctuation() || matches!(c, '✓' | '✅')) {
            return GoalVerdict::Met;
        }
    }
    if let Some(rest) = bare.strip_prefix("GOAL BLOCKED") {
        let why = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-' | '—' | '.' | '*' | '_' | '`')).trim();
        let why = if why.is_empty() { lines.len().checked_sub(2).map(|i| lines[i]).unwrap_or("no reason given") } else { why };
        return GoalVerdict::Blocked(why.to_string());
    }
    GoalVerdict::Continue
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_line_decides() {
        assert_eq!(goal_verdict("All 15 tests pass.\n\nGOAL MET"), GoalVerdict::Met);
        assert_eq!(goal_verdict("done\n**GOAL MET** ✅\n"), GoalVerdict::Met);
        assert_eq!(goal_verdict("`GOAL MET`."), GoalVerdict::Met);
        // the words elsewhere are no verdict
        assert_eq!(goal_verdict("I cannot say GOAL MET because the tests fail."), GoalVerdict::Continue);
        assert_eq!(goal_verdict("GOAL MET\nbut one test still fails"), GoalVerdict::Continue);
        assert_eq!(goal_verdict("GOAL MET? not yet"), GoalVerdict::Continue);
        assert_eq!(goal_verdict(""), GoalVerdict::Continue);
        assert_eq!(goal_verdict("tried\nGOAL BLOCKED: the API key is missing"), GoalVerdict::Blocked("the API key is missing".into()));
        assert_eq!(goal_verdict("The database is down.\nGOAL BLOCKED"), GoalVerdict::Blocked("The database is down.".into()));
    }
}
