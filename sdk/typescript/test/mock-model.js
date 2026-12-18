// A local OpenAI-compatible server for the tests: answers each POST to /v1/chat/completions with the next
// scripted streamed reply, and keeps the request bodies.
import { createServer } from "node:http";

export const toolCall = (command) => [
  { model: "mock", choices: [{ delta: { tool_calls: [{ index: 0, id: "call_1", type: "function",
    function: { name: "bash", arguments: JSON.stringify({ command, description: "run it" }) } }] } }] },
  { choices: [{ delta: {}, finish_reason: "tool_calls" }], usage: { prompt_tokens: 100, completion_tokens: 10 } },
];
export const answer = (text) => [
  { model: "mock", choices: [{ delta: { content: text } }] },
  { choices: [{ delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 120, completion_tokens: 5 } },
];
export const status = (code, body) => ({ code, body });

export async function startMock(replies) {
  const requests = [];
  const headers = [];
  const server = createServer((req, res) => {
    let body = "";
    req.on("data", (d) => { body += d; });
    req.on("end", () => {
      requests.push(JSON.parse(body || "null"));
      headers.push(req.headers);
      const reply = replies.shift() ?? status(500, '{"error": "no more replies"}');
      if (!Array.isArray(reply)) {
        res.writeHead(reply.code, { "Content-Type": "application/json" });
        return res.end(reply.body);
      }
      res.writeHead(200, { "Content-Type": "text/event-stream" });
      for (const chunk of reply) res.write(`data: ${JSON.stringify(chunk)}\n\n`);
      res.end("data: [DONE]\n\n");
    });
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { base: `http://127.0.0.1:${server.address().port}/v1`, requests, headers, close: () => server.close() };
}
