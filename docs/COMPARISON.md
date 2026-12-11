# How flash compares

An honest assessment as of December 2026, version 0.1.0. "Measured" means we ran it; everything else is a judgment
from the code and the other projects' documented features.

## What was measured

**Benchmark against Freehand** (same model `DeepSeek-V4.1-Flash-1017`, effort high, same repository
`gemini-cli-exp`, 10 read-only questions from simple to tricky, one run each per round):

| | Freehand | flash (round 1, before the context fix) | flash (round 2) |
|---|---|---|---|
| Turns | 98 | 108 | **86** |
| Input tokens | 1.21M | 1.35M | **1.11M** |
| Cost (list price) | $0.0446 | $0.0467 | **$0.0430** |
| Wall time | 405 s | 424 s | **356 s** |
| Answer quality | equal | equal | equal |

Freehand's second run differed from its first by about ±5 %, so the cost lead is within noise; turns and time are
a clearer gap. Round 1 shows what one missing piece of context (the working directory) cost.

**Footprint** (same task, 3 runs each):

| | Freehand | flash |
|---|---|---|
| Startup | 72 ms | 5 ms |
| Peak memory (the harness itself) | ~58 MB | ~10 MB |
| Harness CPU per task | 0.33 s | 0.06–0.15 s |

Model latency dominates wall time, so these matter for many agents in parallel, small containers and scripted runs,
not for a single chat.

**Not measured yet:** coding tasks with tests (fix a bug, pass the suite), multiple models, multiple runs per task,
and any head-to-head with Claude Code or Codex. Freehand's paper reports it beat first-party harnesses on five
benchmarks with frontier models; flash keeps Freehand's prompt, tool and loop, so it should inherit that, but we
have not shown it.

## Feature comparison

✅ has it · ◐ partly · ✗ no. Columns other than flash and Freehand come from those projects' public documentation
and may be out of date; slash-command counts are approximate.

| | flash | Freehand | Claude Code | Codex CLI | Gemini CLI | OpenCode | Aider |
|---|---|---|---|---|---|---|---|
| Language | Rust | Python | TypeScript | Rust | TypeScript | TS/Go | Python |
| Open source | ✅ | ✅ | ✗ | ✅ | ✅ | ✅ | ✅ |
| Tools given to the model | bash only | bash only | many | shell + patch | many | many | edit formats |
| Model edits its own context | ✅ | ✅ | ✗ | ✗ | ✗ | ✗ | ✗ |
| Compaction | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ◐ |
| Providers | Anthropic, any Chat-compatible | + Responses, Copilot, Vertex | Anthropic (+ Bedrock, Vertex) | OpenAI (+ compatible) | Google | many | many |
| Sign-in (OAuth, plans) | ✗ | ✅ | ✅ | ✅ | ✅ | ✅ | ✗ |
| Permission prompts | ✅ | ✗ | ✅ | ✅ | ✅ | ✅ | ◐ |
| OS sandbox | ✅ (opt-in) | ✗ | ✅ | ✅ (default) | ◐ | ✗ | ✗ |
| Undo / rewind | ✅ | ✅ | ✅ | ◐ | ◐ | ✅ | ✅ (git) |
| Subagents | ✅ (open them live) | ✗ | ✅ | ◐ | ◐ | ✅ | ✗ |
| MCP | ✅ (via bash) | ✅ (via bash) | ✅ | ✅ | ✅ | ✅ | ✗ |
| Skills, AGENTS.md, hooks | ✅ | ✅ | ✅ | ◐ | ◐ | ◐ | ◐ |
| Editor protocol (ACP) | ✅ | ✅ | ◐ | ◐ | ✅ | ✗ | ✗ |
| Browser interface | ✅ | ✅ | ◐ | ✗ | ✗ | ◐ | ◐ |
| Interface | live area under scrolling output | full-screen | inline + full-screen | inline (ratatui) | full-screen | full-screen | line chat |
| Slash commands | ~45 | 27 | ~100 | ~20 | ~30 | ~20 | ~40 |
| Windows | ✗ | ✗ (WSL) | ✅ | ✅ | ✅ | ✅ | ✅ |
| Memory per agent (measured) | ~10 MB | ~58 MB | not measured | not measured | not measured | not measured | not measured |
| Users, history, CI | none yet | small | very large | large | large | large | large |

## Scores (1 to 5)

| Area | Score | Why |
|---|---|---|
| Core agent design | 4 | Freehand's proven minimal loop and model-managed context; beat Freehand on our test; unproven on coding tasks |
| Cost and speed | 4 | fewer turns than Freehand in round 2; cheap context assembly; chore model for summaries |
| Footprint | 5 | one static binary, 5 ms start, ~10 MB per agent |
| Safety | 3.5 | permission modes, deletes from scripts caught, OS sandbox; the sandbox is off by default, unlike Codex |
| Interface | 3.5 | live activity and subagent rows, menus, approvals in place; not a full-screen app; Shift+Enter depends on the terminal |
| Extensibility | 4 | MCP, skills, hooks, subagents, ACP, web; no plugin system |
| Providers and sign-in | 2.5 | Anthropic and any Chat-compatible service; no Responses API, no OAuth or saved keys |
| Maturity | 1.5 | days old, one developer, 18 unit tests plus manual end-to-end runs, no CI, no releases, no users |

## Where flash is ahead

1. **The model manages its own context.** Only Freehand and flash let the model edit its transcript; the benchmark
   suggests this, with the right first-message context, keeps turn counts low.
2. **Footprint.** Smaller and faster to start than Freehand by a wide margin (the others were not measured); good for running many agents at once.
3. **Subagents you can step into.** Helpers run in parallel with read-only access by default, their cost rolls up
   into the parent, and you can open a running one, watch it and message it.
4. **Safety without giving up the minimal design.** Freehand's bash-only agent plus approvals and a sandbox.

## Where flash is behind

1. **Proof.** No coding benchmark, no comparison with Claude Code or Codex, one model tested.
2. **Providers and sign-in.** No OpenAI Responses API, no ChatGPT or Copilot sign-in, keys only from the environment.
3. **Maturity.** No CI, no release builds, no Windows, little real-world use; expect rough edges.
4. **Interface depth.** Claude Code and Codex have years of polish: full-screen modes, image paste from the
   clipboard, richer diff views, mouse support.

## What would move it furthest

1. A coding benchmark with tests (about 10 real tasks, 3 runs each) against Freehand, Claude Code and Codex.
2. CI (build, unit tests, a mock-API end-to-end run) and release binaries.
3. The OpenAI Responses provider and saved keys.
4. Sandbox on by default once it has been used on real projects for a while.
