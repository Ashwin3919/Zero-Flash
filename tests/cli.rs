//! End-to-end: the real `flash` binary against a scripted, local OpenAI-compatible server. Each test gets its
//! own FLASH_HOME, work folder and server, so they run in parallel and never touch the network.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

/// One scripted reply: an HTTP status and, for 200, the SSE chunks of a streamed chat completion.
enum Reply {
    Stream(Vec<Value>),
    Status(u16, &'static str),
}

/// A local server that answers POST /v1/chat/completions with the scripted replies in order, and keeps every
/// request body it got.
struct Mock {
    base: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    fn start(replies: Vec<Reply>) -> Mock {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr().to_ip().unwrap());
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                seen.lock().unwrap().push(serde_json::from_str(&body).unwrap_or(Value::Null));
                let response = match replies.next() {
                    Some(Reply::Stream(chunks)) => {
                        let mut sse: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
                        sse.push_str("data: [DONE]\n\n");
                        tiny_http::Response::from_string(sse)
                            .with_header("Content-Type: text/event-stream".parse::<tiny_http::Header>().unwrap())
                    }
                    Some(Reply::Status(code, body)) => tiny_http::Response::from_string(body).with_status_code(code),
                    None => tiny_http::Response::from_string("{\"error\": \"no more replies\"}").with_status_code(500),
                };
                let _ = req.respond(response);
            }
        });
        Mock { base, requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn tool_call(command: &str) -> Reply {
    let args = json!({"command": command, "description": "run it"}).to_string();
    Reply::Stream(vec![
        json!({"model": "mock", "choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
            "function": {"name": "bash", "arguments": args}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}),
    ])
}

fn answer(text: &str) -> Reply {
    Reply::Stream(vec![
        json!({"model": "mock", "choices": [{"delta": {"content": text}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 120, "completion_tokens": 5}}),
    ])
}

/// A scratch folder that is removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("flash-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("work")).unwrap();
        Scratch(d)
    }
    fn work(&self) -> PathBuf {
        self.0.join("work")
    }
    fn session(&self) -> PathBuf {
        self.0.join("session")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn flash(dir: &Scratch, mock: &Mock, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flash"))
        .env("FLASH_HOME", dir.0.join("home"))
        .env("FLASH_E2E_KEY", "test-key")
        .env_remove("FLASH_SESSION")
        .env_remove("FLASH_SUB_DEPTH")
        .args(["--provider", "openai-chat", "--api-base", &mock.base, "--api-key-env", "FLASH_E2E_KEY", "-m", "mock"])
        .arg("-C")
        .arg(dir.work())
        .arg("--session-dir")
        .arg(dir.session())
        .args(extra)
        .output()
        .unwrap()
}

fn read_json(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn runs_a_tool_call_and_returns_the_answer() {
    let dir = Scratch::new("roundtrip");
    let mock = Mock::start(vec![tool_call("echo flash-e2e-marker"), answer("all done")]);
    let out = flash(&dir, &mock, &["-q", "-p", "say the marker"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "all done");

    // the second request carried the command's output back to the model
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let sent = reqs[1]["messages"].to_string();
    assert!(sent.contains("flash-e2e-marker"), "tool output missing from the follow-up request: {sent}");
    assert_eq!(reqs[0]["tools"][0]["function"]["name"], json!("bash"));

    // the session on disk: the transcript, and meta with the counts
    let meta = read_json(&dir.session().join(".state/meta.json"));
    assert_eq!(meta["status"], json!("done"));
    assert_eq!(meta["turn"], json!(2));
    assert_eq!(meta["bash_calls"], json!(1));
    assert_eq!(meta["input_tokens"], json!(220));
    let transcript = read_json(&dir.session().join("transcript.json"));
    let items = transcript["items"].as_array().expect("transcript.json holds {\"items\": [...]}");
    assert!(items.len() >= 4, "user, call, result, answer: {transcript}");
    assert!(items.iter().any(|i| i["role"] == "assistant" && i["content"] == "all done"), "{transcript}");
    assert!(items.iter().any(|i| i["role"] == "tool" && i["content"].to_string().contains("flash-e2e-marker")));
}

#[test]
fn stops_at_max_turns_with_exit_code_2() {
    let dir = Scratch::new("maxturns");
    let mock = Mock::start(vec![tool_call("true"), answer("never sent")]);
    let out = flash(&dir, &mock, &["--max-turns", "1", "-p", "loop"]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(read_json(&dir.session().join(".state/meta.json"))["status"], json!("stopped_max_turns"));
}

#[test]
fn a_rejected_key_fails_at_once_with_exit_code_1() {
    let dir = Scratch::new("auth");
    let mock = Mock::start(vec![Reply::Status(401, r#"{"error": {"message": "bad key", "type": "authentication_error"}}"#)]);
    let out = flash(&dir, &mock, &["-p", "hello"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(mock.requests().len(), 1, "a 401 is not retried");
    assert!(String::from_utf8_lossy(&out.stderr).contains("bad key"));
}

#[test]
fn rejects_unknown_options() {
    let out = Command::new(env!("CARGO_BIN_EXE_flash")).arg("--no-such-flag").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown option --no-such-flag"));
}
