# flash and Claude Code

How flash compares with Claude Code on the same model, repository and tasks, as of December 2026 (flash 0.1.0).
Everything on this page was measured. Each task was run once per harness.

## Setup

- **Model:** `claude-opus-5-5` at medium effort for both. flash reached it through an OpenAI-compatible gateway;
  Claude Code connected to Anthropic directly.
- **Repository:** a small Python ML project (about 500 lines: CLI, cross-validation, submission upload). Each harness
  got its own clean copy, with no access code, so nothing could reach the real upload service.
- **Unattended runs:** flash ran with `-p --permissions auto --sandbox workspace-write --no-network`. Claude Code ran
  with `-p --permission-mode acceptEdits` and an allowlist of read and edit tools, Python, and read-only git commands.
  A blocked command is denied automatically in headless mode, so it never waits for a person.
- **Grading:**
  - Questions were checked against known answers.
  - Coding tasks were checked with hidden tests that neither harness saw.
- **Cost:** Claude Code reports its cost. Its numbers fit these per-million-token rates exactly: cache read $0.20,
  cache write $8, output $20. flash's gateway reports no cost, so flash's tokens are priced at the same rates. Its
  uncached input is shown as a range, from plain input to cache write.

## Round 1: questions and a small feature

Three questions about the code (which checks block a submission, how the leak-free cross-validation works, and which
files `resubmit --top 3` uploads in what order), then one task: add a `leaderboard` command with unit tests.

| | flash | Claude Code |
|---|---|---|
| Wall time | **89 s** | 232 s |
| Turns | **17** | 28 |
| Input tokens | **90k** (66 % cached) | 695k (83 % cached) |
| Output tokens | **9.2k** | 10.7k |
| Cost | **$0.32–0.44** | $1.29 |
| Answers correct | 3/3 | 3/3 (one minor slip in a side detail) |
| Hidden tests | 4/4 | 4/4 |

## Round 2: two hard tasks in one session

1. **Bug hunt.** Four bugs were planted across three files, and only the symptoms were described. The harness had to
   find each root cause, fix it, and add regression tests.
2. **Refactor and feature**, continuing the same session:
   - move all log reading into one module that tolerates malformed lines;
   - add the `leaderboard` command;
   - add `status --json`;
   - add tests.

| | flash | Claude Code |
|---|---|---|
| Task 1 time | **46 s** | 659 s (5 commands denied) |
| Task 2 time | **91 s** | 95 s (nothing denied) |
| Turns | **14** | 36 |
| Input tokens | **220k** (85 % cached) | 1.06M (95 % cached) |
| Output tokens | **15.7k** | 18.2k |
| Cost | **$0.48–0.62** | $1.01 |
| Hidden tests | 14/14 | 14/14 |
| Own tests written | 23 | 26 |

Both harnesses found the same four root causes and made the same four-line fix.

## What the numbers show

1. **Quality was equal.** Both passed every hidden test and got every answer right. These tasks didn't separate them.
2. **Tokens: flash sends 3–8× fewer.** Claude Code starts each run with about 25–38k tokens of system prompt and tool
   definitions. flash starts with about 2k, and it needs fewer turns.
3. **Cost: flash is 1.6–4× cheaper.** The gap shrinks on longer tasks. Claude Code's extra context is mostly billed at
   the cheap cache-read rate, and output tokens, which both harnesses produce in similar amounts, become most of the
   bill.
4. **Speed is close when nothing is blocked.** flash was 4–24 % faster on the unblocked runs. The large gaps (4× and
   14×) came from Claude Code's allowlist: every denied command cost it extra turns spent finding a workaround. flash's
   sandbox let every command run, inside the working folder only.

## Found during the benchmark

Through the gateway, flash sent no output limit, so the gateway's default of 4,096 tokens cut off a long tool call.
The partial call was saved with empty arguments, and every later request in that session failed with HTTP 400.

Both problems are fixed:
- Claude models reached through a gateway now get the same output limit as the native Anthropic provider.
- A cut-off tool call is now reported to the model as not run, and saved as valid JSON.
- Sessions saved before the fix are repaired when sent.

Round 2 above was run after the fix.

## Limits of this comparison

- One run per task. Timing varies between runs, so treat speed differences under about 25 % as noise.
- One model, one small repository, six tasks.
- Different network paths: gateway for flash, direct for Claude Code.
- Claude Code ran with its user's plugins and hooks loaded, which adds to its context. A clean `--bare` run was not
  measured.
