// The Codex-shaped way in: `new Flash().startThread().run(...)`, with the classes, options, events and results of
// the Codex SDK (@openai/codex-sdk), so code written for it moves over by changing the import.
//
//   import { Flash } from "flash-agent-sdk";
//   const thread = new Flash().startThread({ workingDirectory: "/repo", sandboxMode: "workspace-write" });
//   const turn = await thread.run("fix the failing test");
//   console.log(turn.finalResponse, turn.items, turn.usage, turn.flash.cost_usd);
//
// Everything here is translation: each turn is one `flash --json` run (the first makes the session, later ones
// resume it), and flash's events are reshaped into Codex's. flash itself is unchanged.

import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, isAbsolute } from "node:path";
import { randomBytes } from "node:crypto";
import { FlashError, findBinary } from "./common.js";

const KEY_ENV = "FLASH_SDK_API_KEY"; // where an apiKey given in code reaches flash
const SANDBOX = { "read-only": "read-only", "workspace-write": "workspace-write", "danger-full-access": "off" };
const EFFORT = { minimal: "low", low: "low", medium: "medium", high: "high", xhigh: "xhigh", max: "max", ultra: "max",
  persistent: "max", none: "none" };
const PERMISSIONS = { never: "yolo", "on-request": "auto", "on-failure": "auto", untrusted: "ask" };
const CHANGE = { A: "add", M: "update", D: "delete" };

/** The entry point, like Codex: start a thread, or resume one by its id. */
export class Flash {
  constructor(options = {}) {
    this._options = options;
  }

  /** Starts a new conversation with the agent. */
  startThread(options = {}) {
    return new Thread(this._options, options, null);
  }

  /** Resumes a conversation by its id (a flash session id, as `thread.id` gave it, or a session folder). */
  resumeThread(id, options = {}) {
    return new Thread(this._options, options, id);
  }
}

/** A conversation: each `run` is one turn, continuing from the last. */
export class Thread {
  constructor(flashOptions, threadOptions, id) {
    this._o = flashOptions;
    this._t = threadOptions;
    this._id = id;
    this._dir = null; // the session folder, once known
    this._totals = null; // the session's token and cost counters after the last turn: per-turn usage is the change
  }

  /** The thread's id: set when the first turn starts. Keep it to resume the thread later. */
  get id() {
    return this._id;
  }

  /** Runs a turn and streams its events as they come. */
  async runStreamed(input, turnOptions = {}) {
    return { events: this._turn(input, turnOptions) };
  }

  /** Runs a turn to its end. Rejects with the reason when the turn fails. */
  async run(input, turnOptions = {}) {
    const items = [];
    let finalResponse = "";
    let usage = null;
    let flash = null;
    for await (const event of this._turn(input, turnOptions)) {
      if (event.type === "turn.started") {
        finalResponse = "";
      } else if (event.type === "item.completed") {
        if (event.item.type === "agent_message") finalResponse = event.item.text;
        items.push(event.item);
      } else if (event.type === "turn.completed") {
        usage = event.usage;
        flash = event.flash;
      } else if (event.type === "turn.failed") {
        throw Object.assign(new Error(event.error.message), { flash: event.flash });
      }
    }
    return { items, finalResponse, usage, flash };
  }

  async *_turn(input, turnOptions) {
    const prompt = promptOf(input);
    const signal = turnOptions.signal;
    if (signal?.aborted) throw abortError(signal);
    const env = this._env();
    const home = env.FLASH_HOME || join(env.HOME || homedir(), ".flash");
    if (this._id === null) {
      this._id = newSessionId();
      this._dir = join(home, "sessions", this._id);
      this._totals = { input: 0, cached: 0, output: 0, cost: 0 };
    } else if (this._totals === null) {
      this._dir = [this._id, join(home, "sessions", this._id)].find((d) => isAbsolute(d) && existsSync(d)) ?? null;
      this._totals = readTotals(this._dir);
    }
    yield { type: "thread.started", thread_id: this._id };
    yield { type: "turn.started" };

    const schema = turnOptions.outputSchema;
    const items = new Translator(schema);
    const started = Date.now();
    let message = schema === undefined ? prompt : prompt + schemaNote(schema);
    let result;
    const changed = new Map();
    for (let attempt = 0; ; attempt++) {
      result = yield* this._exec(message, items, env, signal);
      for (const f of result.files_changed || []) if (!changed.has(f.path)) changed.set(f.path, f.status);
      if (schema === undefined || result.status !== "done" || items.answerFits || attempt === 1) break;
      message = "Your last reply was not a JSON value of that shape. Reply again with only the JSON value: no other words, no code fences.";
    }
    if (changed.size) {
      const changes = [...changed].map(([path, status]) => ({ path, kind: CHANGE[status] ?? "update" }));
      yield { type: "item.completed", item: { id: items.nextId(), type: "file_change", changes, status: "completed" } };
    }

    const before = this._totals;
    const now = { input: result.input_tokens, cached: result.cached_tokens, output: result.output_tokens, cost: result.cost_usd };
    this._totals = now;
    const flash = {
      status: result.status,
      session: result.session,
      files_changed: [...changed].map(([path, status]) => ({ status, path })),
      cost_usd: now.cost === null || before.cost === null ? null : round(now.cost - before.cost),
      total_cost_usd: now.cost,
      duration_s: Math.round((Date.now() - started) / 100) / 10,
    };
    if (result.status === "done" && (schema === undefined || items.answerFits)) {
      const usage = { input_tokens: now.input - before.input, cached_input_tokens: now.cached - before.cached,
        cache_write_input_tokens: 0, output_tokens: now.output - before.output, reasoning_output_tokens: 0 };
      yield { type: "turn.completed", usage, flash };
    } else {
      const why = result.status === "done" ? "the answer was not JSON of the requested shape"
        : result.status === "error" ? result.summary || "flash reported an error"
        : `${result.status.replaceAll("_", " ")}${result.summary ? `: ${result.summary}` : ""}`;
      yield { type: "turn.failed", error: { message: why }, flash };
    }
  }

  // One `flash --json` run: yields Codex events for what happened and returns flash's result.
  async *_exec(message, items, env, signal) {
    if (signal?.aborted) throw abortError(signal);
    const args = this._args();
    if (this._dir && existsSync(this._dir)) args.push("--resume", this._dir);
    else if (this._dir) args.push("--session-dir", this._dir);
    else args.push("--resume", this._id);
    args.push("-p", "-");

    const bin = findBinary(this._o.flashPathOverride, env);
    const child = spawn(bin, args, { env, stdio: ["pipe", "pipe", "pipe"] });
    let stderr = "";
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (d) => { stderr += d; });
    const exited = new Promise((resolve) => {
      child.on("error", (e) => resolve({ code: null, error: e }));
      child.on("close", (code) => resolve({ code, error: null }));
    });
    const running = () => child.exitCode === null && child.signalCode === null;
    let aborted = false;
    const stop = () => { aborted = true; if (running()) child.kill("SIGINT"); }; // like Ctrl+C: the session is kept
    signal?.addEventListener("abort", stop, { once: true });
    child.stdin.on("error", () => {});
    child.stdin.end(message);

    let result = null;
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    try {
      for await (const line of lines) {
        if (aborted || !line.trim()) continue;
        const event = JSON.parse(line);
        if (event.type === "result") {
          result = event;
          if (this._dir === null) this._dir = event.session;
        }
        for (const out of items.feed(event)) yield out;
      }
      const { code, error } = await exited;
      if (aborted) throw abortError(signal);
      if (error) throw new FlashError(`could not start ${bin}: ${error.message}`);
      if (!result) throw new FlashError(stderr.trim() || `flash exited with code ${code} and no result`, code, stderr.trim());
      return result;
    } finally {
      signal?.removeEventListener("abort", stop);
      if (running()) {
        child.kill("SIGINT");
        const timer = setTimeout(() => child.kill("SIGKILL"), 10_000);
        await exited;
        clearTimeout(timer);
      }
    }
  }

  // flash's flags for the options: Codex config first, so the thread's own options win over it.
  _args() {
    const o = this._o;
    const t = this._t;
    const args = ["--json"];
    const config = o.config || {};
    for (const [key, value] of Object.entries(config)) {
      if (key === "model_reasoning_effort") args.push("--effort", EFFORT[value] ?? String(value));
      else if (key === "model") args.push("--model", String(value));
      else args.push("--set", `${key}=${JSON.stringify(value)}`);
    }
    for (const raw of o.configOverrides || []) args.push("--set", raw);
    if (o.baseUrl) args.push("--api-base", o.baseUrl);
    if (o.provider ?? t.provider) args.push("--provider", t.provider ?? o.provider);
    if (o.apiKey) args.push("--api-key-env", KEY_ENV);
    else if (o.apiKeyEnv) args.push("--api-key-env", o.apiKeyEnv);
    if (t.model) args.push("--model", t.model);
    if (t.workingDirectory) args.push("--workdir", t.workingDirectory);
    if (t.modelReasoningEffort) args.push("--effort", EFFORT[t.modelReasoningEffort] ?? t.modelReasoningEffort);
    if (t.sandboxMode) args.push("--sandbox", SANDBOX[t.sandboxMode] ?? t.sandboxMode);
    // Codex keeps a sandboxed command off the network unless asked; so does this, unless config says otherwise
    const sandboxed = t.sandboxMode === "read-only" || t.sandboxMode === "workspace-write";
    if (t.networkAccessEnabled === false || (sandboxed && t.networkAccessEnabled !== true && !("sandbox_network" in config))) {
      args.push("--no-network");
    }
    if (t.approvalPolicy) args.push("--permissions", PERMISSIONS[t.approvalPolicy] ?? t.approvalPolicy);
    if (t.maxTurns !== undefined) args.push("--max-turns", String(t.maxTurns));
    if (t.maxCost !== undefined) args.push("--max-cost", String(t.maxCost));
    return args;
  }

  // Like Codex: `env` given replaces the inherited environment.
  _env() {
    const env = this._o.env ? { ...this._o.env } : { ...process.env };
    if (this._o.apiKey) env[KEY_ENV] = this._o.apiKey;
    if (this._o.flashHome !== undefined) env.FLASH_HOME = String(this._o.flashHome);
    if (!env.FLASH_HOME && !env.HOME) env.FLASH_HOME = join(homedir(), ".flash"); // flash and the SDK agree on it
    return env;
  }
}

// flash's events → Codex's items. Text and thinking collect until the next step, command or the end.
class Translator {
  constructor(schema) {
    this.schema = schema;
    this.n = 0;
    this.text = "";
    this.thinking = "";
    this.command = null;
    this.answerFits = false;
  }

  nextId() {
    return `item_${this.n++}`;
  }

  feed(e) {
    switch (e.type) {
      case "text": this.text += e.delta; return [];
      case "thinking": this.thinking += e.delta; return [];
      case "turn": return this.flush(false);
      case "tool_start": {
        const out = this.flush(false);
        this.command = { id: this.nextId(), type: "command_execution", command: e.command, aggregated_output: "", status: "in_progress" };
        return [...out, { type: "item.started", item: { ...this.command } }];
      }
      case "tool_end": {
        if (!this.command) return [];
        // flash ends the output with "[exit 0, 0.1s]" for the model; Codex's item holds just the output
        const output = e.output.replace(/\n?\[(exit -?\d+, [\d.]+s|killed after \d+s timeout)\]$/, "");
        const item = { ...this.command, aggregated_output: output, exit_code: e.exit,
          status: e.exit === 0 && !e.killed ? "completed" : "failed" };
        this.command = null;
        return [{ type: "item.completed", item }];
      }
      case "retry": return [{ type: "item.completed", item: { id: this.nextId(), type: "error", message: e.message, severity: "warning" } }];
      case "result": return this.flush(e.status === "done");
      default: return [];
    }
  }

  flush(last) {
    const out = [];
    if (this.thinking.trim()) out.push({ type: "item.completed", item: { id: this.nextId(), type: "reasoning", text: this.thinking.trim() } });
    let text = this.text.trim();
    if (last && this.schema !== undefined) {
      const json = fitsSchema(text, this.schema);
      this.answerFits = json !== null;
      if (json !== null) text = json;
    }
    if (text) out.push({ type: "item.completed", item: { id: this.nextId(), type: "agent_message", text } });
    this.text = "";
    this.thinking = "";
    return out;
  }
}

function promptOf(input) {
  if (typeof input === "string") return input;
  const parts = [];
  for (const item of input) {
    if (item.type === "text") parts.push(item.text);
    else if (item.type === "local_image") throw new FlashError("flash cannot take images in a run from code yet; describe the image in text instead");
  }
  return parts.join("\n\n");
}

function schemaNote(schema) {
  return `\n\nWhen you are done, reply with only a JSON value of this shape (JSON Schema), with no other words and no code fences:\n${JSON.stringify(schema)}`;
}

// The answer as JSON text when it is a JSON value of the schema's top-level shape (a fence around it is fine).
function fitsSchema(text, schema) {
  const bare = text.replace(/^```[a-zA-Z]*\s*\n?/, "").replace(/\n?```\s*$/, "").trim();
  let value;
  try {
    value = JSON.parse(bare);
  } catch {
    return null;
  }
  const kind = Array.isArray(value) ? "array" : value === null ? "null" : typeof value === "number" ? "number" : typeof value;
  const want = schema && typeof schema === "object" ? schema.type : undefined;
  if (want && ![].concat(want).some((w) => w === kind || (w === "integer" && Number.isInteger(value)))) return null;
  if (kind === "object" && Array.isArray(schema?.required) && !schema.required.every((k) => k in value)) return null;
  return bare;
}

function readTotals(dir) {
  try {
    const m = JSON.parse(readFileSync(join(dir, ".state", "meta.json"), "utf8"));
    return { input: m.input_tokens || 0, cached: m.cached_tokens || 0, output: m.output_tokens || 0, cost: m.cost_usd ?? 0 };
  } catch {
    return { input: 0, cached: 0, output: 0, cost: 0 };
  }
}

function newSessionId() {
  const d = new Date();
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}-${randomBytes(3).toString("hex")}`;
}

function round(x) {
  return Math.round(x * 1e6) / 1e6;
}

function abortError(signal) {
  return Object.assign(new Error("The operation was aborted", { cause: signal?.reason }), { name: "AbortError", code: "ABORT_ERR" });
}
