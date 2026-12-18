"""Run flash, the coding agent, from Python: no terminal, no chat, just a task in and a result out.

The SDK starts the `flash` binary with `--json` and reads its events. The binary stays in charge of the loop, the
bash tool, permissions, the sandbox, MCP servers and helpers (the model reaches the last two by running the binary
again), so a run here is exactly a `flash -p` run.

Two ways in: `run`/`stream` below (flash's own events and result), or the `Flash` class, which has the same shape
as the Codex SDK (openai-codex) so code written for Codex moves over by changing the import:

    from flash_agent_sdk import Flash

    with Flash() as flash:
        thread = flash.thread_start(cwd="/repo", sandbox=Sandbox.workspace_write)
        print(thread.run("fix the failing test").final_response)

The simple way:

    from flash_agent_sdk import run, stream

    result = run("fix the failing test", workdir="/repo", permissions="yolo", sandbox="workspace-write")
    print(result.status, result.summary, result.files_changed)

    for event in stream("explain main.rs", workdir="/repo"):
        if event["type"] == "text":
            print(event["delta"], end="")
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import threading
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, Iterator, List, Optional

from ._common import FlashError, find_binary
from ._threads import (
    AgentMessageThreadItem,
    ApprovalMode,
    AsyncFlash,
    AsyncThread,
    AsyncTurnHandle,
    CommandExecutionThreadItem,
    FileChangeThreadItem,
    Flash,
    FlashConfig,
    ImageInput,
    LocalImageInput,
    Notification,
    ReasoningThreadItem,
    Sandbox,
    TextInput,
    Thread,
    ThreadTokenUsage,
    TokenUsageBreakdown,
    TurnError,
    TurnHandle,
    TurnResult,
    TurnStatus,
)

__all__ = [
    "run", "stream", "Result", "FlashError",
    "Flash", "AsyncFlash", "FlashConfig", "Sandbox", "ApprovalMode", "Thread", "AsyncThread", "TurnHandle",
    "AsyncTurnHandle", "TurnResult", "TurnStatus", "TurnError", "ThreadTokenUsage", "TokenUsageBreakdown",
    "Notification", "TextInput", "ImageInput", "LocalImageInput", "AgentMessageThreadItem", "ReasoningThreadItem",
    "CommandExecutionThreadItem", "FileChangeThreadItem",
]
__version__ = "0.1.0"


@dataclass
class Result:
    """How a run ended: flash's last `--json` line."""

    status: str  # done | error | context_full | stopped_max_turns | stopped_max_cost | stopped_refusal | interrupted
    exit_code: int  # 0 done, 1 error, 2 stopped by a limit, 130 interrupted
    summary: str  # the model's final answer (or what went wrong)
    session: str  # the session folder: pass it as `resume=` to continue
    turns: int = 0
    input_tokens: int = 0
    cached_tokens: int = 0
    output_tokens: int = 0
    cost_usd: Optional[float] = None  # None when the service does not report a cost
    duration_s: float = 0.0
    files_changed: List[Dict[str, str]] = field(default_factory=list)  # [{"status": "A"|"M"|"D", "path": ...}]
    events: List[Dict[str, Any]] = field(default_factory=list)  # every event before the result, in order
    stderr: str = ""

    @property
    def ok(self) -> bool:
        return self.status == "done"

    @classmethod
    def from_event(cls, e: Dict[str, Any], events: List[Dict[str, Any]], stderr: str) -> "Result":
        known = {k: e[k] for k in cls.__dataclass_fields__ if k in e and k not in ("events", "stderr")}
        return cls(**known, events=events, stderr=stderr)


def _argv(
    task: Optional[str],
    *,
    binary: Optional[str],
    model: Optional[str],
    provider: Optional[str],
    api_base: Optional[str],
    api_key_env: Optional[str],
    effort: Optional[str],
    workdir: Optional[str],
    permissions: Optional[str],
    sandbox: Optional[str],
    network: Optional[bool],
    max_turns: Optional[int],
    max_cost: Optional[float],
    session_dir: Optional[str],
    resume: Optional[str],
    settings: Optional[Dict[str, Any]],
) -> List[str]:
    argv = [find_binary(binary), "--json"]
    flags = [("--model", model), ("--provider", provider), ("--api-base", api_base), ("--api-key-env", api_key_env),
             ("--effort", effort), ("--workdir", workdir), ("--permissions", permissions), ("--sandbox", sandbox),
             ("--max-turns", max_turns), ("--max-cost", max_cost), ("--session-dir", session_dir), ("--resume", resume)]
    for flag, value in flags:
        if value is not None:
            argv += [flag, str(value)]
    if network is False:
        argv.append("--no-network")
    for key, value in (settings or {}).items():
        argv += ["--set", f"{key}={json.dumps(value)}"]
    if task is not None:
        argv += ["-p", "-"]  # the task goes in on stdin: any length, any first character
    return argv


def stream(
    task: Optional[str],
    *,
    binary: Optional[str] = None,
    model: Optional[str] = None,
    provider: Optional[str] = None,
    api_base: Optional[str] = None,
    api_key_env: Optional[str] = None,
    effort: Optional[str] = None,
    workdir: Optional[str] = None,
    permissions: Optional[str] = None,
    sandbox: Optional[str] = None,
    network: Optional[bool] = None,
    max_turns: Optional[int] = None,
    max_cost: Optional[float] = None,
    session_dir: Optional[str] = None,
    resume: Optional[str] = None,
    settings: Optional[Dict[str, Any]] = None,
    flash_home: Optional[str] = None,
    env: Optional[Dict[str, str]] = None,
) -> Iterator[Dict[str, Any]]:
    """Run `task` and yield flash's events as dicts, in order. The last one has type "result".

    Stopping early (`break`, or closing the generator) interrupts the run the way Ctrl+C does: the session is
    saved and can be continued with `resume=`.

    `task` may be None with `resume=` to continue a stopped session. `settings` sets any other setting for the run
    (`{"backup_model": "x", "compaction": {...}}`). `flash_home` replaces ~/.flash: its config.json holds MCP
    servers, hooks and defaults, and new sessions are saved under it. `env` adds to the environment (API keys).
    """
    argv = _argv(task, binary=binary, model=model, provider=provider, api_base=api_base, api_key_env=api_key_env,
                 effort=effort, workdir=workdir, permissions=permissions, sandbox=sandbox, network=network,
                 max_turns=max_turns, max_cost=max_cost, session_dir=session_dir, resume=resume, settings=settings)
    child_env = dict(os.environ)
    child_env.update(env or {})
    if flash_home is not None:
        child_env["FLASH_HOME"] = str(flash_home)
    try:
        proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                env=child_env, text=True, encoding="utf-8", bufsize=1)
    except OSError as e:
        raise FlashError(f"could not start {argv[0]}: {e}") from e
    stderr: List[str] = []
    reader = threading.Thread(target=lambda: stderr.extend(proc.stderr), daemon=True)  # type: ignore[arg-type]
    reader.start()
    assert proc.stdin is not None and proc.stdout is not None
    try:
        proc.stdin.write(task or "")
        proc.stdin.close()
    except BrokenPipeError:
        pass
    got_result = False
    try:
        for line in proc.stdout:
            line = line.strip()
            if not line:
                continue
            event = json.loads(line)
            if event.get("type") == "result":
                got_result = True
                event["stderr"] = "".join(stderr)
            yield event
        code = proc.wait()
        reader.join(timeout=5)
        if not got_result:
            text = "".join(stderr).strip()
            raise FlashError(text or f"flash exited with code {code} and no result", exit_code=code, stderr=text)
    finally:
        if proc.poll() is None:  # the caller stopped early: interrupt like Ctrl+C, then make sure it ends
            proc.send_signal(signal.SIGINT)
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        reader.join(timeout=5)
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None:
                pipe.close()


def run(task: Optional[str], *, on_event: Optional[Callable[[Dict[str, Any]], None]] = None, **options: Any) -> Result:
    """Run `task` to the end and return its `Result`. `on_event` sees each event as it arrives.

    A run that fails (a rejected key, a limit reached) is a Result with that status, not an exception; FlashError
    means flash could not run at all. Options are those of `stream`.
    """
    events: List[Dict[str, Any]] = []
    for event in stream(task, **options):
        if event.get("type") == "result":
            return Result.from_event(event, events, event.get("stderr", ""))
        events.append(event)
        if on_event is not None:
            on_event(event)
    raise FlashError("flash ended without a result")  # stream raises first; kept for type checkers
