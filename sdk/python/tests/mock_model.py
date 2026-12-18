"""A local OpenAI-compatible server for the tests: answers each POST to /v1/chat/completions with the next scripted
streamed reply, and keeps the request bodies."""

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def tool_call(command):
    args = json.dumps({"command": command, "description": "run it"})
    return [
        {"model": "mock", "choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                                                 "function": {"name": "bash", "arguments": args}}]}}]},
        {"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}},
    ]


def answer(text):
    return [
        {"model": "mock", "choices": [{"delta": {"content": text}}]},
        {"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 120, "completion_tokens": 5}},
    ]


def status(code, body):
    return (code, body)


class Mock:
    def __init__(self, replies):
        self.replies = list(replies)
        self.requests = []
        self.headers = []
        mock = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                mock.requests.append(json.loads(body or b"null"))
                mock.headers.append(dict(self.headers))
                reply = mock.replies.pop(0) if mock.replies else (500, '{"error": "no more replies"}')
                if isinstance(reply, tuple):
                    self.send_response(reply[0])
                    self.send_header("Content-Type", "application/json")
                    self.end_headers()
                    self.wfile.write(reply[1].encode())
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for chunk in reply:
                    self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}/v1"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
