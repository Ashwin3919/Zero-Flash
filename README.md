# flash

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

Put your defaults in `~/.flash/config.json`. The API key always comes from an environment variable.

**Anthropic**

```json
{ "provider": "anthropic", "model": "claude-opus-5-5" }
```

```bash
export ANTHROPIC_API_KEY=sk-ant-...
flash check               # one live request to confirm it works
```

**Any OpenAI-compatible service** (OpenRouter, DeepSeek, vLLM, Ollama, a gateway)

```json
{
  "provider": "openai-chat",
  "api_base": "https://openrouter.ai/api/v1",
  "api_key_env": "OPENROUTER_API_KEY",
  "model": "deepseek/deepseek-v4-pro"
}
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
| `/plan TASK` | the model investigates read-only and proposes a plan first |
| `/subtask TASK` | a helper agent works in the background while you keep chatting |
| `/model NAME` | switch model |
| `/permissions auto\|ask\|yolo` | how often flash asks before running commands |

`@path/to/file` adds a file to your message. `!command` runs a shell command yourself. `Esc` stops a turn.

## Safety

flash runs real commands with your permissions.

- **Permissions.** By default (`auto`) it asks before risky commands such as `rm`, `git push` or `sudo`.
  `ask` asks before anything that is not read-only. `yolo` never asks.
- **Sandbox** (off by default). `--sandbox workspace-write` limits writes to the working folder;
  `--sandbox read-only` blocks them. Uses Seatbelt on macOS and bubblewrap on Linux.
- **Undo.** Before each message flash snapshots the folder into a private git repository, so `/undo` can put
  files back. Your own repository is never touched.

## Docs

- [Reference](docs/REFERENCE.md): every chat command, CLI command, config key, and how to add skills, MCP servers and hooks
- [Architecture](docs/ARCHITECTURE.md): how flash works inside, for people changing the code
- [Comparison](docs/COMPARISON.md): flash and Freehand side by side, with measurements

## Status

Version 0.1.0, early. Tested on macOS and Linux; no Windows support. Expect rough edges and please open an issue
when you hit one.

## License

MIT. See [LICENSE](LICENSE). Portions derived from Freehand, copyright Microsoft Corporation, also MIT.
