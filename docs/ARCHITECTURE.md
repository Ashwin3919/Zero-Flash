# flash architecture

This document describes how flash is built: its processes, modules, data on disk, and the path a message takes
from the keyboard to the model and back. It is written for someone changing the code.

Contents

1. [Design principles](#1-design-principles)
2. [System overview](#2-system-overview)
3. [Module map](#3-module-map)
4. [The turn loop](#4-the-turn-loop)
5. [Providers](#5-providers)
6. [The transcript](#6-the-transcript)
7. [The bash tool](#7-the-bash-tool)
8. [Permissions and sandbox](#8-permissions-and-sandbox)
9. [Context assembly](#9-context-assembly)
10. [Compaction](#10-compaction)
11. [Subagents and the chore model](#11-subagents-and-the-chore-model)
12. [Sessions on disk](#12-sessions-on-disk)
13. [Front ends](#13-front-ends)
14. [Errors, retries and cancellation](#14-errors-retries-and-cancellation)
15. [Configuration](#15-configuration)
16. [Testing](#16-testing)
17. [Differences from Freehand](#17-differences-from-freehand)

---

## 1. Design principles

- **The model decides.** One tool (`bash`), a ~430-word prompt (`src/prompt.md`: Freehand's, plus short notes on outside services and on changing its own settings and prompt), no planner,
  no tool zoo. Features that need the model's cooperation are offered as plain text in its context (skills, MCP,
  subagents), and reached through bash.
- **The model owns its context.** The transcript is a JSON file the model may edit through bash; the next request
  sends the edited version. Compaction exists only as a fallback.
- **Freehand parity first.** Prompt, tool description, transcript format, status line, session layout and JSON
  formatting (`indent=1`) match Freehand, so runs of both can be diffed byte for byte.
- **Blocks behind seams.** Providers sit behind a trait; front ends consume one event stream; safety checks sit at
  one point in the tool path. New features attach at these seams without touching the loop.
- **Blocking I/O, threads where needed.** No async runtime. One request streams on the loop's thread; front ends that
  must stay responsive (chat, ACP, web) run the loop on a worker thread.

## 2. System overview

```
             ┌──────────────── front ends ─────────────────────────────────┐
  keyboard → │ repl/ (chat) │ main.rs (-p) │ acp.rs │ web.rs │ subagent.rs │ ← editor / browser
             └────────┬───────────────┬────────────┬───────────────────────┘
                      │  app::open_session · app::submit · app::add_context   events (ui::Event) ↑
                      ▼               ▼            ▼
             ┌──────────────────── agent.rs ─────────────────────┐
             │  turn loop · retries · compaction · accounting    │
             │  inbox (queued messages) · approver · plan mode   │
             └───┬───────────────┬───────────────┬───────────────┘
                 │               │               │
       provider/ (HTTP+SSE)   tool.rs (bash)   session.rs (files)
         anthropic.rs          permissions.rs    transcript.json
         chat.rs               hooks.rs          meta.json, journal
                               sandbox.rs      trace.rs (outside session)
                               snapshots.rs (via submit)
       retry.rs (policy)
```

`main.rs` is the only file of the binary; everything else is the `flash` library (`lib.rs`), so the integration
tests in `tests/` drive the same code. Dependencies point down only: a block never imports a front end.

Process model:

| Mode | Threads |
|---|---|
| `flash -p` | main thread runs the loop; a signal thread handles Ctrl+C |
| `flash` (chat) | main thread reads keys and answers approvals; a scoped worker thread runs each turn |
| `flash acp` | main thread reads JSON-RPC from stdin; one thread per running prompt |
| `flash web` | main thread serves HTTP; one thread per turn; one thread per event-stream client |
| `flash sub` | a separate process started by the model through bash; reports back through a file |

## 3. Module map

| File | Responsibility |
|---|---|
| `main.rs` | the binary: argument parsing (a `Parsed` value, no exits inside), session choice, subcommand dispatch, `-p`, Ctrl+C |
| `lib.rs` | the module tree and its layering |
| `app.rs` | the application layer every front end shares: `open_session(Launch)`, `submit`, `add_context`, config precedence |
| `subagent.rs` | `flash sub`: inherited settings, read-only restriction, heartbeat file, report to the parent |
| `agent/mod.rs` | the `Agent`: its transcript, notes, inbox, edits adopted from disk, rewind, resume, finish |
| `agent/turn.rs` | the loop (`run_turn` and its phases), error recovery, progress reminders |
| `agent/model.rs` | one model call with retries (carrying out `retry::decide`), accounting, side questions |
| `agent/bash.rs` | one bash call: permission gate, hooks, sandboxed run, journal |
| `agent/compact.rs` | compaction driver |
| `agent/usage.rs` | status line, interface footer stats, subagent cost roll-up |
| `agent/outcome.rs` | `Status` (names, exit codes), `Outcome`, `Interrupted`, `Fail` |
| `retry.rs` | `ModelError` and the retry policy as a pure function (`decide`), with its waits |
| `provider/mod.rs` | `Provider` trait, `Request`/`Reply`/`Usage`, HTTP POST + SSE reader, key lookup, image loading |
| `provider/anthropic.rs` | Messages API: wire format, thinking, cache breakpoints, system notes; `Assembly` builds a reply from stream events |
| `provider/chat.rs` | Chat Completions: wire format, reasoning passthrough, effort fields per vendor; `Assembly` for stream chunks |
| `tool.rs` | bash spec, argument checks, process-group execution (`BashRun`), timeout, output capture |
| `permissions.rs` | command classification (auto/ask/yolo), segment parsing, remembered prefixes |
| `sandbox.rs` | Seatbelt profile / bubblewrap argv for workspace-write and read-only |
| `hooks.rs` | user lifecycle hooks (`pre_bash` can block) |
| `session.rs` | session directory, typed meta fields (`Meta`), journal, transcript save/load, edit detection, lock |
| `compaction.rs` | cut-point selection, summary prompt, token estimate, overflow detection |
| `context.rs` | first-message context block: environment, instructions, skills, MCP, subagents; context windows |
| `snapshots.rs` | private git repo per folder; checkpoint, diff, restore |
| `trace.rs` | request/response records under `~/.flash/trace/` |
| `meter.rs` | the cost the service reports (flash keeps no price list), number formatting |
| `mcp.rs` | MCP client (stdio, HTTP), `flash mcp` |
| `mcp/auth.rs` | MCP OAuth sign-in: discovery, client registration, PKCE in the browser, token renewal |
| `commands.rs` | sessions, trace, stats, models, doctor, check, gc, update, export |
| `repl.rs` | chat: start-up, both input loops, context view, rewind, goal, subtasks, diffs, `!command` |
| `repl/slash.rs` | the slash-command registry (`COMMANDS`: name, aliases, group, help, arguments, handler) and one handler each |
| `repl/turn.rs` | one turn from the chat: worker thread, `Watch`, and a `TurnView` per interface (classic keys, interface events) |
| `repl/complete.rs` | Tab completion and the input menu, read from the registry |
| `repl/mentions.rs` | `@path` mentions, image detection, clipboard, path helpers |
| `repl/viewer.rs` | inside a helper agent's session: replay and follow its journal |
| `tui/mod.rs` | the interface's screen: the one shared `Pane` behind `screen()` (poison-safe), start/stop, printing above the live area, setters, `choose` |
| `tui/render.rs` | pure functions from pane state and width to lines: activity rows, approval box, menu, input box, footer; banner |
| `tui/editor.rs` | the input box: keys, paste, history, menu and subagent-row selection |
| `tui/style.rs` | colours, display width, `fit` (never wider than asked), short forms of numbers and times |
| `keys.rs` | non-canonical terminal mode, key decoding, restore |
| `render.rs` | streaming Markdown to ANSI |
| `ui.rs` | `Event` enum, `Display` (terminal output, theme, sink for other front ends) |
| `acp.rs` | Agent Client Protocol server: one `Server` method per JSON-RPC method |
| `web.rs`, `web.html` | local HTTP server and page |
| `config.rs` | defaults, merge, typed accessors, user settings writer |

Dependencies: `ureq` (blocking HTTP, rustls), `serde_json` (with `preserve_order`), `regex`, `sha2`, `libc`, `ctrlc`,
`rustyline`, `crossterm`, `unicode-width`, `tiny_http`, `anyhow`.

## 4. The turn loop

`Agent::run_turn` runs until the model replies without a tool call or a stop condition is reached. One iteration
is one model call ("turn" in the status line).

```
run_turn
 └─ loop
    1. stop checks: max_turns for this run, max_cost_usd
    2. adopt_edits("before the call")      transcript.json changed on disk? take it, keep in-memory tail
    3. flush_notes()                        queued [harness] notes → one note message
    4. drain inbox                          messages the person typed while it worked → user messages
    5. turn += 1; compact(false)            only past the threshold
    6. progress reminder                    chat only: after 5 silent replies or 60 s, at most 3
    7. call(cfg, prompt, items, tools)      stream; retries inside (§14)
       ├─ error → recovery: overflow → compact(true) and retry once
       │                    edited transcript rejected → restore last_good, note, retry
       │                    unpaired tool call → pair_calls, retry
       │                    reasoning rejected → strip_reasoning, retry
       │                    else → Outcome{error}
    8. account()                            tokens, and the cost if the service reported one
    9. refusal → Outcome{stopped_refusal}
   10. digest() → (new items, calls, text); empty reply → retry up to 3
   11. for each call: validate args → run_bash (§7) → tool_result item
   12. ingest_subagents()                   costs reported by `flash sub` children
   13. adopt_edits("mid-turn")              the model edited its transcript during this turn
   14. status line note; save transcript + meta; event Status
   15. no calls and not cut off → Outcome{done, text}
```

Messages enter the session only through `app::submit` (a user message: snapshot, context block on the first
message, images) or `app::add_context` (`!command` output, no turn). Both save before the turn starts, so an
interrupted turn never loses the person's message.

`Outcome.status` is one of `done`, `error`, `context_full`, `stopped_max_turns`, `stopped_max_cost`,
`stopped_refusal`. `Err(())` means the person stopped the turn; the caller runs `interrupted()`, which closes open
tool calls with an "[interrupted]" result so the transcript stays valid.

## 5. Providers

```rust
trait Provider {
    fn user(&self, text) -> Value;                       // a user message in this format
    fn user_with_images(&self, text, images) -> Value;
    fn add_note(&self, items, model, text);              // a [harness] note
    fn tool_result(&self, call_id, output) -> Value;
    fn open_calls(&self, items) -> Vec<String>;          // calls without results
    fn pair_calls(&self, items, text) -> usize;          // give them error results
    fn strip_reasoning(&self, items) -> usize;
    fn digest(&self, reply, keep_reasoning) -> (Vec<Value>, Vec<Call>, String);
    fn send(&mut self, req: &mut Request) -> Result<Reply, SendError>;
}
```

`Request` carries the config, prompt, items, tool specs, key, cancel flag, a `on_text(thinking, delta)` callback,
and an out-slot `sent` where the provider places the exact body (for the trace).

**anthropic** (`POST {api_base}/v1/messages`, `stream: true`)
- Wire transforms, applied to a copy: drop unsigned thinking and empty text (`sendable`); join consecutive
  tool-result messages (`joined_results`); load local image blocks (`{"type":"image","path":…}`); turn `system`
  messages into user text unless the model accepts mid-conversation system messages and one is at the end or before
  an assistant turn.
- Adaptive thinking with `output_config.effort`; `eager_input_streaming` on the tool.
- Prompt caching: the top-level automatic breakpoint plus up to three explicit breakpoints where the last three
  requests ended, so an edit near the end still reuses an earlier cache entry.
- Notes go in as `system` messages on models that take them (merged into a preceding one), else user text.
- Stream assembly keeps blocks by index; tool input JSON is accumulated and parsed at `content_block_stop`. A stream
  without `stop_reason` is treated as interrupted.

**openai-chat** (`POST {api_base}/chat/completions`)
- The system message is built from the prompt each call; the transcript never stores it.
- `reasoning_content` is sent back for vendors that need it (DeepSeek, Kimi, GLM, MiniMax, Qwen, OpenRouter),
  filled empty on tool-call turns where required.
- Effort is mapped per vendor (`reasoning_effort`, `thinking`, `reasoning.effort`).
- Retries once without `stream_options` if a server rejects it.

`SendError` separates `Http{status, body, retry_after}`, `Stream{code, body}` (error inside a 200), `Interrupted`
(stream broke), `Network` (no answer) and `Cancelled`; §14 maps each to a policy.

## 6. The transcript

`transcript.json` is `{"items": [...]}` in the provider's native message format. It is rewritten after every
model reply and tool round.

Edit detection: `Session` keeps the SHA-256 of the bytes it last wrote and the item count. If the file's hash
differs at a check point, the file's items replace the first `saved_len` in-memory items; items appended since the
write (the current turn's output) are kept after them. The model is told with a note
(`loaded your edited transcript.json (12 -> 5 items)`), and `edited_pending` is set.

Safety net: `.state/transcript.last_good.json` is updated only when the API has accepted the current transcript.
If a request after an edit fails with a 400 (or a validation error in the stream), the last good copy is restored
and the model is told why.

Notes the model sees (all prefixed `[harness]`): the status line after each turn, edit confirmations, cut-off
replies, reverted edits, repaired tool calls, progress reminders, model switches, interrupts.

## 7. The bash tool

Spec: `command` (required), `description` (required, shown to the person), `timeout_s`. Execution path in
`Agent::run_bash`:

```
args ─ invalid_arguments() ─► permissions::check() ─► approver (chat / ACP / web) or refuse (-p)
                                     │ Denied → refused, nothing run
                                     ▼
                         hooks::run("pre_bash", blocking) ─► non-zero exit blocks with its stderr
                                     ▼
                Sandbox::from_config(plan_mode) ─► argv: [sandbox-exec -p PROFILE | bwrap …] bash -lc CMD
                                     ▼
       spawn in its own process group, stdout+stderr → log/outputs/tNNN_cK.txt, stdin /dev/null
       poll every 20 ms: cancel → killpg(SIGKILL); timeout → killpg, "[killed after Ns timeout]"
                                     ▼
       read ≤ 4 MB (head+tail of bigger), truncate_middle(tool_output_max_chars), sandbox hint,
       "[exit N, T s]"  ─► hooks::run("post_bash") ─► tool_result
```

The process group matters twice: Ctrl+C in the terminal does not reach the command, and killing the group also
kills anything it started. Stopping is per session: the signal handler, Esc in chat, ACP cancel and the web stop
button set that session's `cancel` flag, and the running command, which checks it every 20 ms, kills its own group.
There is no global, so stopping one ACP session never stops another's command.

Environment for commands: the parent environment plus `FLASH_SESSION` (and `FREEHAND_SESSION`) pointing at the
session directory, and `FLASH_SANDBOXED=1` when sandboxed (a sandbox cannot be started inside another).

## 8. Permissions and sandbox

**Classification** (`permissions::check`). A command is split into segments at `&&`, `||`, `;`, `|` and newlines,
outside quotes; leading `VAR=…`, `time`, `nohup` are skipped. Then, in order:

1. `deny_commands` regex matches → `Denied`, in every mode.
2. mode `yolo` → `Allowed`.
3. `curl|wget … | sh` anywhere → `Ask`.
4. a delete inside a script (`os.remove`, `shutil.rmtree`, `fs.rmSync`, `.unlink(` …) anywhere → `Ask`.
5. per segment: covered by an allowed prefix → skip; matches a risky pattern → `Ask` with the reason;
   mode `ask` and not plainly read-only → `Ask`.

Allowed prefixes come from `allow_commands`, the project's remembered answers
(`~/.flash/config.json → projects[repo root].allow`) and this session's answers. A prefix is the program, plus the
subcommand for multi-command tools (`git push`, `npm publish`).

**Approval.** `Agent.approver` is a boxed `FnMut(cmd, reason) -> Approval` set by the front end for the duration of a
turn. The chat sends the request over a channel to the key loop; ACP sends `session/request_permission` and waits
for the client's response; the web page receives a `permission` event and answers through `POST /api/approve`.
With no approver (`-p`, `flash sub`) the command is refused. Refusal and "no" texts tell the model not to reach the
same result another way.

**Sandbox.** `Sandbox::from_config` computes the writable set: the session directory and temp folders, plus the
working directory for `workspace-write`. For `read-only`, the working directory is also explicitly protected
(it may sit inside a temp folder). macOS: a Seatbelt profile (`(deny file-write*)` + `(allow file-write* (subpath …))`,
optional `(deny network*)`), run through `sandbox-exec -p`. Linux: `bwrap --ro-bind / /` with `--bind` for each
writable path, `--ro-bind` over protected ones, optional `--unshare-net`. Without bwrap the command is refused.
When a sandboxed command fails with a permission-like error, a hint is appended so the model knows why.

## 9. Context assembly

The first user message of a session is prefixed with a `<context>` block (`context::block`), as in Freehand:

```xml
<context>
<environment>cwd, os, shell, date, git repository</environment>
<user_instructions path="~/.flash/AGENTS.md">…</user_instructions>
<project_instructions path="repo/AGENTS.md">…</project_instructions>   (root → cwd, AGENTS.md or CLAUDE.md)
<skills>- name: description (path)</skills>
<mcp_servers>how to call them via `<exe> mcp …`; the names</mcp_servers>
<subagents>how to call `<exe> sub "…"`</subagents>
</context>
```

Sections appear only when there is something to say. Commands in the block use the absolute path of the running
binary, so a different `flash` on PATH is never reached by mistake.

The system prompt is `prompt.md` with `{transcript_path}` and `{image_part}` filled in, plus the interactive
paragraph in chat, plus the progress-updates section when enabled.

Which `prompt.md` (`prompts.rs`): a session copies it once, from the first approved one of `<repo>/.flash/prompt.md`,
`~/.flash/prompt.md` and the built-in `src/prompt.md`, and records where it came from in `prompt.source`. A file is
approved when its SHA-256 matches the one saved in `~/.flash/config.json` (`projects.<repo>.prompt_sha`,
`global_prompt_sha`). `/prompt edit`, `/prompt trust`, and approving a command that the gate classified as a prompt
change (`permissions::guard`) save the hash. Every bash call compares the files' hashes before and after, so a change
made any other way is caught and stays unapproved. `/restart` rewrites the session's copy and reopens the session.

## 10. Compaction

Port of Freehand's `compaction.py` (itself adapted from pi-mono, MIT).

- **When.** Before each call, `context_tokens()` estimates the context: the last request's real input tokens plus
  ~chars/4 for items added since (valid while the counted prefix is unchanged, checked by fingerprint). The
  threshold is `min(threshold_tokens, window − reserve_tokens)` when enabled; when disabled, only
  `window − reserve_tokens`. An overflow error from the API forces one compaction and a retry.
- **Where to cut** (`prepare`). Walk back from the end until `keep_recent_tokens` are covered. The cut must be at a
  user message that starts a turn, or at an assistant message that is not a continuation, and never between a tool
  call and its result. If the cut falls inside a turn, that turn's beginning is summarized separately ("split").
- **Summary.** The older items are serialized as plain lines (`[User]: …`, `[Assistant tool call]: …`,
  `[Tool result]: …` capped at 2000 chars) and sent with a fixed system prompt and a checkpoint format (Goal,
  Constraints, Progress, Decisions, Next Steps, Critical Context), with no tools, using the chore model if set.
- **Replace.** `[summary message] + kept items`, only if it is smaller and the transcript did not change meanwhile.
  The summary message carries the context block (`context::block`, read afresh) in front of it, so AGENTS.md and the
  environment stay in the context however the summary was written.
  The full old history is archived to `log/outputs/compaction-*.json`.

## 11. Subagents and the chore model

`flash sub "QUESTION"` is an ordinary headless session with differences:

- Its config starts from the parent session's (`$FLASH_SESSION/config.json`): provider, model, service, chore and
  subagent models, limits (`max_turns`). `subagent_model` or `chore_model` replaces the model when set. Its
  `max_cost_usd` is what is left of the parent's (cap minus the parent's cost so far, which counts its helpers); with
  nothing left it refuses.
- Read-only unless `--write`: a read-only sandbox, or, where none can be made (Linux without bwrap, or already inside
  a sandbox), `permissions: ask`, which refuses everything not plainly read-only.
- `FLASH_SUB_DEPTH` is incremented for its commands; at `subagent_max_depth` the command refuses.
- Its message is prefixed with instructions to answer completely and concisely; it prints only the answer and a
  one-line summary.
- On finish it appends `{session, task, status, model, turns, tokens, cost}` to the parent's
  `.state/subagents.jsonl`. The parent reads new lines after each tool round (`ingest_subagents`) and adds them to its
  meta and cost, so the status line, `/usage` and `max_cost_usd` include them.
- Its session is marked `subagent: true` and hidden from `flash sessions`, `-c` and `/resume`.
- While it runs it refreshes `<parent>/.state/running/<id>.json` every second (task, turn, current step, pid, its
  session folder); the parent's interface draws a row from it and drops rows whose process is gone. On finish the
  file is kept, marked `finished`, so the row stays (with a ✓) until the person's next message.
- **Entering a subagent.** In the interface, ↓ selects a row and Enter opens it (or `/enter N`, also for finished
  ones). The view replays the child's `log/journal.jsonl` (its question, replies, each command with the first lines
  of its output) and follows it live. The parent's output is held (`tui::hold`) and printed on return; the parent's
  approval requests are still answered inside the view. A message typed there is appended to the child's
  `.state/inbox.jsonl`; the child's loop reads new lines before each model call and delivers them as user messages.
  If the child is not running (it finished, or finished before reading the message), the view starts
  `flash sub --follow-up DIR`, which resumes the child's session (its own `config.json` keeps it read-only), delivers
  the inbox, and reports only that run's usage to the parent.

`chore_model` is used for compaction summaries, for `/commit` (for that turn only), and as the subagent default.
A cost is shown only when the service reported the cost of every call (OpenRouter does; Anthropic does not).

## 12. Sessions on disk

```
~/.flash/sessions/<YYYYMMDD-HHMMSS-xxxxxx>/
  prompt.md                    the template, once
  config.json                  merged settings (wins on resume)
  task.md                      the first message
  transcript.json              the model's editable context
  snapshots.json               checkpoints of this session: [{commit, label, ts, before}] (before: hash of the
                               conversation up to that message, what /rewind matches)
  log/journal.jsonl            one line per event: user, model_call, tool_call, tool_result, approved,
                               tool_blocked, transcript_edit, compaction, subagent, retry, finish …
  log/harness.log              human-readable status lines
  log/outputs/tNNN_cK.txt      full output of each command; compaction archives
  log/result.md                -p: final status and answer
  .state/meta.json             counters: turn, tokens, cost, subagents, status, title, parent …
  .state/transcript.last_good.json
  .state/subagents.jsonl       children's reports
  .state/session.lock          flock: one process per session

~/.flash/trace/<session-id>/NNNN.request.json  NNNN.response.json
~/.flash/snapshots/<hash of folder>/            bare git repo, work tree = the folder, borrows the project's objects
```

JSON is written as Python's `json.dumps(indent=1, ensure_ascii=False)` would, via a temp file and rename.

A request trace with `previous_messages` reuses that many messages from the preceding request. Flash checks
the entire prefix for equality before omitting it. `flash trace SESSION N` reconstructs the full request.

The private snapshot repository has a per-folder lock held from checkpoint through final diff. A turn that finds
it taken waits (the cancel flag ends the wait); plan-mode turns take no checkpoint and no lock; `/diff`,
`/undo`, `/rewind` and a flash started by a flash command (it would wait for its own parent) fail at once when it
is taken. A checkpoint that fails otherwise is journaled and the turn goes on without one.
Before each message, `git add -A` into a private index (`.gitignore` honoured, files over 1 MB and
`node_modules/`, `target/` … left out), `write-tree`, `commit-tree`, and a ref to keep it. `/diff` compares that
commit with a fresh tree of the folder; `/undo` checks out modified and deleted paths and removes added ones.
The project's own repository, index and branches are never written.

## 13. Front ends

All front ends share `app::open_session` and `app::submit`, and receive `ui::Event`s:
`Text`, `Thinking`, `Turn`, `ToolStart`, `ToolEnd`, `Status`, `Retry`, `Edit`, `Info`, `Usage` (the session's numbers
after each step, `ui::Stats`; the interface's footer shows them).
`Display` prints them on a terminal and forwards them to an optional sink. It is the engine's only way out: the engine
(`agent/`, `app.rs` and the blocks) never calls `tui`, `out!` or `println!` itself, so it runs the same with no terminal.
`tests/layers.rs` fails the build if one of its files does.

**Interface** (`tui/`, the default chat). The terminal stays in normal scrolling mode; a live area of a few lines is
kept under the conversation. `print_above` lifts it (move up, clear to the end), prints complete lines, and draws it
again, so output lands in the terminal's own scrollback. The area holds queued messages, one row per running
subagent (read from `<session>/.state/running/*.json`, which each `flash sub` refreshes every second with its turn and
current step), the running command, the "Working" line, approval or confirmation boxes, the `/` and `@` menu, the
input box, and the footer (permission mode, sandbox, context %, compaction point, tokens, cost, model). Input is
crossterm in raw mode with bracketed paste and the keyboard-enhancement protocol where the terminal has it (for
Shift+Enter). A 90–120 ms tick animates spinners and picks up subagents. The `Display` routes every terminal write
through `print_above` while the interface is on.

**Classic chat** (`repl.rs`, `repl/turn.rs`, `--classic`). Input with rustyline: history, emacs or vi keys, a helper for completion (`/commands`, their
arguments, session ids, `@paths`, files) and grey hints. A message goes through `@mention` expansion and image
detection, then `submit`. The turn runs in `std::thread::scope` on a worker; the main thread switches the terminal
to non-canonical mode and polls keys every 50 ms: Esc sets the cancel flag and kills the command's group; typed text
plus Enter goes to the agent's inbox (or, for `/` and `!` lines, runs after the turn); approval requests arrive on a
channel and are answered with one key. Messages still queued when the turn ends start the next turn; after a stopped turn they stay queued. Both
interfaces share this driver (`Repl::drive`) and differ only in their `TurnView`.

**Slash commands** (`repl/slash.rs`). One table, `COMMANDS`, lists each command with its aliases, help group, help
text, argument completions and handler (`fn(&mut Repl, &str) -> Result<Flow>`). `/help`, Tab completion, the input
menu and dispatch all read it, so adding a command is one row and one function. After the turn,
changed files are listed with a short diff. Replies stream through `render::Markdown`, which emits whole lines.

**Chat features on top of the loop.** `/btw` and `/recap` are one extra request over a copy of the transcript with
a note, nothing saved (`Agent::side_question`). `/btw` typed while a turn runs is answered at once on its own thread
(`Aside`: a copy of the settings and the transcript as last saved, its own provider); the answer prints above the
live area and its cost is added when the turn ends. `/rewind` truncates the transcript before a chosen user message and,
optionally, restores the files from that message's snapshot; the message returns to the input box. `/compact FOCUS`
forces a compaction with the focus appended to the summary prompt. Turns in the chat return the engine's `Outcome`
(status and reply), and the workflows act on the status: a turn that did not finish never leads to the next step.
`/goal` (`repl/goal.rs`) keeps the goal in meta (`goal`: objective, status, turns, tokens, optional check command and
budget) and repeats turns until the last line of a reply is `GOAL MET` (and the check exits 0) or `GOAL BLOCKED`, at
most 7 per run; an error, a limit, the budget or the same reply twice pauses it. `/plan` (`repl/plan.rs`) runs
planning turns in plan mode (read-only sandbox), keeps the plan in meta (`plan`), and offers implement, refine, or
implement in a fresh session. A background `/subtask` writes its answer into the originating session's
`.state/inbox.jsonl` before printing, or a failure record if it stops early; the reader takes only whole lines. The existing inbox cursor delivers that answer on the next model step,
including after a restart. `/review` and `/security-review` run one turn in plan mode. `/context`
estimates tokens per kind of content. `/memory`, `/add-dir`, `/cd` and `/config` change files or settings and queue a
note so the model learns of the change with the next message.

**Headless** (`-p`). Same path without a key loop or approver; activity on stderr, the answer on stdout (`-q`:
only the answer).

**ACP** (`acp.rs`). Newline-delimited JSON-RPC 2.0 on stdio: `initialize`, `session/new`, `session/load` (replays
the conversation), `session/prompt` (runs on a thread; answers with `stopReason`), `session/cancel`. Events become
`session/update` notifications (`agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`).
Permission requests go out as `session/request_permission`; responses are routed by id to the waiting thread.

**Web** (`web.rs`). `tiny_http` on 127.0.0.1; every request needs the random token from the printed URL.
`GET /` page, `GET /api/state`, `GET /api/events` (server-sent events, written and flushed per event),
`POST /api/send|stop|new|approve`. Events are also kept in a history so a reloaded page can redraw.

## 14. Errors, retries and cancellation

| Failure | Policy |
|---|---|
| HTTP 408, 409, 5xx | retry with backoff 0.5 s × 2ⁿ (or `Retry-After`), up to `max_retries` |
| HTTP 429 | retry from 2 s × 2ⁿ, except quota/billing messages, which stop at once |
| non-retryable codes (auth, invalid request, context length, model not found …) | stop |
| error event inside a 200 stream | retry for overloaded/server/rate-limit codes, else stop |
| stream broke or ended early | retry like 5xx |
| no connection | retry 5 s, 10 s, 20 s, 40 s, 60 s …, up to `max_retries + 4` |
| context overflow | compact once and retry, else `context_full` |

The table is `retry::decide` (a pure function, unit-tested); `Agent::call` only carries out its `Decision`. What the
turn does with an error that was not retried (restore an edited transcript, pair tool calls, strip reasoning, compact)
is `Agent::recover`.

Every attempt is written to the trace with its outcome. Cancellation is one `AtomicBool` shared by the loop, the SSE
reader (checked between lines), retry sleeps (checked every 50 ms) and the bash poll loop. A second Ctrl+C restores
the terminal and exits immediately.

## 15. Configuration

Precedence, lowest to highest: built-in defaults (`config::defaults`) → `~/.flash/config.json` (minus user-only keys:
`hooks`, `mcp_servers`, `projects`, `theme`, `vim`, `show_thinking`) → the session's `config.json` → command-line
flags. The merged result is written back to the session's `config.json`, so a resumed session keeps its settings.
User-only keys are read directly from `~/.flash/config.json` where they are used. The full key list is in [REFERENCE.md](REFERENCE.md#configuration).

## 16. Testing

`cargo test` runs 44 tests; `cargo clippy --all-targets` is clean. CI (`.github/workflows/ci.yml`) runs clippy with
warnings as errors, the tests and a release build on Ubuntu and macOS for every push to main and every pull request.

- **Unit tests** (40, next to the code): JSON layout parity with Python, transcript edit adoption, typed meta keys
  cover every field written, middle truncation, argument validation, price and name handling, Anthropic and Chat
  stream assembly (text, reasoning, tool calls in pieces, cut-off and error streams), wire transforms and pairing, the
  retry policy, statuses and exit codes, progress reminders, config precedence and typed reads, compaction cut points
  and overflow detection, snapshot checkpoint/diff/restore, the macOS sandbox, permission classification, Markdown
  rendering, image detection, completion, the slash-command registry (unique names, aliases, model matching), CLI
  parsing, subagent setting inheritance, the interface's input wrapping, and its layout (section order, every line
  narrower than the screen at 30–160 columns, the footer giving up key hints first).
- **End-to-end** (`tests/cli.rs`, 4): the real binary against a scripted local OpenAI-compatible server: a full
  tool-call round trip (the command runs, its output reaches the next request, transcript and meta are right), the
  turn limit (exit 2), a rejected key (exit 1, not retried), and an unknown option.

Manual checks were also run against a live gateway: chat driven through a pseudo-terminal (approvals, Esc, queued
messages, `@`, `!`, diffs, every slash command), ACP and web clients, compaction with a small threshold, subagents in
parallel, and a benchmark against Claude Code on the same model (see [COMPARISON.md](COMPARISON.md)).

## 17. Differences from Freehand

| Area | Freehand | flash |
|---|---|---|
| Language, footprint | Python, ~58 MB, 72 ms start | Rust, ~10 MB, 5 ms start |
| Providers | Responses, Anthropic (SDK), Chat, Copilot | Anthropic, Chat (raw HTTP) |
| Sign-in | ChatGPT, Copilot, Google, saved keys | saved keys (`keys.json`) or environment variables; guided setup |
| Safety | none (container advised) | permission modes, sandbox |
| Subagents | none | `flash sub`, cost roll-up |
| Chores | main model | `chore_model` |
| Chat | full-screen TUI | live area under scrolling output: activity and subagent rows, input box, footer; ~45 slash commands; open a running subagent |
| Same | prompt, bash tool, transcript editing, status line, compaction, context block, session layout, snapshots/undo, hooks, MCP via bash, skills, ACP, web, trace |
