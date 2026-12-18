// Run flash, the coding agent, from Node: no terminal, no chat, just a task in and a result out.
//
// The SDK starts the `flash` binary with `--json` and reads its events. The binary stays in charge of the loop, the
// bash tool, permissions, the sandbox, MCP servers and helpers (the model reaches the last two by running the binary
// again), so a run here is exactly a `flash -p` run.
//
// Two ways in: `run`/`stream` below (flash's own events and result), or the `Flash` class (flash.js), which has
// the same shape as the Codex SDK so code written for Codex moves over by changing the import.
//
//   import { run, stream } from "flash-agent-sdk";
//   const result = await run("fix the failing test", { workdir: "/repo", permissions: "yolo" });
//   for await (const event of stream("explain main.rs", { workdir: "/repo" })) { ... }

import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { FlashError, findBinary } from "./common.js";

export { FlashError };
export { Flash, Thread } from "./flash.js";

function argv(task, o) {
  const args = ["--json"];
  const flags = [["--model", o.model], ["--provider", o.provider], ["--api-base", o.apiBase], ["--api-key-env", o.apiKeyEnv],
    ["--effort", o.effort], ["--workdir", o.workdir], ["--permissions", o.permissions], ["--sandbox", o.sandbox],
    ["--max-turns", o.maxTurns], ["--max-cost", o.maxCost], ["--session-dir", o.sessionDir], ["--resume", o.resume]];
  for (const [flag, value] of flags) if (value !== undefined && value !== null) args.push(flag, String(value));
  if (o.network === false) args.push("--no-network");
  for (const [key, value] of Object.entries(o.settings || {})) args.push("--set", `${key}=${JSON.stringify(value)}`);
  if (task !== null && task !== undefined) args.push("-p", "-"); // the task goes in on stdin: any length, any first character
  return args;
}

/**
 * Run `task` and yield flash's events in order; the last one has type "result".
 * Stopping early (`break`, or `options.signal` aborting) interrupts the run the way Ctrl+C does: the session is
 * saved and can be continued with `resume`.
 */
export async function* stream(task, options = {}) {
  const bin = findBinary(options.binary);
  const env = { ...process.env, ...(options.env || {}) };
  if (options.flashHome !== undefined) env.FLASH_HOME = String(options.flashHome);
  const child = spawn(bin, argv(task, options), { env, stdio: ["pipe", "pipe", "pipe"] });
  let stderr = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (d) => { stderr += d; });
  const exited = new Promise((resolve) => {
    child.on("error", (e) => resolve({ code: null, error: e }));
    child.on("close", (code) => resolve({ code, error: null }));
  });
  const stop = () => { if (child.exitCode === null && child.signalCode === null) child.kill("SIGINT"); };
  options.signal?.addEventListener("abort", stop, { once: true });
  child.stdin.on("error", () => {});
  child.stdin.end(task ?? "");

  let gotResult = false;
  const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
  try {
    for await (const line of lines) {
      if (!line.trim()) continue;
      const event = JSON.parse(line);
      if (event.type === "result") {
        gotResult = true;
        event.stderr = stderr;
      }
      yield event;
    }
    const { code, error } = await exited;
    if (error) throw new FlashError(`could not start ${bin}: ${error.message}`);
    if (!gotResult) throw new FlashError(stderr.trim() || `flash exited with code ${code} and no result`, code, stderr.trim());
  } finally {
    options.signal?.removeEventListener("abort", stop);
    if (child.exitCode === null && child.signalCode === null) {
      stop();
      const timer = setTimeout(() => child.kill("SIGKILL"), 10_000);
      await exited;
      clearTimeout(timer);
    }
  }
}

/**
 * Run `task` to the end and resolve with its result. `options.onEvent` sees each event as it arrives.
 * A run that fails (a rejected key, a limit reached) resolves with that status; FlashError means flash could not run.
 */
export async function run(task, options = {}) {
  const events = [];
  for await (const event of stream(task, options)) {
    if (event.type === "result") {
      const { type, ...result } = event;
      return { ...result, ok: result.status === "done", events };
    }
    events.push(event);
    options.onEvent?.(event);
  }
  throw new FlashError("flash ended without a result");
}
