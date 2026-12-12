//! How a turn ends: its `Status` (and exit code), the `Outcome` the front ends show, and `Interrupted`.

use super::ModelError;

pub enum Fail {
    Model(ModelError),
    Cancelled,
}

/// The person stopped the turn (Esc / Ctrl+C). The caller runs `Agent::interrupted` to close it cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// How a run ended. The names (`as_str`) are what meta.json, the journal, hooks and the web/ACP front ends see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Done,
    Error,
    ContextFull,
    StoppedMaxTurns,
    StoppedMaxCost,
    StoppedRefusal,
    Interrupted,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::Error => "error",
            Status::ContextFull => "context_full",
            Status::StoppedMaxTurns => "stopped_max_turns",
            Status::StoppedMaxCost => "stopped_max_cost",
            Status::StoppedRefusal => "stopped_refusal",
            Status::Interrupted => "interrupted",
        }
    }

    /// `flash -p` / `flash sub` exit code: 0 done, 1 error, 2 stopped by a limit, 130 interrupted.
    pub fn exit_code(self) -> i32 {
        match self {
            Status::Done => 0,
            Status::Error => 1,
            Status::Interrupted => 130,
            Status::ContextFull | Status::StoppedMaxTurns | Status::StoppedMaxCost | Status::StoppedRefusal => 2,
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub struct Outcome {
    pub status: Status,
    pub summary: String,
}

impl Outcome {
    pub(super) fn new(status: Status, summary: impl Into<String>) -> Outcome {
        Outcome { status, summary: summary.into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_keep_their_names_and_exit_codes() {
        let all = [
            (Status::Done, "done", 0),
            (Status::Error, "error", 1),
            (Status::ContextFull, "context_full", 2),
            (Status::StoppedMaxTurns, "stopped_max_turns", 2),
            (Status::StoppedMaxCost, "stopped_max_cost", 2),
            (Status::StoppedRefusal, "stopped_refusal", 2),
            (Status::Interrupted, "interrupted", 130),
        ];
        for (s, name, code) in all {
            assert_eq!((s.as_str(), s.exit_code(), s.to_string()), (name, code, name.to_string()));
        }
    }
}
