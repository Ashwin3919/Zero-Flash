// The SDK against the real flash binary (FLASH_BIN, or the repository's target/debug/flash) and a local mock
// model. Build flash first: `cargo build`.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { run, stream, FlashError } from "../index.js";
import { startMock, toolCall, answer, status } from "./mock-model.js";

const BIN = process.env.FLASH_BIN || join(dirname(fileURLToPath(import.meta.url)), "../../../target/debug/flash");

async function setup(replies, more = {}) {
  const root = mkdtempSync(join(tmpdir(), "flash-sdk-ts-"));
  const work = join(root, "work");
  mkdirSync(work);
  const mock = await startMock(replies);
  const options = { binary: BIN, provider: "openai-chat", apiBase: mock.base, apiKeyEnv: "FLASH_SDK_TEST_KEY", model: "mock",
    workdir: work, flashHome: join(root, "home"), env: { FLASH_SDK_TEST_KEY: "k" }, ...more };
  return { root, work, mock, options, done: () => { mock.close(); rmSync(root, { recursive: true, force: true }); } };
}

test("run returns the result and the files changed", async () => {
  const t = await setup([toolCall("echo made > made.txt"), answer("all done")]);
  try {
    const seen = [];
    const r = await run("make a file", { ...t.options, onEvent: (e) => seen.push(e.type) });
    assert.equal(r.ok, true);
    assert.deepEqual([r.status, r.exit_code, r.summary, r.turns], ["done", 0, "all done", 2]);
    assert.deepEqual([r.input_tokens, r.output_tokens, r.cost_usd], [220, 15, null]);
    assert.deepEqual(r.files_changed, [{ status: "A", path: "made.txt" }]);
    assert.equal(readFileSync(join(t.work, "made.txt"), "utf8").trim(), "made");
    assert.deepEqual(seen, r.events.map((e) => e.type));
    assert.ok(existsSync(r.session));
  } finally { t.done(); }
});

test("stream yields events in order, then the result", async () => {
  const t = await setup([toolCall("echo hi"), answer("ok")]);
  try {
    const events = [];
    for await (const e of stream("go", t.options)) events.push(e);
    const types = events.map((e) => e.type);
    assert.equal(types.at(-1), "result");
    assert.ok(types.indexOf("tool_start") < types.indexOf("tool_end"));
    assert.ok(types.indexOf("tool_end") < types.indexOf("text"));
    assert.equal(events[types.indexOf("tool_start")].command, "echo hi");
  } finally { t.done(); }
});

test("a failed run resolves with its status", async () => {
  const t = await setup([status(401, '{"error": {"message": "bad key", "type": "authentication_error"}}')]);
  try {
    const r = await run("hi", t.options);
    assert.deepEqual([r.status, r.exit_code, r.ok], ["error", 1, false]);
    assert.match(r.summary, /bad key/);
  } finally { t.done(); }
});

test("settings and limits reach the run; a session can be continued", async () => {
  const t = await setup([toolCall("true"), answer("first"), answer("second")]);
  try {
    const limited = await run("loop", { ...t.options, maxTurns: 1, settings: { backup_model: "spare" } });
    assert.equal(limited.status, "stopped_max_turns");
    const first = await run("hello", t.options);
    const again = await run("and again", { ...t.options, resume: first.session });
    assert.deepEqual([again.summary, again.session], ["second", first.session]);
    assert.match(JSON.stringify(t.mock.requests[2].messages), /hello/);
  } finally { t.done(); }
});

test("aborting interrupts the run and keeps the session", async () => {
  const t = await setup([toolCall("sleep 60"), answer("never")]);
  const sessionDir = join(t.root, "session");
  try {
    const ctl = new AbortController();
    const started = Date.now();
    let last;
    for await (const e of stream("wait", { ...t.options, sessionDir, signal: ctl.signal })) {
      last = e;
      if (e.type === "tool_start") ctl.abort();
    }
    assert.deepEqual([last.type, last.status, last.exit_code], ["result", "interrupted", 130], "flash ends with its result line");
    assert.ok(Date.now() - started < 15_000, "the sleeping command was stopped");
    const meta = JSON.parse(readFileSync(join(sessionDir, ".state/meta.json"), "utf8"));
    assert.equal(meta.status, "idle", "saved, ready to continue with resume");
    assert.match(readFileSync(join(sessionDir, "transcript.json"), "utf8"), /interrupted by the user/);
  } finally { t.done(); }
});

test("flash that cannot run rejects with FlashError", async () => {
  const t = await setup([]);
  try {
    await assert.rejects(run("x", { ...t.options, settings: { hooks: {} } }), (e) => e instanceof FlashError && /FLASH_HOME\/config.json/.test(e.message));
    await assert.rejects(run("x", { binary: join(t.work, "no-such-flash") }), FlashError);
  } finally { t.done(); }
});
