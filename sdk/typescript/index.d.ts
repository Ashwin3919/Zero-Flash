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

// ---- The Codex-shaped way in: the classes, options, events and results of the Codex SDK -------------------------

/** Options for the whole client (Codex's CodexOptions, plus flash's own). */
export interface FlashOptions {
  /** The flash binary: default FLASH_BIN, then `flash` on PATH. */
  flashPathOverride?: string;
  /** The API base URL (flash's --api-base). */
  baseUrl?: string;
  /** The API key, given to flash through the environment. */
  apiKey?: string;
  /** Settings for every run: model_reasoning_effort and model are understood; any other key is a flash setting. */
  config?: Record<string, unknown>;
  /** Raw KEY=VALUE settings (flash's --set), after `config`. */
  configOverrides?: string[];
  /** When given, the whole environment for flash (nothing is inherited), as in Codex. */
  env?: Record<string, string>;
  /** flash's own: replaces ~/.flash (settings, MCP servers, sessions). One per job keeps jobs apart. */
  flashHome?: string;
  /** flash's own: anthropic | openai-chat. */
  provider?: "anthropic" | "openai-chat";
  /** flash's own: the environment variable that holds the API key. */
  apiKeyEnv?: string;
}

export type SandboxMode = "read-only" | "workspace-write" | "danger-full-access";
export type ApprovalMode = "never" | "on-request" | "on-failure" | "untrusted";
export type ModelReasoningEffort = "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "persistent";

/** Options for a thread (Codex's ThreadOptions, plus flash's own). */
export interface ThreadOptions {
  model?: string;
  sandboxMode?: SandboxMode;
  workingDirectory?: string;
  modelReasoningEffort?: ModelReasoningEffort;
  /** Inside a sandbox the network is off unless this is true, as in Codex. */
  networkAccessEnabled?: boolean;
  /** "never": run commands without asking (inside the sandbox when one is set). Otherwise risky commands are refused. */
  approvalPolicy?: ApprovalMode;
  /** flash's own: stop a turn after this many model steps. */
  maxTurns?: number;
  /** flash's own: stop once the session costs more than this many US dollars. */
  maxCost?: number;
  /** flash's own: anthropic | openai-chat. */
  provider?: "anthropic" | "openai-chat";
  /** Accepted for Codex code; flash does not need git, has no web search and no extra writable folders. */
  skipGitRepoCheck?: boolean;
  webSearchMode?: string;
  webSearchEnabled?: boolean;
  additionalDirectories?: string[];
  threadSource?: string;
}

export interface TurnOptions {
  /** A JSON Schema: the final answer is a JSON value of that shape (flash asks once more when it is not). */
  outputSchema?: unknown;
  /** Aborting stops the turn like Ctrl+C (the session is kept) and rejects with an AbortError. */
  signal?: AbortSignal;
}

export type UserInput = { type: "text"; text: string } | { type: "local_image"; path: string };
export type Input = string | UserInput[];

export type AgentMessageItem = { id: string; type: "agent_message"; text: string };
export type ReasoningItem = { id: string; type: "reasoning"; text: string };
export type CommandExecutionItem = {
  id: string;
  type: "command_execution";
  command: string;
  aggregated_output: string;
  exit_code?: number;
  status: "in_progress" | "completed" | "failed";
};
export type FileChangeItem = {
  id: string;
  type: "file_change";
  changes: { path: string; kind: "add" | "delete" | "update" }[];
  status: "completed" | "failed";
};
export type ErrorItem = { id: string; type: "error"; message: string; severity?: "warning" };
export type ThreadItem = AgentMessageItem | ReasoningItem | CommandExecutionItem | FileChangeItem | ErrorItem;

export type Usage = {
  input_tokens: number;
  cached_input_tokens: number;
  cache_write_input_tokens: number;
  output_tokens: number;
  reasoning_output_tokens: number;
};

/** What flash adds to a finished turn. */
export type FlashTurnInfo = {
  status: Status;
  /** The session folder. */
  session: string;
  files_changed: { status: "A" | "M" | "D"; path: string }[];
  /** This turn's cost in US dollars; null when the service does not report it. */
  cost_usd: number | null;
  /** The whole thread's cost so far. */
  total_cost_usd: number | null;
  duration_s: number;
};

export type ThreadEvent =
  | { type: "thread.started"; thread_id: string }
  | { type: "turn.started" }
  | { type: "turn.completed"; usage: Usage; flash: FlashTurnInfo }
  | { type: "turn.failed"; error: { message: string }; flash: FlashTurnInfo }
  | { type: "item.started"; item: ThreadItem }
  | { type: "item.updated"; item: ThreadItem }
  | { type: "item.completed"; item: ThreadItem }
  | { type: "error"; message: string };

export type Turn = { items: ThreadItem[]; finalResponse: string; usage: Usage | null; flash: FlashTurnInfo | null };
export type RunResult = Turn;
export type StreamedTurn = { events: AsyncGenerator<ThreadEvent> };
export type RunStreamedResult = StreamedTurn;

export class Thread {
  /** Set when the first turn starts; keep it to resume the thread. */
  get id(): string | null;
  run(input: Input, turnOptions?: TurnOptions): Promise<Turn>;
  runStreamed(input: Input, turnOptions?: TurnOptions): Promise<StreamedTurn>;
}

export class Flash {
  constructor(options?: FlashOptions);
  startThread(options?: ThreadOptions): Thread;
  /** A thread id from `thread.id` (a flash session id) or a session folder. */
  resumeThread(id: string, options?: ThreadOptions): Thread;
}
