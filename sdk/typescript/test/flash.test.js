// The Codex-shaped API (Flash, Thread) against the real flash binary and a local mock model. The cases follow the
// Codex SDK's own tests, so code written for Codex behaves the same here. Build flash first: `cargo build`.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync, chmodSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { Flash, FlashError } from "../index.js";
import { startMock, toolCall, answer, status } from "./mock-model.js";

const BIN = process.env.FLASH_BIN || join(dirname(fileURLToPath(import.meta.url)), "../../../target/debug/flash");

async function setup(replies, more = {}) {
  const root = mkdtempSync(join(tmpdir(), "flash-codex-ts-"));
  const work = join(root, "work");
  mkdirSync(work);
  const mock = await startMock(replies);
  // a stand-in binary that notes its arguments, then runs the real flash
  const spy = join(root, "flash-spy");
  writeFileSync(spy, `#!/bin/sh\nprintf '%s\\n' "--run--" "$@" >> "${join(root, "args.log")}"\nexec "${BIN}" "$@"\n`);
  chmodSync(spy, 0o755);
  const options = { flashPathOverride: spy, baseUrl: mock.base, apiKey: "secret-key", provider: "openai-chat",
    flashHome: join(root, "home"), ...more };
  const runs = () => readFileSync(join(root, "args.log"), "utf8").split("--run--\n").slice(1).map((r) => r.trimEnd().split("\n"));
  return { root, work, mock, flash: new Flash(options), thread: { model: "mock", workingDirectory: work }, runs,
    done: () => { mock.close(); rmSync(root, { recursive: true, force: true }); } };
}

const userText = (req) => req.messages.filter((m) => m.role === "user")
  .map((m) => (typeof m.content === "string" ? m.content : JSON.stringify(m.content))).join("\n");
const pair = (args, flag, value) => args.some((a, i) => a === flag && args[i + 1] === value);

test("returns thread events", async () => {
  const t = await setup([answer("Hi!")]);
  try {
    const thread = t.flash.startThread(t.thread);
    assert.equal(thread.id, null);
    const result = await thread.run("Hello, world!");
    assert.deepEqual(result.items, [{ id: result.items[0].id, type: "agent_message", text: "Hi!" }]);
    assert.equal(typeof result.items[0].id, "string");
    assert.equal(result.finalResponse, "Hi!");
    assert.deepEqual(result.usage, { cache_write_input_tokens: 0, cached_input_tokens: 0, input_tokens: 120, output_tokens: 5,
      reasoning_output_tokens: 0 });
    assert.equal(typeof thread.id, "string");
    assert.equal(result.flash.status, "done");
  } finally { t.done(); }
});

test("runStreamed yields Codex's events in Codex's order", async () => {
  const t = await setup([toolCall("echo hi; echo made > made.txt"), answer("all done")]);
  try {
    const thread = t.flash.startThread(t.thread);
    const { events } = await thread.runStreamed("make a file");
    const seen = [];
    for await (const e of events) seen.push(e);
    assert.deepEqual(seen.map((e) => e.type === "item.completed" || e.type === "item.started" ? `${e.type}:${e.item.type}` : e.type), [
      "thread.started", "turn.started", "item.started:command_execution", "item.completed:command_execution",
      "item.completed:agent_message", "item.completed:file_change", "turn.completed"]);
    assert.equal(seen[0].thread_id, thread.id);
    const command = seen[3].item;
    assert.deepEqual([command.command, command.aggregated_output, command.exit_code, command.status],
      ["echo hi; echo made > made.txt", "hi", 0, "completed"]);
    assert.equal(seen[2].item.id, command.id);
    assert.deepEqual(seen[5].item.changes, [{ path: "made.txt", kind: "add" }]);
    assert.deepEqual([seen[6].usage.input_tokens, seen[6].usage.output_tokens], [220, 15]);
    assert.deepEqual(seen[6].flash.files_changed, [{ status: "A", path: "made.txt" }]);
    assert.equal(readFileSync(join(t.work, "made.txt"), "utf8").trim(), "made", "ran in workingDirectory");
  } finally { t.done(); }
});

test("sends previous items when run is called twice; usage is per turn", async () => {
  const t = await setup([answer("First response"), answer("Second response")]);
  try {
    const thread = t.flash.startThread(t.thread);
    await thread.run("first input");
    const second = await thread.run("second input");
    assert.equal(second.finalResponse, "Second response");
    assert.match(JSON.stringify(t.mock.requests[1].messages), /first input[\s\S]*First response[\s\S]*second input/);
    assert.deepEqual([second.usage.input_tokens, second.usage.output_tokens], [120, 5]);
    const [first, again] = t.runs();
    assert.ok(first.includes("--session-dir") && again.includes("--resume"), "one session, continued");
  } finally { t.done(); }
});

test("resumes a thread by id, or by its session folder", async () => {
  const t = await setup([answer("First response"), answer("Second response"), answer("Third response")]);
  try {
    const original = t.flash.startThread(t.thread);
    const first = await original.run("first input");
    const resumed = t.flash.resumeThread(original.id, t.thread);
    assert.equal(resumed.id, original.id);
    const second = await resumed.run("second input");
    assert.equal(second.finalResponse, "Second response");
    assert.match(JSON.stringify(t.mock.requests[1].messages), /first input[\s\S]*First response/);
    assert.deepEqual([second.usage.input_tokens, second.usage.output_tokens], [120, 5], "only this turn, though the session had more");
    const byFolder = await t.flash.resumeThread(first.flash.session, t.thread).run("third input");
    assert.equal(byFolder.finalResponse, "Third response");
    assert.match(JSON.stringify(t.mock.requests[2].messages), /second input/);
  } finally { t.done(); }
});

test("passes thread options and config to flash; the thread's own options win", async () => {
  const t = await setup([answer("a"), answer("b"), answer("c")], {
    config: { model_reasoning_effort: "high", backup_model: "spare" }, configOverrides: ['chore_model="cheap"'] });
  try {
    await t.flash.startThread({ ...t.thread, sandboxMode: "workspace-write", approvalPolicy: "never",
      modelReasoningEffort: "minimal", maxTurns: 5, maxCost: 1.5, skipGitRepoCheck: true }).run("go");
    await t.flash.startThread({ ...t.thread, sandboxMode: "read-only", networkAccessEnabled: true, approvalPolicy: "untrusted" }).run("go");
    await t.flash.startThread({ ...t.thread, sandboxMode: "danger-full-access", approvalPolicy: "on-request" }).run("go");
    const [one, two, three] = t.runs();
    for (const [flag, value] of [["--sandbox", "workspace-write"], ["--permissions", "yolo"], ["--max-turns", "5"], ["--max-cost", "1.5"],
      ["--model", "mock"], ["--provider", "openai-chat"], ["--api-base", t.mock.base], ["--set", 'backup_model="spare"'],
      ["--set", 'chore_model="cheap"']]) {
      assert.ok(pair(one, flag, value), `${flag} ${value}`);
    }
    assert.ok(one.includes("--no-network"), "a sandbox is offline unless networkAccessEnabled");
    assert.ok(one.indexOf("high") < one.lastIndexOf("low") && pair(one, "--effort", "low"), "minimal → low, after config's effort");
    assert.ok(pair(two, "--sandbox", "read-only") && pair(two, "--permissions", "ask") && !two.includes("--no-network"));
    assert.ok(pair(three, "--sandbox", "off") && pair(three, "--permissions", "auto") && !three.includes("--no-network"));
    assert.equal(readdirSync(join(t.root, "home/sessions")).length, 3, "sessions are saved under flashHome");
  } finally { t.done(); }
});

test("apiKey reaches the model; env replaces the inherited environment", async () => {
  process.env.FLASH_SDK_INHERITED = "leaked";
  const t = await setup([toolCall('echo "[$PROBE][$FLASH_SDK_INHERITED]"'), answer("ok")], {
    env: { PATH: process.env.PATH, PROBE: "given" } });
  try {
    const result = await t.flash.startThread(t.thread).run("show");
    assert.equal(t.mock.headers[0].authorization, "Bearer secret-key");
    assert.equal(result.items.find((i) => i.type === "command_execution").aggregated_output, "[given][]");
  } finally { delete process.env.FLASH_SDK_INHERITED; t.done(); }
});

test("outputSchema: the answer is JSON of that shape, asked once more when it is not", async () => {
  const schema = { type: "object", properties: { answer: { type: "string" } }, required: ["answer"], additionalProperties: false };
  const t = await setup([answer("Sure, here it is."), answer('```json\n{"answer": "42"}\n```'), answer("still words"), answer("[1]")]);
  try {
    const thread = t.flash.startThread(t.thread);
    const turn = await thread.run("structured", { outputSchema: schema });
    assert.deepEqual(JSON.parse(turn.finalResponse), { answer: "42" });
    assert.match(userText(t.mock.requests[0]), /"required":\["answer"\]/);
    assert.match(userText(t.mock.requests[1]), /not a JSON value of that shape/);
    await assert.rejects(thread.run("again", { outputSchema: schema }), /not JSON of the requested shape/);
  } finally { t.done(); }
});

test("combines text input segments; images are refused before anything runs", async () => {
  const t = await setup([answer("ok")]);
  try {
    const thread = t.flash.startThread(t.thread);
    await thread.run([{ type: "text", text: "Describe file changes" }, { type: "text", text: "Focus on impacted tests" }]);
    assert.match(userText(t.mock.requests[0]), /Describe file changes\n\nFocus on impacted tests/);
    await assert.rejects(thread.run([{ type: "text", text: "look" }, { type: "local_image", path: "ui.png" }]), FlashError);
    assert.equal(t.mock.requests.length, 1);
  } finally { t.done(); }
});

test("turn failures reject with the reason; runStreamed reports turn.failed", async () => {
  const bad = () => status(401, '{"error": {"message": "bad key", "type": "authentication_error"}}');
  const t = await setup([bad(), bad()]);
  try {
    await assert.rejects(t.flash.startThread(t.thread).run("fail"), /bad key/);
    const { events } = await t.flash.startThread(t.thread).runStreamed("fail");
    const seen = [];
    for await (const e of events) seen.push(e);
    assert.deepEqual([seen.at(-1).type, seen.at(-1).flash.status], ["turn.failed", "error"]);
    assert.match(seen.at(-1).error.message, /bad key/);
  } finally { t.done(); }
});

test("aborts: before the start, during a run, during streaming; the thread goes on afterwards", async () => {
  const t = await setup([toolCall("sleep 60"), toolCall("sleep 60"), answer("back again")]);
  try {
    const thread = t.flash.startThread(t.thread);
    const early = new AbortController();
    early.abort("Test abort");
    await assert.rejects(thread.run("Hello", { signal: early.signal }), { name: "AbortError" });
    const { events: never } = await thread.runStreamed("Hello", { signal: early.signal });
    await assert.rejects((async () => { for await (const e of never) void e; })(), { name: "AbortError" });
    assert.equal(t.mock.requests.length, 0, "nothing ran");

    const during = new AbortController();
    const started = Date.now();
    const running = thread.run("wait", { signal: during.signal });
    setTimeout(() => during.abort("Aborted during execution"), 1000);
    await assert.rejects(running, { name: "AbortError" });
    assert.ok(Date.now() - started < 15_000, "the sleeping command was stopped");

    const streaming = new AbortController();
    const { events } = await thread.runStreamed("wait again", { signal: streaming.signal });
    await assert.rejects((async () => {
      for await (const e of events) if (e.type === "item.started") streaming.abort("Aborted during iteration");
    })(), { name: "AbortError" });

    const meta = JSON.parse(readFileSync(join(t.root, "home/sessions", thread.id, ".state/meta.json"), "utf8"));
    assert.equal(meta.status, "idle", "kept, ready to continue");
    assert.equal((await thread.run("are you there?")).finalResponse, "back again");
  } finally { t.done(); }
});

test("Codex's README examples run with only the import and the class name changed", async () => {
  const t = await setup([answer("Diagnosis"), answer("Fixed"), answer("streamed"), answer('{"summary": "fine", "status": "ok"}'), answer("resumed")]);
  writeFileSync(join(t.root, "config.json"), JSON.stringify({ provider: "openai-chat", api_base: t.mock.base, api_key_env: "MOCK_KEY", model: "mock" }));
  const saved = { cwd: process.cwd(), FLASH_HOME: process.env.FLASH_HOME, FLASH_BIN: process.env.FLASH_BIN };
  Object.assign(process.env, { FLASH_HOME: t.root, FLASH_BIN: BIN, MOCK_KEY: "k" });
  process.chdir(t.work);
  try {
    const log = [];
    const console = { log: (...a) => log.push(a) };
    // ---- from the Codex SDK README; only the next line differs (was: `const codex = new Codex();`) ----
    const codex = new Flash();
    const thread = codex.startThread();
    const turn = await thread.run("Diagnose the test failure and propose a fix");

    console.log(turn.finalResponse);
    console.log(turn.items);

    const nextTurn = await thread.run("Implement the fix");

    const { events } = await thread.runStreamed("Diagnose the test failure and propose a fix");

    for await (const event of events) {
      switch (event.type) {
        case "item.completed":
          console.log("item", event.item);
          break;
        case "turn.completed":
          console.log("usage", event.usage);
          break;
      }
    }

    const schema = {
      type: "object",
      properties: {
        summary: { type: "string" },
        status: { type: "string", enum: ["ok", "action_required"] },
      },
      required: ["summary", "status"],
      additionalProperties: false,
    };

    const structured = await thread.run("Summarize repository status", { outputSchema: schema });
    console.log(structured.finalResponse);

    const savedThreadId = thread.id;
    const resumed = codex.resumeThread(savedThreadId);
    await resumed.run("Implement the fix");
    // ---- end of the README code ----

    assert.deepEqual([turn.finalResponse, nextTurn.finalResponse], ["Diagnosis", "Fixed"]);
    assert.ok(log.some((l) => l[0] === "usage" && l[1].output_tokens === 5));
    assert.deepEqual(JSON.parse(structured.finalResponse), { summary: "fine", status: "ok" });
    assert.match(JSON.stringify(t.mock.requests[4].messages), /Diagnose[\s\S]*Summarize repository status[\s\S]*Implement the fix/);
  } finally {
    process.chdir(saved.cwd);
    for (const k of ["FLASH_HOME", "FLASH_BIN"]) if (saved[k] === undefined) delete process.env[k]; else process.env[k] = saved[k];
    delete process.env.MOCK_KEY;
    t.done();
  }
});
