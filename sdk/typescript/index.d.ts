/** One event of a run, as `flash --json` prints it. */
export type FlashEvent =
  | { type: "turn"; turn: number }
  | { type: "text"; delta: string }
  | { type: "thinking"; delta: string }
  | { type: "tool_start"; description: string; command: string }
  | { type: "tool_end"; exit: number; duration_s: number; killed: boolean; output: string }
  | { type: "status"; line: string }
  | { type: "retry"; message: string }
  | { type: "info"; message: string }
  | { type: "context_edit"; before: number; after: number }
  | {
      type: "usage";
      model: string;
      context_tokens: number;
      window: number | null;
      compact_at: number | null;
      input_tokens: number;
      output_tokens: number;
      cost_usd: number | null;
      permissions: string;
      sandbox: string;
      subagents: number;
    }
  | ({ type: "result" } & ResultFields);

export type Status =
  | "done"
  | "error"
  | "context_full"
  | "stopped_max_turns"
  | "stopped_max_cost"
  | "stopped_refusal"
  | "interrupted";

interface ResultFields {
  status: Status;
  /** 0 done, 1 error, 2 stopped by a limit, 130 interrupted */
  exit_code: number;
  /** The model's final answer (or what went wrong). */
  summary: string;
  /** The session folder: pass it as `resume` to continue. */
  session: string;
  turns: number;
  input_tokens: number;
  cached_tokens: number;
  output_tokens: number;
  /** null when the service does not report a cost */
  cost_usd: number | null;
  duration_s: number;
  /** Files changed since the message was sent. */
  files_changed: { status: "A" | "M" | "D"; path: string }[];
  stderr: string;
}

export interface Result extends ResultFields {
  ok: boolean;
  /** Every event before the result, in order. */
  events: FlashEvent[];
}

export interface Options {
  /** The flash binary: default FLASH_BIN, then `flash` on PATH. */
  binary?: string;
  model?: string;
  provider?: "anthropic" | "openai-chat";
  apiBase?: string;
  /** The environment variable that holds the API key. */
  apiKeyEnv?: string;
  effort?: "low" | "medium" | "high" | "xhigh" | "max" | "none";
  /** Where bash runs. */
  workdir?: string;
  permissions?: "auto" | "ask" | "yolo";
  sandbox?: "off" | "workspace-write" | "read-only";
  /** false: no network inside the sandbox. */
  network?: boolean;
  maxTurns?: number;
  maxCost?: number;
  sessionDir?: string;
  /** A session folder or id to continue; the task (if any) is its next message. */
  resume?: string;
  /** Any other setting for the run, e.g. { backup_model: "x" }. */
  settings?: Record<string, unknown>;
  /** Replaces ~/.flash: its config.json holds MCP servers, hooks and defaults; new sessions are saved under it. */
  flashHome?: string;
  /** Added to the environment (API keys). */
  env?: Record<string, string>;
  /** Aborting it interrupts the run like Ctrl+C. */
  signal?: AbortSignal;
  /** run() only: sees each event as it arrives. */
  onEvent?: (event: FlashEvent) => void;
}

export class FlashError extends Error {
  exitCode: number | null;
  stderr: string;
}

export function stream(task: string | null, options?: Options): AsyncGenerator<FlashEvent, void, undefined>;
export function run(task: string | null, options?: Options): Promise<Result>;
