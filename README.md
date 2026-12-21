# flash

**[Website](https://ashwin3919.github.io/Zero-Flash/)** · [Install](#install) · [Use](#use) · [Docs](#docs) · [Reference](docs/REFERENCE.md) · [Comparison](docs/COMPARISON.md)

A small, fast coding agent for the terminal, written in Rust.

The model gets one tool (`bash`), a short prompt, and a transcript file it can edit to manage its own context.
Everything else is up to the model. One static binary, about 10 MB of memory per agent, 5 ms startup.

flash is a Rust port of [Freehand](https://github.com/microsoft/FreeHand), with permissions, a sandbox,
subagents and a richer chat added on top.

## Install

Requires Rust (`cargo`). macOS and Linux.

```bash
git clone https://github.com/Ashwin3919/Zero-Flash.git
cd Zero-Flash
cargo install --path .    # puts `flash` in ~/.cargo/bin
flash doctor              # offline self-check
```

## Set up a model

Run `flash`. The first time, it walks you through setup in about a minute:

1. the service: Anthropic, OpenRouter, OpenAI, Ollama, or any OpenAI-compatible endpoint
2. your API key (saved in `~/.flash/keys.json`, readable only by you; an environment variable of the same name wins)
3. your main model, picked from the models the service offers
4. a backup model, used automatically when the main one is down or overloaded
5. a cheap model for chores: compaction, `/commit` messages and subagents

Change it any time with `/config` in a chat, `flash setup`, or the settings page of `flash web`. Everything is saved in `~/.flash/config.json`, which
you can also edit by hand (all settings: [docs/REFERENCE.md](docs/REFERENCE.md#configuration)).

```bash
flash check               # one live request to confirm it works
```

## Use

```bash
flash                              # chat in the current folder
flash "fix the failing test"       # chat, starting with that message
flash -p "fix the failing test"    # run once, print the answer, exit
flash -c                           # continue the last session here
```

In a chat, type `/help` for all commands. The ones you will use most:

| Command | What it does |
|---|---|
| `/diff`, `/undo` | see or revert the file changes since your last message |
| `/plan TASK` | the model investigates read-only and proposes a plan first; implement, refine, or start fresh with it |
| `/goal OBJECTIVE` | it keeps working until the goal is met (`--verify "cargo test"` checks it) |
| `/subtask TASK` | a helper agent works in the background while you keep chatting |
| `/model NAME` | switch model |
| `/permissions auto\|ask\|yolo` | how often flash asks before running commands |

`@path/to/file` adds a file to your message. `!command` runs a shell command yourself. `Esc` stops a turn.

## What only flash does

**It changes its own settings when you ask.** Say "use the cheaper model" or "think harder from now on" and flash
runs `flash config set` itself. Settings that limit what it may do (permissions, sandbox, cost caps) still need
your approval every time.

**You can change its system prompt: for one folder or for all of them.** Say "from now on, always answer in
bullets; make that permanent here" and flash edits the prompt file, you approve the change, and `/restart` loads it
without losing the conversation. Or do it yourself:

| Command | What it does |
|---|---|
| `/prompt` | where this session's prompt comes from |
| `/prompt edit` | edit this folder's prompt (`<repo>/.flash/prompt.md`); `/prompt edit global` edits yours (`~/.flash/prompt.md`) |
| `/prompt reset` | go back to the built-in prompt here (`/prompt reset global` for yours) |
| `/restart` | reload the session with the current prompt, keeping the conversation |

A folder's prompt wins over yours, and yours over the built-in one. A prompt file is used only after you approve its
exact text. Editing it with `/prompt edit` or approving flash's change counts. A file that arrives with a cloned
repository, or changes any other way, is not used until you run `/prompt trust` (or `/prompt trust global`).

## Run it from code

`flash --json "TASK"` prints the run as JSON lines, ending with a result: status, answer, tokens, cost and the files
it changed. Small SDKs for Python and Node wrap it, for scripts, CI jobs and agents in the cloud:

```python
from flash_agent_sdk import run
result = run("fix the failing test", workdir="/repo", permissions="yolo", sandbox="workspace-write")
print(result.status, result.summary, result.files_changed)
```

Code written for the Codex SDK moves over by changing the import: the SDKs also have its classes, events and
results ([docs/FROM-CODEX.md](docs/FROM-CODEX.md)). See [docs/SDK.md](docs/SDK.md).

## Safety

flash runs real commands with your permissions.

- **Permissions.** By default (`auto`) it asks before risky commands such as `rm`, `git push` or `sudo`.
  `ask` asks before anything that is not read-only. `yolo` never asks. Lower-risk questions (deleting build output
  inside the folder, say) first go to your cheap model, which runs the command when it plainly serves what you asked
  and asks you otherwise; `sudo`, pushes, publishing and deletes outside the folder always ask you.
  `"permissions_judge": false` turns that off.
- **Sandbox** (off by default). `--sandbox workspace-write` limits writes to the working folder;
  `--sandbox read-only` blocks them. Uses Seatbelt on macOS and bubblewrap on Linux.
- **Undo.** Before each message flash snapshots the folder into a private git repository, so `/undo` can put
  files back. Your own repository is never touched.

## Docs

- [Website](https://ashwin3919.github.io/Zero-Flash/): what flash is, how to install it, and the main commands on one page
- [Reference](docs/REFERENCE.md): every chat command, CLI command, config key, and how to add skills, MCP servers and hooks
- [SDK](docs/SDK.md): run flash from Python, Node or any language, with no terminal
- [From Codex](docs/FROM-CODEX.md): move code written for the Codex SDK to flash
- [Architecture](docs/ARCHITECTURE.md): how flash works inside, for people changing the code
- [Comparison](docs/COMPARISON.md): flash and Claude Code on the same model and tasks: speed, tokens, cost, quality

## Status

Version 0.1.0, early. Tested on macOS and Linux; no Windows support. Expect rough edges and please open an issue
when you hit one.

## License

MIT. See [LICENSE](LICENSE). Portions derived from Freehand, copyright Microsoft Corporation, also MIT.
