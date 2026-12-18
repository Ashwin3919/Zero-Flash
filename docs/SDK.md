# Running flash from code

flash can run with no terminal and no person: a script, a CI job, or an agent in the cloud gives it a task and gets
back what happened. There are three ways in, all the same run underneath:

| | |
|---|---|
| `flash --json "TASK"` | any language: read JSON lines from stdout |
| [Python SDK](../sdk/python) | `from flash_agent_sdk import run, stream`, or `Flash` (the Codex SDK's shape) |
| [Node SDK](../sdk/typescript) | `import { run, stream } from "flash-agent-sdk"`, or `Flash` (the Codex SDK's shape) |

Each SDK has two ways in. `run` and `stream` (below) give flash's own events and result. The `Flash` class has the
same classes, options, events and results as the Codex SDK, so code written for Codex moves over by changing the
import: see [Moving from the Codex SDK](FROM-CODEX.md).

The SDKs start the `flash` binary and read its `--json` output. They do not replace it: the model reaches MCP
servers and helper agents by running the binary again (`flash mcp call …`, `flash sub …`), so it has to be installed
where the agent runs. One binary, about 10 MB of memory per run, so many runs fit on one machine.

## Python

```python
from flash_agent_sdk import run, stream, FlashError

result = run(
    "fix the failing test",
    workdir="/repo",
    model="claude-sonnet-5-5",
    permissions="yolo",              # nobody is there to approve: see "Approvals" below
    sandbox="workspace-write",       # writes only inside /repo
    max_turns=40, max_cost=2.0,      # limits
)
print(result.status)                 # "done", or how it stopped
print(result.summary)                # the model's final answer
print(result.files_changed)          # [{"status": "M", "path": "src/x.rs"}, ...]
print(result.cost_usd, result.turns)

# live events
for event in stream("explain main.rs", workdir="/repo"):
    if event["type"] == "text":
        print(event["delta"], end="")
    elif event["type"] == "tool_start":
        print("\n$", event["command"])

# continue the same session
more = run("now add a test for it", resume=result.session)
```

Python 3.8 or newer, no dependencies. Install from this repository: `pip install ./sdk/python`.

## Node

```js
import { run, stream } from "flash-agent-sdk";

const result = await run("fix the failing test", { workdir: "/repo", permissions: "yolo", maxTurns: 40 });
console.log(result.status, result.summary, result.files_changed);

const ctl = new AbortController();
for await (const event of stream("explain main.rs", { workdir: "/repo", signal: ctl.signal })) {
  if (event.type === "text") process.stdout.write(event.delta);
}
```

Node 18 or newer, no dependencies, types included. Install from this repository: `npm install ./sdk/typescript`.

## Options

Python names first, Node names second where they differ.

| Option | What it does |
|---|---|
| `workdir` | where bash runs (default: the current folder) |
| `model`, `provider`, `api_base` / `apiBase`, `api_key_env` / `apiKeyEnv`, `effort` | the model, as on the command line |
| `permissions` | `auto`, `ask` or `yolo` |
| `sandbox`, `network` | `off`, `workspace-write` or `read-only`; `network=False` cuts network inside the sandbox |
| `max_turns` / `maxTurns`, `max_cost` / `maxCost` | stop after N turns, or once the cost passes USD |
| `session_dir` / `sessionDir` | where to save the session (default under `FLASH_HOME/sessions`) |
| `resume` | a session folder or id to continue; the task is its next message (may be `None` / `null`) |
| `settings` | any other setting for this run, e.g. `{"backup_model": "x", "compaction": {...}}` (sent as `--set`) |
| `flash_home` / `flashHome` | replaces `~/.flash` for this run (see below) |
| `env` | added to the environment, e.g. the API key |
| `binary` | the flash binary (default: `FLASH_BIN`, then `flash` on PATH) |
| `on_event` / `onEvent` | `run` only: called with each event as it arrives |
| Node: `signal` | an `AbortSignal`; aborting interrupts the run |

Stopping early (Python: `break` out of `stream` or close it; Node: `break` or abort the signal) interrupts the run the
way Ctrl+C does. The session is saved and `resume` continues it.

## Settings, MCP servers and keys in the cloud

Give each job its own `flash_home` (it becomes `FLASH_HOME`). flash reads and writes nothing outside it, the session
folder and the work folder, and needs no `HOME`. Put in it what the job needs:

```
<flash_home>/config.json   {"model": "...", "mcp_servers": {...}, "hooks": {...}}
<flash_home>/AGENTS.md     instructions for every run
<flash_home>/skills/*/SKILL.md
```

MCP servers and hooks go in `config.json`, not in `settings`: every process reads them from there, including
the `flash mcp` the model runs. API keys come from the environment (`env={"ANTHROPIC_API_KEY": ...}`), or from
`<flash_home>/keys.json`.

## Approvals

With nobody to ask, a command that would need approval is refused, and the model is told so. Choose what fits:

- `permissions="yolo"` with `sandbox="workspace-write"`: everything runs, writes stay in the work folder. The
  usual choice for a container that exists for one job.
- `permissions="auto"` (the default): ordinary commands run; risky ones (`rm` outside the folder, `git push`,
  `sudo`, ...) are refused. The cheap model may still allow low-risk ones (see the
  [reference](REFERENCE.md#permissions-and-sandbox)).
- `deny_commands` and `allow_commands` in `settings` narrow or widen that.

## Events

`flash --json` prints one JSON object per line. Every line has a `type`:

| type | fields |
|---|---|
| `turn` | `turn`: one model call starts |
| `text` | `delta`: part of the model's reply |
| `thinking` | `delta`: part of its reasoning, when the model shows it |
| `tool_start` | `command`, `description` |
| `tool_end` | `exit`, `duration_s`, `killed`, `output` |
| `usage` | after each step: `model`, `context_tokens`, `window`, `input_tokens`, `output_tokens`, `cost_usd`, `subagents`, ... |
| `status` | `line`: the status line |
| `retry` | `message`: a model call is being retried |
| `info` | `message`: a note for the person (a prompt file waiting for approval, and the like) |
| `context_edit` | `before`, `after`: the model edited its transcript |
| `result` | always last, once (below) |

New event types may be added; skip the ones you do not know.

The `result`:

```json
{"type": "result", "status": "done", "exit_code": 0, "summary": "Fixed: the test expected ...",
 "session": "/home/me/.flash/sessions/20261216-1012-ab12", "turns": 7,
 "input_tokens": 48210, "cached_tokens": 39000, "output_tokens": 2311, "cost_usd": 0.21, "duration_s": 41.3,
 "files_changed": [{"status": "M", "path": "src/parse.rs"}, {"status": "A", "path": "tests/parse_empty.rs"}]}
```

- `status`: `done`, `error`, `context_full`, `stopped_max_turns`, `stopped_max_cost`, `stopped_refusal`, `interrupted`
- `exit_code` (also the process's): `0` done, `1` error, `2` stopped by a limit, `130` interrupted
- `cost_usd`: `null` when the service does not report a cost
- `files_changed`: changed since the task was sent (`A` added, `M` modified, `D` deleted); empty when snapshots
  are off (`settings={"snapshots": false}`, the home folder, or a folder with too many files outside git)

A run that fails (a rejected key, a limit) still ends with a `result`; the SDKs return it rather than raise. When
flash cannot run at all (a bad option, no such session), there is no result: it exits non-zero with the reason on
stderr, and the SDKs raise `FlashError`.

stderr is for people: notes and errors in plain text. Read stdout.
