# flash and Freehand

flash is a Rust port of [Freehand](https://github.com/microsoft/FreeHand). It keeps Freehand's prompt, bash tool
and loop, and adds safety, subagents and a richer chat. This page compares the two, as of December 2026 (flash
0.1.0). "Measured" means we ran it; the rest comes from the code of both projects.

## What was measured

**Benchmark** (same model `DeepSeek-V4.1-Flash-1017`, effort high, same repository `gemini-cli-exp`, 10 read-only
questions from simple to tricky, one run each):

| | Freehand | flash |
|---|---|---|
| Turns | 98 | **86** |
| Input tokens | 1.21M | **1.11M** |
| Cost (list price) | $0.0446 | **$0.0430** |
| Wall time | 405 s | **356 s** |
| Answer quality | equal | equal |

Freehand's results varied by about ±5 % between runs, so the cost difference is within noise. The gap in turns and
time is clearer.

**Footprint** (same task, 3 runs each):

| | Freehand | flash |
|---|---|---|
| Startup | 72 ms | 5 ms |
| Peak memory (the harness itself) | ~58 MB | ~10 MB |
| Harness CPU per task | 0.33 s | 0.06–0.15 s |

Model latency dominates wall time, so footprint matters most when running many agents in parallel, in small
containers, or in scripts.

**Not measured yet:** coding tasks with tests, more than one model, and several runs per task.

## Features

✅ has it · ◐ partly · ✗ no

| | flash | Freehand |
|---|---|---|
| Language | Rust | Python |
| Tools given to the model | bash only | bash only |
| Model edits its own context | ✅ | ✅ |
| Compaction | ✅ | ✅ |
| Providers | Anthropic, any OpenAI-compatible Chat API | Anthropic, Chat, Responses, Copilot, Vertex |
| Sign-in (OAuth) | ✗ | ✅ |
| Saved API keys | ✅ | ✅ |
| Backup model when the main one fails | ✅ | ✗ |
| Permission prompts | ✅ | ✗ |
| OS sandbox | ✅ (opt-in) | ✗ (container advised) |
| Undo / rewind | ✅ | ✅ |
| Subagents | ✅ (open them live) | ✗ |
| Cheaper model for chores | ✅ | ✗ |
| MCP (via bash) | ✅ | ✅ |
| Skills, AGENTS.md, hooks | ✅ | ✅ |
| Editor protocol (ACP) | ✅ | ✅ |
| Browser interface | ✅ | ✅ |
| Desktop app | ✗ | ✅ |
| Chat interface | live area under scrolling output | full-screen |
| Slash commands | ~45 | 27 |
| Windows | ✗ | ✗ (WSL) |

Both share the same prompt, bash tool, transcript format, status line, compaction, context block, session layout,
snapshots, hooks, MCP, skills, ACP, web interface and trace.

## Where flash is ahead

1. **Speed and footprint.** 5 ms startup and ~10 MB per agent, against 72 ms and ~58 MB.
2. **Fewer turns** on the benchmark above, with the same answer quality.
3. **Safety.** Permission prompts and an OS sandbox, while keeping the bash-only design.
4. **Subagents.** Helpers run in parallel, read-only by default, their cost rolls up into the parent, and you can
   open a running one and message it.

## Where Freehand is ahead

1. **Providers and sign-in.** The OpenAI Responses API, and ChatGPT, Copilot and Vertex sign-in.
2. **Proof.** Freehand's paper reports results on five benchmarks. flash keeps the same core, so it should inherit
   them, but this has not been shown yet.
3. **Maturity.** flash is days old, with one developer and no releases yet.
4. **Desktop app.** flash has only the terminal and the browser.

## Next steps

1. A coding benchmark with tests (about 10 real tasks, 3 runs each) against Freehand.
2. Release binaries.
3. The OpenAI Responses provider.
4. Sandbox on by default once it has been used on real projects.
