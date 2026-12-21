# flash reference

Everything flash can do, in one place. For a quick start, see the [README](../README.md).

1. [Command line](#command-line)
2. [Chat keys](#chat-keys)
3. [Chat commands](#chat-commands)
4. [Permissions and sandbox](#permissions-and-sandbox)
5. [Extending](#extending)
6. [Configuration](#configuration)
7. [Files](#files)

## Command line

```bash
flash                              # chat in the current folder
flash "fix the failing test"       # chat, starting with that message
flash -p "fix the failing test"    # run once, print the answer, exit
flash -q -p "what does main.rs do?"  # only the final answer on stdout
flash -c                           # continue the last session in this folder
flash --resume 20261211-2317       # continue a session by id (a prefix works)
flash --classic                    # plain line-by-line chat
```

Any setting can be overridden per run: `flash -m MODEL --provider P --api-base URL --api-key-env VAR`, and any
other with `--set KEY=VALUE` (VALUE is JSON when it parses, else text: `--set max_turns=5 --set backup_model=x`).
`--set` refuses the keys that live only in `~/.flash/config.json` (`hooks`, `mcp_servers`, ...).

`-p` exit codes: `0` done, `1` error, `2` stopped by a limit (turns, cost, refusal), `130` interrupted.

`flash --json "TASK"` runs headless and prints one JSON event per line on stdout, ending with a `result` line. It is
what the [SDKs](SDK.md) use; the events and the result are described there.

| Subcommand | What it does |
|---|---|
| `flash setup` | choose the service, API key, and main, backup and cheap models (runs by itself the first time) |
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
| `flash update` | pull and reinstall from the folder flash was built from |
| `flash sub "QUESTION" [--write]` | a helper agent (the model uses this); read-only unless `--write` |
| `flash mcp list\|add\|remove\|login\|logout\|tools\|call` | manage MCP servers; `login` signs in to one with the browser |
| `flash acp` | Agent Client Protocol over stdio, for editors such as Zed |
| `flash prompt [show\|path [--global]\|print]` | where the system prompt of a new session here comes from, the path of this folder's (or your) prompt file, or the prompt itself |
| `flash web [--port N] [--no-open]` | the chat in a browser, on 127.0.0.1 with a one-time token; it also prints a `#settings` link that opens the settings page (service, API key, models, effort, permissions, sandbox, and a connection test), which saves to `~/.flash/config.json` like `flash setup` |

## Chat keys

The conversation scrolls above a live area showing what is running, the input box, and a footer with permission
mode, context use, tokens, cost and model.

| Key / input | What it does |
|---|---|
| `Enter` | send the message |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J`, or `\` at the end | new line |
| `Tab` | complete `/commands`, their arguments, `@paths` and file names |
| `↑` / `↓` | message history, or move through the `/` and `@` menu |
| `Esc` | stop the running turn |
| `Ctrl+O` | what the last answer did: every command it ran; `Enter` shows one's full output, `Esc` goes back |
| `Ctrl+C` | stop a turn or clear the input; twice on an empty input: quit |
| `Ctrl+X` | quit, at any time (stops a running turn first) |
| `Ctrl+D` | quit, on an empty input |
| `Ctrl+L` | clear the screen |
| `↓` then `Enter` on a subagent row | open that helper's session (running or finished) and message it; `Esc` comes back |
| typing while it works | queues a message for the model's next step |
| `@path/to/file` | add a file's text (or a folder's listing) to the message |
| an image path or dropped image | attach the image |
| `!command` | run a shell command yourself; its output goes into the model's context |

## Chat commands

Commands that take one choice from a list open a picker when typed alone: `↑`/`↓` move, typing filters, `⏎`
chooses, `Esc` cancels. These are `/model`, `/effort`, `/permissions`, `/sandbox`, `/theme`, `/thinking`, `/chores`,
`/memory`, `/resume`, `/enter` and `/rewind`. Typing the choice after the command (`/effort max`) still works.

**Conversation**

| Command | What it does |
|---|---|
| `/steps` | the same list as `Ctrl+O` |
| `/diff [all\|PATH]` | file changes since your last message (`all`: since the first) |
| `/undo` | put files back as they were before your last message (asks first) |
| `/rewind [N]` | go back to before one of your messages: conversation, files, or both (also `/checkpoint`) |
| `/copy [N\|code]` | copy the last reply (`2`: the one before; `code`: its code block) |
| `/fork` | copy this conversation into a new session (also `/branch`) |
| `/btw QUESTION` | a side question, answered right away (even while a turn runs) and not added to the conversation |
| `/compact [FOCUS]` | summarize older messages now, optionally saying what to keep |
| `/context` | what fills the context; `/context edit` opens the transcript in `$EDITOR` |
| `/recap` | a one-line summary of the session |
| `/focus` | show only your messages and the answers (toggle) |
| `/thinking [on\|off]` | show the model's reasoning as it streams |
| `/export [FILE]` | save the session as HTML (or Markdown: `/export notes.md`) |
| `/plan TASK` | investigate read-only and propose a plan; then implement, refine, or implement in a fresh session. The plan is kept: `/plan` shows it, `/plan go`, `/plan fresh`, `/plan clear` |
| `/goal OBJECTIVE` | keep working (up to 7 turns a run) until the goal is met; `--verify CMD` must exit 0 too, `--budget 200k` caps tokens. `/goal status`, `pause`, `resume`, `edit`, `clear` |

**Agents**

| Command | What it does |
|---|---|
| `/subtask [--write] TASK` | a helper agent works in the background; its answer comes back into the context |
| `/tasks` | running and finished helper agents (also `/bashes`) |
| `/enter [N]` | open a helper's session and message it; a finished one picks up where it stopped (also `/agents`) |

**Project**

| Command | What it does |
|---|---|
| `/init` | write or improve `AGENTS.md` (build/test commands, layout, conventions) |
| `/commit [HINT]` | commit the changes with a message the model writes (never pushes) |
| `/pr [HINT]` | push the branch and open a pull request with `gh` (asks first) |
| `/review [TARGET]` | review uncommitted changes (or a path or branch) for bugs, read-only |
| `/security-review` | the same, for security problems |
| `/memory [user]` | edit this project's `AGENTS.md` (or yours) |
| `/prompt [show\|edit\|edit global\|trust\|trust global\|reset\|reset global]` | the system prompt: where it comes from; edit, approve or remove this folder's (`<repo>/.flash/prompt.md`) or yours (`~/.flash/prompt.md`) |
| `/restart` | reload this session with the current prompt, keeping the conversation (the next reply re-reads it once without the cache) |
| `/add-dir PATH` | another folder the model may work in |
| `/cd PATH` | move the session to another folder, keeping the conversation |

**Session**

| Command | What it does |
|---|---|
| `/new` | new session in this folder (also `/clear`, `/reset`) |
| `/resume [ID]` | switch to an earlier session; no id lists them (also `/continue`) |
| `/rename TITLE` | name this session |
| `/status`, `/usage` | model, key, context size, tokens, cost (also `/cost`, `/stats`), then a chart of tokens per message: new input, cached input, output and context. Up to 10 messages show one by one; more split into 5 groups: ← → choose one, ⏎ zooms in, Esc zooms out |
| `/config` | set up your defaults: service, API key, main, backup and cheap models; `/config show` lists this session's settings; `/config KEY=VALUE` changes one for this session (also `/settings`) |
| `/session` | where this session is saved |
| `/quit` | leave (also `/exit`) |

**Model**

| Command | What it does |
|---|---|
| `/model [NAME]` | switch model; no name opens a picker of what the service offers (↑↓, type to filter, ⏎) |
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
| `/issue [WHAT BROKE]` | report a bug in flash as a GitHub issue: the chore model drafts it from your words and the last error; you see it all and send, edit or cancel. Sent with your `gh` login, else on GitHub's new-issue page in your browser |
| `/feedback [IDEA]` | the same for an idea or feedback (label `enhancement`) |
| `/skills` | skills a new session here is told about |
| `/theme dark\|light\|mono` | colours |
| `/vim` | vim keys in the input (toggle) |
| `/help` | all commands and keys (also `/keys`, `/keybindings`) |

## Permissions and sandbox

**Permissions** (`--permissions`, `/permissions`, `"permissions"` in config)

| Mode | Behaviour |
|---|---|
| `auto` (default) | asks before risky commands: `rm`, `git push`, `git reset --hard`, `git clean`, `sudo`, `curl \| sh`, deletes from scripts, publishing, infra changes |
| `ask` | asks before every command that is not plainly read-only |
| `yolo` | never asks (`--yolo` for short) |

Answers: `y` once, `a` always for this project (saved as a prefix such as `git push`), `n` no. In `-p` runs nobody
can be asked, so such commands are refused. `"deny_commands": ["regex", ...]` blocks patterns in every mode.

**The judge** (`"permissions_judge"`, on by default). Some questions are *hard* and always reach you: `sudo`,
`git push`, publishing, infra changes, `curl | sh`, deleting outside the folder (`rm -rf ~/x`, `rm -r ..`, `rm *`),
and changes to flash's own settings or prompt. The rest are *soft*: deleting inside the folder, `git reset --hard`,
`git clean`, deletes from scripts, and in `ask` mode any write. A soft one goes first to your `chore_model` (else
the main model), which sees your last three messages, the folder, the command and the reason, and either runs it
(`✓ allowed by MODEL: reason`) or asks you with its reason. It never sees file contents or command output; a failed
or unclear answer means asking you. Verdicts are kept for the session, logged as `judged` in the journal, and their
tokens count toward the session. It is off in `yolo` (nothing is asked) and in subagents.

**Flash's own settings.** Ask in plain words ("switch to low effort", "use sonnet") and Flash runs
`flash config set KEY VALUE`. Safe keys (`flash config keys`: model, reasoning_effort, subagent_model, chore_model,
status_line, parallel_tool_calls, bash_timeout_s, tool_output_max_chars, max_retries) are checked, saved and applied
to the running session. Every other key is guarded (permissions, deny_commands, sandbox, allow lists, hooks, cost
caps, provider, ...): changing one through `flash config set`, or writing to a Flash `config.json` any other way,
asks you first in every mode, `yolo` included, and is never covered by an "always" answer. Guarded changes apply
from the next session. The check reads the command text; for a hard wall, also run with `--sandbox workspace-write`,
which keeps `~/.flash/config.json` unwritable (safe-key changes then fail too and need a run without it).

**Sandbox** (`--sandbox`, `/sandbox`, `"sandbox"` in config; off by default)

| Mode | Writes allowed |
|---|---|
| `workspace-write` | the working folder, the session, temp folders |
| `read-only` | the session and temp folders only (plan mode and subagents use this) |

`--no-network` also cuts network access. macOS uses Seatbelt (`sandbox-exec`); Linux uses bubblewrap (`bwrap`)
and refuses to run unconfined if it is missing.

## Extending

**Instructions.** `~/.flash/AGENTS.md` applies to every session. `AGENTS.md` (or `CLAUDE.md`) in a repository,
from its root down to the current folder, is added for that project. `/init` writes one.

**Skills.** A folder with a `SKILL.md` in `~/.flash/skills/` or in a repository's `.agents/skills/`. The front
matter needs `name` and `description`; the model reads the file when a task matches.

```markdown
---
name: release
description: How to cut a release of this project
---
1. Bump the version in Cargo.toml ...
```

**MCP servers.** The model reaches them through bash (`flash mcp call ...`), so its tool list stays at one.

```bash
flash mcp add files -- npx -y @modelcontextprotocol/server-filesystem /tmp
flash mcp add docs --url https://example.com/mcp --token '${DOCS_TOKEN}'   # a token (here read from the environment)
flash mcp add linear --url https://mcp.linear.app/mcp                     # a server you sign in to...
flash mcp login linear                                                    # ...with the browser (OAuth)
flash mcp tools files
```

A server reached by URL takes either a token (`--token T`, or any header with `--header "K=V"`) or a browser
sign-in. `flash mcp add` tells you when a server asks for a sign-in; `flash mcp login NAME` finds where the server
signs people in, registers flash there, and opens the browser. The tokens are kept in `~/.flash/mcp-auth.json` and
renewed on their own; when that stops working, flash says to run `flash mcp login NAME` again. `flash mcp logout NAME`
forgets them, and `flash mcp list` shows which servers use a token and which are signed in. A server that gives out
client ids itself takes one in its config entry: `"oauth": {"client_id": "...", "client_secret": "...", "scope": "...",
"callback_port": 8765}`. `$BROWSER`, when set, opens the sign-in page.

**Hooks** (only in `~/.flash/config.json`). Each gets a JSON event on stdin. A non-zero exit from `pre_bash` blocks
the command, and its output is the reason the model sees.

```json
"hooks": {
  "pre_bash":  [{"command": "~/.flash/hooks/check.sh", "timeout_s": 10}],
  "post_bash": ["~/.flash/hooks/log.sh"],
  "post_turn": ["terminal-notifier -message done"],
  "on_session_start": []
}
```

**Subagents.** The model can run `flash sub "QUESTION"` to answer side questions without filling its own context.
Several run in parallel, they nest at most `subagent_max_depth` (2) levels, and their cost counts toward the parent.
`"subagents": false` turns them off.

**Two flash sessions in one folder.** With snapshots on, one turn at a time changes a folder: a second turn
waits until the first finishes (“waiting for the other flash in this folder”, Esc stops the wait and the message
is not sent), so each turn's `/diff` and `/undo` hold only its own changes. Read-only turns (`/plan`, `/review`,
plan mode) and read-only helpers do not wait; `/diff`, `/undo` and `/rewind` say so when the folder is busy. A
helper or `flash -p` the model starts shares its parent's turn. If the checkpoint itself fails, the turn goes on
and says it has no `/undo` checkpoint. For writers that should work at the same time, give each its own folder or Git worktree.

**Stopping a goal.** Press Esc or Ctrl+C, or enter `/goal pause` during a turn or its verification command.
Use `/goal resume` to continue. Without `--verify`, Flash labels completion as the model’s assessment.

## Configuration

`~/.flash/config.json` holds your defaults. Each session copies them into its own `config.json`, which wins on
resume. Command-line flags win over both.

| Key | Default | Meaning |
|---|---|---|
| `provider` | `anthropic` | `anthropic` or `openai-chat` |
| `model` | `claude-opus-5-5` | model name sent to the API |
| `api_base` | provider's | base URL (`openai-chat` needs one) |
| `api_key_env` | provider's | the key's name: an environment variable, else the key saved under that name in `keys.json` |
| `reasoning_effort` | `high` | `low` … `max`, `none` |
| `max_output_tokens` | model max | cap per call |
| `context_window` | known models | window shown to the model; sets the compaction point |
| `workdir` | current folder | where bash runs |
| `bash_timeout_s` | `120` | default command timeout |
| `tool_output_max_chars` | `40000` | longer output is cut in the middle (full text kept on disk) |
| `image_max_bytes` | `4000000` | largest attached image |
| `max_turns` | `1000` | per run |
| `cache_warning` | `4` | warn after this many replies in a row read nothing from the prompt cache; `false` turns it off (also in `/config`) |
| `max_cost_usd` | none | stop when the session cost passes this (only works when the service reports costs, e.g. OpenRouter) |
| `max_retries` | `6` | retries for 429/5xx and broken streams |
| `stream_idle_timeout_ms` | `300000` | reconnect after this long without data |
| `status_line` | `true` | append the turn/context/cost line the model sees |
| `progress_updates` | off | ask the model for a sentence before and during its work (the chat shows each step anyway); flash may turn it on when you ask |
| `compaction` | `{"enabled": false}` | `threshold_tokens`, `reserve_tokens` (16384), `keep_recent_tokens` (20000); off still compacts at the window edge; `threshold_percent` (30–95) compacts at that % of the window, set with ← → in `/config` or `/compact` |
| `permissions` | `auto` | `auto`, `ask`, `yolo` |
| `permissions_judge` | `true` | let the chore model answer soft approval questions (see Permissions) |
| `deny_commands` / `allow_commands` | `[]` | regexes always refused / prefixes never asked about |
| `sandbox` | `off` | `off`, `workspace-write`, `read-only` |
| `sandbox_network` | `true` | network inside the sandbox |
| `snapshots` | `true` | save a checkpoint for `/undo` before each message. A second turn in the same folder waits for the first |
| `show_diffs` | `true` | one line after each turn in chat: the files changed, with lines added and removed (`/diff` shows the diff) |
| `ui` | interface | `classic` for the plain line-by-line chat |
| `backup_model` | none | used for the rest of a message when the main model is down, overloaded, rate-limited or unknown |
| `chore_model` | none | cheaper model for compaction, `/commit`, subagents |
| `subagents` | `true` | let the model start helper agents |
| `subagent_model` | `chore_model` | model for subagents |
| `subagent_max_depth` | `2` | nesting limit |
| `issue_repo` | `Ashwin3919/Zero-Flash` | where `/issue` and `/feedback` file reports |
| `issue_private_words` | `[]` | words a report may never contain (case ignored). Every report is public, so flash also takes out links, home folders and anything like a key, and checks again before sending |
| `send_reasoning` | `auto` | `openai-chat`: send earlier reasoning back (DeepSeek, Kimi, GLM need it) |
| `request_extra` | none | extra request fields, sent as given |
| `hooks`, `mcp_servers`, `theme`, `vim`, `show_thinking` | | user-level only |

## Files

```
~/.flash/
  config.json        your defaults, hooks, MCP servers, remembered permissions
  keys.json          API keys saved by setup, by name (mode 600)
  mcp-auth.json      MCP sign-ins from `flash mcp login` (mode 600)
  AGENTS.md          your instructions for every session
  skills/            your skills
  history            chat input history
  sessions/<id>/     one folder per session (layout in ARCHITECTURE.md)
  trace/<id>/        every request and response, kept outside the session
  snapshots/<hash>/  private git repositories for /undo, one per working folder
```

Set `FLASH_HOME` to move all of it.

## Not included

The OpenAI Responses API, ChatGPT/Copilot/Vertex sign-in, a full-screen TUI (the chat is inline so
the terminal keeps its scrollback), and Freehand's desktop app (`flash web` covers the browser).
