# Moving from the Codex SDK

flash's SDKs have the same classes, options, events and results as the Codex SDK (`@openai/codex-sdk` for Node,
`openai-codex` for Python). Code written for Codex runs on flash once the import changes, and it can then use any
model flash supports, a cost cap, and the cost of each turn in dollars.

## Node

```js
// before
import { Codex } from "@openai/codex-sdk";
const codex = new Codex();

// after
import { Flash } from "flash-agent-sdk";
const codex = new Flash();

// the rest stays as it was
const thread = codex.startThread({ workingDirectory: "/repo", sandboxMode: "workspace-write" });
const turn = await thread.run("Diagnose the test failure and propose a fix");
console.log(turn.finalResponse, turn.items, turn.usage);
```

## Python

```python
# before
from openai_codex import Codex, Sandbox

# after (one line; or import Flash and rename Codex(...) to Flash(...))
from flash_agent_sdk import Flash as Codex, Sandbox

# the rest stays as it was
with Codex() as codex:
    thread = codex.thread_start(sandbox=Sandbox.workspace_write)
    result = thread.run("Say hello in one sentence.")
    print(result.final_response, result.usage.last.output_tokens)
```

`openai_codex.types` becomes `flash_agent_sdk.types`. `AsyncCodex` becomes `AsyncFlash`.

## The model and the key

Codex signs in to OpenAI; flash talks to the model you choose. With nothing given, the SDKs use what `flash` was
set up with (`~/.flash/config.json`). In code:

| | Node | Python |
|---|---|---|
| model | `startThread({ model })` | `thread_start(model=...)` |
| provider (`anthropic`, `openai-chat`) | `new Flash({ provider })` | `FlashConfig(provider=...)` |
| API base URL | `new Flash({ baseUrl })` | `FlashConfig(api_base=...)` |
| API key | `new Flash({ apiKey })` | `flash.login_api_key(...)` |

## What maps to what

| Codex | flash |
|---|---|
| a thread | a flash session; `thread.id` is its id, so `flash --resume <id>` opens it in the terminal too |
| a turn | one `flash --json` run, continuing the session |
| `sandboxMode` / `sandbox`: read-only, workspace-write | the same sandboxes (macOS Seatbelt, Linux bubblewrap) |
| `danger-full-access` / `Sandbox.full_access` | no sandbox |
| network inside the sandbox | off unless `networkAccessEnabled: true` (Node) / `network=True` (Python), as in Codex |
| `approvalPolicy: "never"` / `ApprovalMode.deny_all` | run commands without asking (inside the sandbox when one is set) |
| `"on-request"`, `"on-failure"` / `ApprovalMode.auto_review` | flash's normal mode: a reviewer model clears risky commands or refuses them |
| `"untrusted"` | only read-only commands run; the rest are refused, as nobody is there to ask |
| `modelReasoningEffort` / `effort` | flash's effort; `minimal` becomes `low`, `ultra` and `persistent` become `max` |
| `config` | `model_reasoning_effort` and `model` are understood; any other key is set as a flash setting |
| `outputSchema` / `output_schema` | the model is asked for JSON of that shape; flash checks the top-level type and required keys, and asks once more if the answer is not |
| `signal` (Node) / `interrupt()` (Python) | stops the turn like Ctrl+C; the session is kept and the next turn continues it |
| items | `agent_message`, `reasoning`, `command_execution`, `file_change` (and `error` for retries, Node) |
| `usage` | tokens for the turn (Python: `usage.last`, and `usage.total` for the thread) |

## What flash adds

- `turn.flash` (Node) / `result.flash` (Python): `status`, `session` folder, `files_changed`, the turn's `cost_usd`,
  the thread's `total_cost_usd`, `duration_s`.
- `maxTurns`, `maxCost` (Node) / `max_turns`, `max_cost` (Python): stop a turn after N model steps, or once the
  session costs more than this many dollars.
- `flashHome` (Node) / `FlashConfig(flash_home=...)` (Python): a separate home per job, with its own settings,
  MCP servers and sessions.

## What flash does not do (yet)

- Images in the input: refused with an error, before anything runs.
- Web search, the to-do list item, extra writable folders (`additionalDirectories`): the options are accepted and
  have no effect.
- Python: `steer()` (raises), ChatGPT sign-in, `account()`, `models()`, thread lists, forks and archives.
- MCP tool calls and helper agents show up as `command_execution` items: flash runs them as commands.
- `reasoning_output_tokens` and `cache_write_input_tokens` are always 0.
