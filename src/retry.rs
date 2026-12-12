//! The retry policy for model calls, kept apart from the loop so it can be read and tested on its own:
//! which failures to wait out (and for how long) and which to hand back to the turn as they are.

use crate::compaction;
use crate::provider::{self, SendError};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// Error codes that waiting does not fix.
const NON_RETRYABLE: &[&str] = &[
    "insufficient_quota", "quota_exceeded", "usage_limit_reached", "billing_hard_limit_reached", "invalid_api_key",
    "authentication_error", "permission_error", "invalid_request_error", "context_length_exceeded",
    "model_not_found", "content_policy_violation", "not_found_error",
];

/// Stream error codes that are worth another try.
const RETRYABLE_STREAM: &[&str] = &["overloaded_error", "api_error", "server_error", "rate_limit_error", "rate_limit_exceeded"];

/// The longest wait between two attempts, in seconds.
const MAX_WAIT_S: f64 = 120.0;

/// A failed model call, as the turn sees it.
#[derive(Debug)]
pub struct ModelError {
    /// 0: no answer at all; 200: an error inside a streamed reply.
    pub status: u16,
    pub body: String,
    pub code: Option<String>,
}

impl ModelError {
    pub fn new(status: u16, body: String) -> Self {
        let code = provider::error_code(&body);
        ModelError { status, body, code }
    }
    pub fn text(&self) -> String {
        let msg = provider::error_message(&self.body);
        if self.status == 0 { msg } else { format!("HTTP {}: {msg}", self.status) }
    }
    /// The API refused a transcript the model edited (so the last accepted one can be restored).
    pub fn rejects_transcript_edit(&self) -> bool {
        self.status == 400
            || (self.status == 200
                && matches!(self.code.as_deref(), Some("validation_error" | "invalid_request_error"))
                && unpaired().is_match(&self.body))
    }
    /// The request did not fit the model's context window.
    pub fn overflow(&self) -> bool {
        compaction::overflow(self.status, self.code.as_deref(), &self.body)
    }
}

/// A 400 about a tool call without its result (or the reverse).
pub fn unpaired() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)`tool_use` ids were found without `tool_result` blocks|No tool output found for function call|must be followed by tool messages responding to each|no tool call found for function call output").unwrap()
    })
}

/// A 429 that waiting will not fix: a spent quota or a billing limit.
fn quota_exhausted() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)exceeded your current quota|insufficient_quota|billing|quota exceeded|usage limit").unwrap())
}

/// What to do after a failed send.
#[derive(Debug)]
pub enum Decision {
    /// The person stopped it.
    Cancelled,
    /// Give up: the turn decides what to do with the error.
    GiveUp(ModelError),
    /// Wait `wait_s` and send again (counts toward max_retries).
    Retry { reason: String, wait_s: f64, err: ModelError },
    /// No connection: wait and try again (counted apart, with its own longer waits).
    Reconnect(String),
}

/// `base * 2^tries`, capped.
fn backoff(base: f64, tries: u32) -> f64 {
    (base * 2f64.powi(tries as i32)).min(MAX_WAIT_S)
}

/// The wait before reconnect attempt `n` (1-based): 5, 10, 20, 40, then 60 seconds.
pub fn reconnect_wait(n: u32) -> f64 {
    (5.0 * 2f64.powi(n.clamp(1, 4) as i32 - 1)).min(60.0)
}

/// Decide about one failure. `tries` is how many retries came before; `edited_pending` says the transcript the
/// model edited has not been accepted by the API yet (an error then may be the edit's fault: no retry).
pub fn decide(err: SendError, tries: u32, edited_pending: bool) -> Decision {
    match err {
        SendError::Cancelled => Decision::Cancelled,
        SendError::Http { status, body, retry_after } => {
            let e = ModelError::new(status, body);
            let quota = status == 429 && quota_exhausted().is_match(&e.body);
            let fatal_code = e.code.as_deref().is_some_and(|c| NON_RETRYABLE.contains(&c));
            let transient = matches!(status, 408 | 409 | 429) || status >= 500;
            if quota || fatal_code || !transient {
                return Decision::GiveUp(e);
            }
            let base = if status == 429 { 2.0 } else { 0.5 };
            let wait_s = retry_after.map(|w| w.min(MAX_WAIT_S)).unwrap_or_else(|| backoff(base, tries));
            Decision::Retry { reason: format!("HTTP {status}"), wait_s, err: e }
        }
        SendError::Stream { code, body } => {
            let e = ModelError::new(200, body);
            let retryable = code.as_deref().is_none_or(|c| RETRYABLE_STREAM.contains(&c));
            if !retryable || e.overflow() || (edited_pending && e.rejects_transcript_edit()) {
                return Decision::GiveUp(e);
            }
            let reason = format!("the stream failed ({})", code.unwrap_or_default());
            Decision::Retry { reason, wait_s: 0.5 * 2f64.powi(tries as i32), err: e }
        }
        SendError::Interrupted(msg) => Decision::Retry { reason: msg.clone(), wait_s: 0.5 * 2f64.powi(tries as i32), err: ModelError::new(0, msg) },
        SendError::Network(msg) => Decision::Reconnect(msg),
    }
}

/// How a failure is recorded in the call trace.
pub fn trace_record(err: &SendError) -> Value {
    match err {
        SendError::Cancelled => json!({"error": "cancelled"}),
        SendError::Http { status, body, .. } => json!({"status": status, "error": body}),
        SendError::Stream { body, .. } => json!({"status": 200, "error": body}),
        SendError::Interrupted(msg) | SendError::Network(msg) => json!({"error": msg}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16, body: &str, retry_after: Option<f64>) -> SendError {
        SendError::Http { status, body: body.into(), retry_after }
    }

    #[test]
    fn waits_out_overload_and_rate_limits() {
        match decide(http(529, "{}", None), 0, false) {
            Decision::Retry { wait_s, reason, .. } => assert_eq!((wait_s, reason.as_str()), (0.5, "HTTP 529")),
            d => panic!("{d:?}"),
        }
        match decide(http(429, "{}", None), 2, false) {
            Decision::Retry { wait_s, .. } => assert_eq!(wait_s, 8.0),
            d => panic!("{d:?}"),
        }
        match decide(http(503, "{}", Some(500.0)), 0, false) {
            Decision::Retry { wait_s, .. } => assert_eq!(wait_s, MAX_WAIT_S, "retry-after is capped"),
            d => panic!("{d:?}"),
        }
        match decide(http(500, "{}", None), 20, false) {
            Decision::Retry { wait_s, .. } => assert_eq!(wait_s, MAX_WAIT_S, "backoff is capped"),
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn gives_up_on_what_waiting_cannot_fix() {
        assert!(matches!(decide(http(400, "{}", None), 0, false), Decision::GiveUp(_)));
        assert!(matches!(decide(http(401, "{}", None), 0, false), Decision::GiveUp(_)));
        let quota = r#"{"error": {"message": "You exceeded your current quota"}}"#;
        assert!(matches!(decide(http(429, quota, None), 0, false), Decision::GiveUp(_)));
        let auth = r#"{"error": {"type": "authentication_error", "message": "bad key"}}"#;
        assert!(matches!(decide(http(500, auth, None), 0, false), Decision::GiveUp(_)));
    }

    #[test]
    fn stream_errors_and_connections() {
        let s = |code: Option<&str>| SendError::Stream { code: code.map(String::from), body: "{}".into() };
        assert!(matches!(decide(s(Some("overloaded_error")), 0, false), Decision::Retry { .. }));
        assert!(matches!(decide(s(None), 0, false), Decision::Retry { .. }));
        assert!(matches!(decide(s(Some("invalid_request_error")), 0, false), Decision::GiveUp(_)));
        assert!(matches!(decide(SendError::Network("dns".into()), 0, false), Decision::Reconnect(_)));
        assert!(matches!(decide(SendError::Cancelled, 0, false), Decision::Cancelled));
        assert_eq!([1, 2, 3, 4, 9].map(reconnect_wait), [5.0, 10.0, 20.0, 40.0, 40.0]);
    }
}
