# flash

An agent harness for the terminal, written in Rust. The model gets one tool (`bash`), a short prompt, and a
transcript file it can edit to manage its own context. Everything else is decided by the model.

flash is a port of [Freehand](../FreeHand) (MIT), extended with permissions, a sandbox, subagents and a richer chat.
One static binary, ~10 MB of memory per agent, 5 ms startup.

How it works inside: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). How it compares: [docs/COMPARISON.md](docs/COMPARISON.md).

---

## Install

```bash
cd flash
cargo install --path .        # puts `flash` in ~/.cargo/bin
flash doctor                  # offline self-check
flash check                   # one live request to the model
```

Update later with `flash update` (rebuilds from this folder).

## Set up a model

flash reads defaults from `~/.flash/config.json`. The API key always comes from an environment variable.

**Anthropic**

```json
{ "provider": "anthropic", "model": "claude-opus-5-5" }
```
```bash
export ANTHROPIC_API_KEY=sk-ant-...
```

**Any OpenAI-compatible service** (OpenRouter, DeepSeek, a gateway, vLLM, Ollama)

```json
{
  "provider": "openai-chat",
  "api_base": "https://openrouter.ai/api/v1",
  "api_key_env": "OPENROUTER_API_KEY",
  "model": "deepseek/deepseek-v4-pro"
}
```

Any setting can be overridden per run: `flash -m MODEL --provider P --api-base URL --api-key-env VAR`.

---

## Use

```bash
flash                         # chat in the current folder
flash "fix the failing test"  # chat, starting with that message
flash -p "fix the failing test"        # run once, print the answer, exit
flash -q -p "what does main.rs do?"    # only the final answer on stdout
flash -c                      # continue the last session in this folder
flash --resume 20261211-2317  # continue a session by id (a prefix works)
```

`-p` exit codes: `0` done, `1` error, `2` stopped by a limit (turns, cost, refusal), `130` interrupted.

### In a chat

The chat opens with the ⚡ flash banner; the conversation scrolls above a live area at the bottom: what is running (the
model, the current command, every subagent with its turn and current step), the input box, and a footer with the
permission mode, context use and compaction point, tokens, cost and model. `flash --classic` (or `"ui": "classic"`)
gives the plain line-by-line chat instead.


| Key / input | What it does |
|---|---|
| `Enter` | send the message |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J`, or `\` at the end | new line in the message |
| `↑`/`↓` in the `/` or `@` menu, `Tab` | choose, complete |
| `Ctrl+C` | stop a turn; clear the input; twice on an empty input: quit |
| `Ctrl+L` | clear the screen |
| `Tab` | complete `/commands`, their arguments, `@paths` and file names |
| `↑` / `↓` | message history (kept across sessions) |
| `Esc` | stop the running turn |
| `↓` then `Enter` on a subagent row | open that helper's session: watch it live, message it; `Esc` comes back |
| type + `Enter` while it works | queue a message for the model's next step |
| `Ctrl+C` | stop the running turn (twice: quit) |
| `Ctrl+D` | quit |
| `@path/to/file` | add the file's text (or a folder's listing) to the message |
| an image path (`shot.png`, or a dropped file) | attach the image |
| `!command` | run a shell command yourself; its output goes into the model's context |

Replies render as Markdown. After a turn that changed files, a short diff is shown.

### Chat commands

**Conversation**

| Command | What it does |
|---|---|
| `/diff [all\|PATH]` | file changes since your last message (`all`: since the first) |
| `/undo` | put files back as they were before your last message (asks first) |
| `/copy [N\|code]` | copy the last reply (`2`: the one before; `code`: its code block) |
| `/fork` | copy this conversation into a new session and continue there (also `/branch`) |
| `/btw QUESTION` | a side question, answered from the conversation but not added to it |
| `/rewind [N]` | go back to before one of your messages: conversation, files, or both; the message returns to the input (also `/checkpoint`) |
| `/compact [FOCUS]` | summarize older messages now, optionally steering what the summary keeps |
| `/context` | what fills the context, by kind, as a bar; `/context edit` opens the transcript in `$EDITOR` |
| `/recap` | a one-line summary of the session |
| `/focus` | hide tool details, show only your messages and the answers (toggle) |
| `/thinking [on\|off]` | show the model's reasoning as it streams |
| `/export [FILE]` | save the session as HTML (or Markdown: `/export notes.md`) |
| `/plan TASK` | the model investigates read-only and proposes a plan; you approve before it acts |
| `/goal CONDITION` | a standing goal: it keeps working (up to 7 turns) until it reports the goal met; `/goal clear` |

**Agents**

| Command | What it does |
|---|---|
| `/subtask [--write] TASK` | a helper agent works in the background while you keep chatting; its answer comes back into the context |
| `/tasks` | running and finished helper agents of this session (also `/bashes`) |
| `/enter [N]` | open a helper's session (running or finished): its conversation, live; messages you type go to it (also `/agents`) |

**Project**

| Command | What it does |
|---|---|
| `/init` | write or improve `AGENTS.md` (build/test commands, layout, conventions) |
| `/commit [HINT]` | commit the changes with a message the model writes (never pushes) |
| `/pr [HINT]` | push the branch and open a pull request with `gh` (asks before pushing) |
| `/review [TARGET]` | review the uncommitted changes (or a path or branch) for bugs, read-only |
| `/security-review` | the same, for security problems |
| `/memory [user]` | edit this project's `AGENTS.md` (or yours); the model gets the new text |
| `/add-dir PATH` | another folder the model may work in (writable under the workspace sandbox) |
| `/cd PATH` | move the session to another folder, keeping the conversation |

**Session**

| Command | What it does |
|---|---|
| `/new` | new session in this folder (also `/clear`, `/reset`) |
| `/resume [ID]` | switch to an earlier session; no id lists this folder's (also `/continue`) |
| `/rename TITLE` | name this session |
| `/status`, `/usage` | model, key, context size, tokens, cost (also `/cost`, `/stats`) |
| `/config [KEY=VALUE]` | this session's settings; set one (also `/settings`) |
| `/session` | where this session is saved |
| `/quit` | leave (also `/exit`) |

**Model**

| Command | What it does |
|---|---|
| `/model [NAME]` | switch model; no name lists what the service offers (part of a name works) |
| `/effort LEVEL` | `low` `medium` `high` `xhigh` `max` `none` |
| `/chores [MODEL\|off]` | cheaper model for compaction, `/commit` and subagents |

**Setup**

| Command | What it does |
|---|---|
| `/permissions [auto\|ask\|yolo]` | when commands ask first; what is always allowed here |
| `/sandbox [off\|workspace-write\|read-only] [no-network]` | run bash in a sandbox |
| `/mcp` | your MCP servers and their tools |
| `/hooks` | your hooks |
| `/doctor` | check config, key, tools, folders |
| `/skills` | skills a new session here is told about |
| `/theme dark\|light\|mono` | colours |
| `/vim` | vim keys in the input (toggle) |
| `/help` | all commands and keys (also `/keys`, `/keybindings`) |

---

## Safety

flash runs real commands with your permissions. Two layers keep that in check.

**Permissions** (`--permissions`, `/permissions`, `"permissions"` in config)

| Mode | Behaviour |
|---|---|
| `auto` (default) | runs commands, but asks before risky ones: `rm`, `git push`, `git reset --hard`, `git clean`, `sudo`, `curl \| sh`, deletes from scripts (`os.remove`, `fs.rmSync`), publishing, infra changes |
| `ask` | asks before every command that is not plainly read-only |
| `yolo` | never asks (Freehand's behaviour); `--yolo` for short |

Answers: `y` once, `a` always for this project (saved as a prefix such as `git push`), `n` no. A "no" tells the model
not to reach the same result another way. In `-p` runs nobody can be asked, so such commands are refused.
`"deny_commands": ["regex", ...]` blocks patterns in every mode.

**Sandbox** (`--sandbox`, `/sandbox`, `"sandbox"` in config; off by default)

| Mode | Writes allowed |
|---|---|
| `workspace-write` | the working folder, the session, temp folders |
| `read-only` | the session and temp folders only (plan mode and subagents use this) |

`--no-network` (`"sandbox_network": false`) also cuts network access. macOS uses Seatbelt (`sandbox-exec`); Linux
uses bubblewrap (`bwrap`), and refuses to run unconfined if it is missing.

**Undo.** Before every message, flash snapshots the folder into a private git repository (never your own). `/diff`
and `/undo` use it.

---

## Commands

| Command | What it does |
|---|---|
| `flash sessions [--all] [--subagents]` | list sessions in this folder (`--all`: every folder) |
| `flash sessions show ID` | details of one session |
| `flash sessions export ID [FILE.html\|FILE.md]` | save a session as a page or Markdown |
| `flash sessions delete ID` | delete a session and its trace |
| `flash trace [SESSION] [N]` | every model call: tokens, latency, errors; `N` prints request and response |
| `flash stats [--days N] [--by-model]` | token use and cost |
| `flash models [FILTER]` | models your service offers |
| `flash doctor` | offline self-check (config, key, tools, folders, MCP, hooks, skills) |
| `flash check` | one live request to the model |
| `flash gc [--older-than DAYS] [--dry-run]` | remove orphan traces, stale snapshots, old sessions |
| `flash update` | rebuild and reinstall from the source folder |
| `flash sub "QUESTION" [--write]` | a helper agent (the model uses this): read-only unless `--write` |
| `flash mcp list\|add\|remove\|tools\|call` | MCP servers (see below) |
| `flash acp` | Agent Client Protocol over stdio, for editors such as Zed |
| `flash web [--port N] [--no-open]` | the chat in a browser page, on 127.0.0.1 with a one-time token |

---

## Extending

**Instructions.** `~/.flash/AGENTS.md` applies to every session. `AGENTS.md` (or `CLAUDE.md`) in a repository,
from its root down to the current folder, is added for that project. `/init` writes one.

**Skills.** A folder with a `SKILL.md` in `~/.flash/skills/`, or in a repository's `.agents/skills/`. The front matter
needs `name` and `description`; the model is told about each and reads the file when a task matches.

```markdown
---
name: release
description: How to cut a release of this project
---
1. Bump the version in Cargo.toml ...
```

**MCP servers.** The model reaches them through bash (`flash mcp call ...`), so no tool list grows.

```bash
flash mcp add files -- npx -y @modelcontextprotocol/server-filesystem /tmp
flash mcp add docs --url https://example.com/mcp --header "Authorization=Bearer ${TOKEN}"
flash mcp tools files
```

**Hooks** (only in `~/.flash/config.json`). Each gets a JSON event on stdin. A non-zero `pre_bash` blocks the command
and its output is the reason the model sees.

```json
"hooks": {
  "pre_bash":  [{"command": "~/.flash/hooks/check.sh", "timeout_s": 10}],
  "post_bash": ["~/.flash/hooks/log.sh"],
  "post_turn": ["terminal-notifier -message done"],
  "on_session_start": []
}
```

**Subagents.** The model can run `flash sub "QUESTION"` to answer side questions without filling its own context.
Several run in parallel; they nest at most `subagent_max_depth` (2) levels; their tokens and cost count toward the
parent. `"subagents": false` turns them off.

---

## Configuration

`~/.flash/config.json` holds your defaults. Each session copies them into its own `config.json`, which wins on resume.
Command-line flags win over both.

| Key | Default | Meaning |
|---|---|---|
| `provider` | `anthropic` | `anthropic` or `openai-chat` |
| `model` | `claude-opus-5-5` | model name sent to the API |
| `api_base` | provider's | base URL (`openai-chat` needs one) |
| `api_key_env` | provider's | environment variable with the key |
| `reasoning_effort` | `high` | `low` … `max`, `none` |
| `max_output_tokens` | model max | cap per call |
| `context_window` | known models | window shown to the model; sets the compaction point |
| `pricing_per_token` | built-in table | `{"input": …, "cached_input": …, "output": …}` USD per token |
| `workdir` | current folder | where bash runs |
| `bash_timeout_s` | `120` | default command timeout |
| `tool_output_max_chars` | `40000` | longer output is cut in the middle (full text kept on disk) |
| `image_max_bytes` | `4000000` | largest attached image |
| `max_turns` | `1000` | per run |
| `max_cost_usd` | none | stop when the session cost passes this |
| `max_retries` | `6` | retries for 429/5xx and broken streams |
| `stream_idle_timeout_ms` | `300000` | reconnect after this long without data |
| `status_line` | `true` | append the turn/context/cost line the model sees |
| `progress_updates` | on in chat | ask the model for short progress updates |
| `compaction` | `{"enabled": false}` | `threshold_tokens`, `reserve_tokens` (16384), `keep_recent_tokens` (20000); off still compacts at the window edge |
| `permissions` | `auto` | `auto`, `ask`, `yolo` |
| `deny_commands` / `allow_commands` | `[]` | regexes refused always / prefixes never asked about |
| `sandbox` | `off` | `off`, `workspace-write`, `read-only` |
| `sandbox_network` | `true` | network inside the sandbox |
| `snapshots` | `true` | per-message snapshots for `/undo` |
| `show_diffs` | `true` | diff after each turn in chat |
| `chore_model` | none | cheaper model for compaction, `/commit`, subagents |
| `subagents` | `true` | let the model start helper agents |
| `subagent_model` | `chore_model` | model for subagents |
| `subagent_max_depth` | `2` | nesting limit |
| `send_reasoning` | `auto` | `openai-chat`: send earlier reasoning back (DeepSeek, Kimi, GLM need it) |
| `request_extra` | none | extra request fields, sent as given |
| `hooks`, `mcp_servers`, `theme`, `vim`, `show_thinking` | | user-level only (see above) |

## Files

```
~/.flash/
  config.json        your defaults, hooks, MCP servers, remembered permissions
  AGENTS.md          your instructions for every session
  skills/            your skills
  history            chat input history
  sessions/<id>/     one folder per session (layout in docs/ARCHITECTURE.md)
  trace/<id>/        every request and response, kept outside the session
  snapshots/<hash>/  private git repositories for /undo, one per working folder
```

Set `FLASH_HOME` to move all of it.

## Not included

The OpenAI Responses API and ChatGPT/Copilot/Vertex sign-in, saved API keys, a full-screen TUI (the chat is inline,
so the terminal keeps scrollback), and Freehand's desktop app (`flash web` covers the browser).
