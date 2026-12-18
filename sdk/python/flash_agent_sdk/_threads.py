"""The Codex-shaped way in: the classes, options, events and results of the Codex Python SDK (openai-codex), so code
written for it moves over by changing the import.

    from flash_agent_sdk import Flash, Sandbox

    with Flash() as flash:
        thread = flash.thread_start(cwd="/repo", sandbox=Sandbox.workspace_write)
        result = thread.run("fix the failing test")
        print(result.final_response, result.usage.last.output_tokens, result.flash["cost_usd"])

Everything here is translation: each turn is one `flash --json` run (the first makes the session, later ones resume
it), and flash's events are reshaped into Codex's notifications and items. flash itself is unchanged.
"""

from __future__ import annotations

import asyncio
import json
import os
import queue
import re
import secrets
import signal
import subprocess
import threading
import time
from dataclasses import dataclass, field
from enum import Enum
from typing import Any, AsyncIterator, Dict, Iterator, List, Mapping, Optional, Sequence, Tuple, Union

from ._common import FlashError, find_binary

_KEY_ENV = "FLASH_SDK_API_KEY"  # where an API key given in code reaches flash
_EFFORT = {"minimal": "low", "low": "low", "medium": "medium", "high": "high", "xhigh": "xhigh", "max": "max",
           "ultra": "max", "persistent": "max", "none": "none"}
_CHANGE = {"A": "add", "M": "update", "D": "delete"}
_TRAILER = re.compile(r"\n?\[(exit -?\d+, [\d.]+s|killed after \d+s timeout)\]$")


# ---- the public values and types, named as in the Codex SDK ------------------------------------------------------


class Sandbox(str, Enum):
    """What commands may touch: read files only, write inside the work folder, or no limits."""

    read_only = "read-only"
    workspace_write = "workspace-write"
    full_access = "full-access"


class ApprovalMode(str, Enum):
    """`deny_all`: never ask, run commands as they come (inside the sandbox when one is set).
    `auto_review`: flash's normal mode: a reviewer model decides on risky commands, and refuses what it cannot clear."""

    deny_all = "deny_all"
    auto_review = "auto_review"


class TurnStatus(Enum):
    completed = "completed"
    interrupted = "interrupted"
    failed = "failed"
    in_progress = "inProgress"


class CommandExecutionStatus(Enum):
    in_progress = "inProgress"
    completed = "completed"
    failed = "failed"
    declined = "declined"


class PatchApplyStatus(Enum):
    in_progress = "inProgress"
    completed = "completed"
    failed = "failed"
    declined = "declined"


@dataclass
class FlashConfig:
    """How to start flash (Codex's CodexConfig, plus flash's own)."""

    flash_bin: Optional[str] = None  # default: FLASH_BIN, then `flash` on PATH
    config_overrides: Tuple[str, ...] = ()  # raw KEY=VALUE settings (flash's --set)
    cwd: Optional[str] = None  # the default working folder for threads
    env: Optional[Dict[str, str]] = None  # added to the environment
    flash_home: Optional[str] = None  # flash's own: replaces ~/.flash (settings, MCP servers, sessions)
    provider: Optional[str] = None  # flash's own: anthropic | openai-chat
    api_base: Optional[str] = None  # flash's own: the API base URL
    api_key_env: Optional[str] = None  # flash's own: the environment variable holding the API key


@dataclass
class TextInput:
    text: str
    type: str = "text"


@dataclass
class ImageInput:
    url: str
    type: str = "image"


@dataclass
class LocalImageInput:
    path: str
    type: str = "localImage"


Input = Union[TextInput, ImageInput, LocalImageInput]
RunInput = Union[str, Input, Sequence[Input]]


class _Item:
    @property
    def root(self) -> "_Item":  # Codex items are wrapped; code that unwraps with `.root` keeps working
        return self


@dataclass
class AgentMessageThreadItem(_Item):
    id: str
    text: str
    phase: Optional[str] = None
    type: str = "agentMessage"


@dataclass
class ReasoningThreadItem(_Item):
    id: str
    summary: List[str] = field(default_factory=list)
    content: List[str] = field(default_factory=list)
    type: str = "reasoning"


@dataclass
class CommandExecutionThreadItem(_Item):
    id: str
    command: str
    status: CommandExecutionStatus
    aggregated_output: Optional[str] = None
    exit_code: Optional[int] = None
    duration_ms: Optional[int] = None
    cwd: Optional[str] = None
    type: str = "commandExecution"


@dataclass
class PatchChangeKind:
    type: str  # add | delete | update

    @property
    def root(self) -> "PatchChangeKind":
        return self


@dataclass
class FileUpdateChange:
    path: str
    kind: PatchChangeKind
    diff: str = ""


@dataclass
class FileChangeThreadItem(_Item):
    id: str
    changes: List[FileUpdateChange]
    status: PatchApplyStatus
    type: str = "fileChange"


ThreadItem = Union[AgentMessageThreadItem, ReasoningThreadItem, CommandExecutionThreadItem, FileChangeThreadItem]


@dataclass
class TokenUsageBreakdown:
    input_tokens: int = 0
    cached_input_tokens: int = 0
    output_tokens: int = 0
    reasoning_output_tokens: int = 0
    cache_write_input_tokens: int = 0
    total_tokens: int = 0


@dataclass
class ThreadTokenUsage:
    total: TokenUsageBreakdown  # the whole thread so far
    last: TokenUsageBreakdown  # this turn
    model_context_window: Optional[int] = None


@dataclass
class TurnError:
    message: str


@dataclass
class Turn:
    id: str
    status: TurnStatus
    error: Optional[TurnError] = None
    started_at: Optional[int] = None
    completed_at: Optional[int] = None
    duration_ms: Optional[int] = None


@dataclass
class TurnStartedNotification:
    thread_id: str
    turn: Turn


@dataclass
class ItemStartedNotification:
    thread_id: str
    turn_id: str
    item: ThreadItem


@dataclass
class ItemCompletedNotification:
    thread_id: str
    turn_id: str
    item: ThreadItem


@dataclass
class AgentMessageDeltaNotification:
    thread_id: str
    turn_id: str
    item_id: str
    delta: str


@dataclass
class ThreadTokenUsageUpdatedNotification:
    thread_id: str
    turn_id: str
    token_usage: ThreadTokenUsage


@dataclass
class TurnCompletedNotification:
    thread_id: str
    turn: Turn
    flash: Dict[str, Any] = field(default_factory=dict)  # flash's own: see TurnResult.flash


@dataclass
class Notification:
    """One event of a turn: `method` names it as Codex does ("item/completed", "turn/completed", ...)."""

    method: str
    payload: Any


@dataclass
class TurnResult:
    """A finished turn, as Codex's `run()` returns it, plus `flash`: status, session folder, files changed, and the
    turn's cost in US dollars (None when the service does not report it)."""

    id: str
    status: TurnStatus
    error: Optional[TurnError]
    started_at: Optional[int]
    completed_at: Optional[int]
    duration_ms: Optional[int]
    final_response: Optional[str]
    items: List[ThreadItem]
    usage: Optional[ThreadTokenUsage]
    flash: Dict[str, Any] = field(default_factory=dict)


# ---- the client -----------------------------------------------------------------------------------------------------


class Flash:
    """The entry point, like Codex: start a thread, or resume one by its id."""

    def __init__(self, config: Optional[FlashConfig] = None):
        self.config = config or FlashConfig()
        self._api_key: Optional[str] = None

    def __enter__(self) -> "Flash":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    def close(self) -> None:
        """Nothing to shut down: each turn is its own flash run."""

    def login_api_key(self, api_key: str) -> None:
        """Use this API key for the runs of this client."""
        self._api_key = api_key

    def thread_start(
        self,
        *,
        approval_mode: Optional[ApprovalMode] = None,
        base_instructions: Optional[str] = None,
        config: Optional[Dict[str, Any]] = None,
        cwd: Optional[str] = None,
        developer_instructions: Optional[str] = None,
        model: Optional[str] = None,
        model_provider: Optional[str] = None,
        sandbox: Optional[Sandbox] = None,
        effort: Optional[str] = None,
        network: Optional[bool] = None,
        max_turns: Optional[int] = None,
        max_cost: Optional[float] = None,
        **codex_only: Any,
    ) -> "Thread":
        """Start a new thread. `effort`, `network`, `max_turns` and `max_cost` are flash's own. Codex options flash
        has no use for (personality, service_tier, ephemeral, ...) are accepted and ignored."""
        settings = _settings(config=config, cwd=cwd or self.config.cwd, model=model, provider=model_provider,
                             sandbox=sandbox, approval_mode=approval_mode, effort=effort, network=network,
                             max_turns=max_turns, max_cost=max_cost)
        instructions = "\n\n".join(x for x in (base_instructions, developer_instructions) if x)
        return Thread(self, _new_session_id(), settings, new=True, instructions=instructions)

    def thread_resume(
        self,
        thread_id: str,
        *,
        approval_mode: Optional[ApprovalMode] = None,
        config: Optional[Dict[str, Any]] = None,
        cwd: Optional[str] = None,
        model: Optional[str] = None,
        model_provider: Optional[str] = None,
        sandbox: Optional[Sandbox] = None,
        effort: Optional[str] = None,
        network: Optional[bool] = None,
        max_turns: Optional[int] = None,
        max_cost: Optional[float] = None,
        **codex_only: Any,
    ) -> "Thread":
        """Continue a thread by its id (as `thread.id` gave it: a flash session id) or a session folder."""
        settings = _settings(config=config, cwd=cwd or self.config.cwd, model=model, provider=model_provider,
                             sandbox=sandbox, approval_mode=approval_mode, effort=effort, network=network,
                             max_turns=max_turns, max_cost=max_cost)
        return Thread(self, thread_id, settings, new=False, instructions="")

    # the environment and home for a run
    def _env(self) -> Dict[str, str]:
        env = dict(os.environ)
        env.update(self.config.env or {})
        if self._api_key:
            env[_KEY_ENV] = self._api_key
        if self.config.flash_home is not None:
            env["FLASH_HOME"] = str(self.config.flash_home)
        if not env.get("FLASH_HOME") and not env.get("HOME"):
            env["FLASH_HOME"] = os.path.join(os.path.expanduser("~"), ".flash")
        return env

    def _home(self, env: Mapping[str, str]) -> str:
        return env.get("FLASH_HOME") or os.path.join(env.get("HOME") or os.path.expanduser("~"), ".flash")


class Thread:
    """A conversation: each `run` (or `turn`) continues from the last."""

    def __init__(self, client: Flash, thread_id: str, settings: Dict[str, Any], *, new: bool, instructions: str):
        self._client = client
        self.id = thread_id
        self._settings = settings
        self._new = new
        self._instructions = instructions
        self._dir: Optional[str] = None
        self._totals: Optional[Dict[str, Any]] = None
        self._turns = 0
        self._lock = threading.Lock()  # one turn at a time

    def run(self, input: RunInput, **options: Any) -> TurnResult:
        """Run a turn to its end and return its result. Raises RuntimeError with the reason when it fails."""
        return self.turn(input, **options).run()

    def turn(
        self,
        input: RunInput,
        *,
        approval_mode: Optional[ApprovalMode] = None,
        cwd: Optional[str] = None,
        effort: Optional[str] = None,
        model: Optional[str] = None,
        output_schema: Optional[Dict[str, Any]] = None,
        sandbox: Optional[Sandbox] = None,
        **codex_only: Any,
    ) -> "TurnHandle":
        """Start a turn now and return its handle: `stream()` its events, `interrupt()` it, or `run()` it to the end.
        Options given here stay for later turns too, as in Codex; `output_schema` is for this turn only."""
        prompt = _prompt_of(input)
        changes = _settings(cwd=cwd, model=model, sandbox=sandbox, approval_mode=approval_mode, effort=effort)
        self._settings.update({k: v for k, v in changes.items() if v is not None and k != "config"})
        self._turns += 1
        return TurnHandle(self, f"turn_{self._turns}", prompt, output_schema)

    # One turn's notifications. Runs on the handle's worker thread.
    def _events(self, turn_id: str, prompt: str, schema: Optional[Dict[str, Any]], control: "_Control") -> Iterator[Notification]:
        with self._lock:
            yield from self._events_locked(turn_id, prompt, schema, control)

    def _events_locked(self, turn_id: str, prompt: str, schema: Optional[Dict[str, Any]], control: "_Control") -> Iterator[Notification]:
        env = self._client._env()
        home = self._client._home(env)
        if self._totals is None:
            if self._new:
                self._dir = os.path.join(home, "sessions", self.id)
            else:
                found = [d for d in (self.id, os.path.join(home, "sessions", self.id)) if os.path.isabs(d) and os.path.isdir(d)]
                self._dir = found[0] if found else None
            self._totals = _read_totals(self._dir)
        started = time.time()
        yield Notification("turn/started", TurnStartedNotification(self.id, Turn(turn_id, TurnStatus.in_progress, started_at=int(started))))

        message = prompt
        if self._instructions and self._new and not os.path.isdir(self._dir or ""):
            message = f"<instructions>\n{self._instructions}\n</instructions>\n\n{prompt}"
        if schema is not None:
            message += _schema_note(schema)
        items = _Translator(self.id, turn_id, schema)
        changed: Dict[str, str] = {}
        result: Dict[str, Any] = {}
        for attempt in range(2):
            result = yield from self._exec(message, items, env, control)
            for f in result.get("files_changed") or []:
                changed.setdefault(f["path"], f["status"])
            if schema is None or result["status"] != "done" or items.answer_fits or control.interrupted:
                break
            message = ("Your last reply was not a JSON value of that shape. Reply again with only the JSON value: "
                       "no other words, no code fences.")
        if changed:
            changes = [FileUpdateChange(path, PatchChangeKind(_CHANGE.get(s, "update"))) for path, s in changed.items()]
            yield items.completed(FileChangeThreadItem(items.next_id(), changes, PatchApplyStatus.completed))

        before = self._totals
        now = {k: result.get(k, before[k]) for k in ("input_tokens", "cached_tokens", "output_tokens", "cost_usd")}
        self._totals = now
        total = _breakdown(now["input_tokens"], now["cached_tokens"], now["output_tokens"])
        last = _breakdown(now["input_tokens"] - before["input_tokens"], now["cached_tokens"] - before["cached_tokens"],
                          now["output_tokens"] - before["output_tokens"])
        yield Notification("thread/tokenUsage/updated", ThreadTokenUsageUpdatedNotification(self.id, turn_id, ThreadTokenUsage(total, last)))

        status = result["status"]
        error = None
        if control.interrupted or status == "interrupted":
            state = TurnStatus.interrupted
        elif status == "done" and (schema is None or items.answer_fits):
            state = TurnStatus.completed
        else:
            state = TurnStatus.failed
            why = ("the answer was not JSON of the requested shape" if status == "done"
                   else result.get("summary") or "flash reported an error" if status == "error"
                   else status.replace("_", " ") + (f": {result['summary']}" if result.get("summary") else ""))
            error = TurnError(why)
        ended = time.time()
        cost = None if now["cost_usd"] is None or before["cost_usd"] is None else round(now["cost_usd"] - before["cost_usd"], 6)
        flash = {"status": "interrupted" if control.interrupted else status, "session": result.get("session") or self._dir,
                 "files_changed": [{"status": s, "path": p} for p, s in changed.items()], "cost_usd": cost,
                 "total_cost_usd": now["cost_usd"], "duration_s": round(ended - started, 1)}
        turn = Turn(turn_id, state, error, int(started), int(ended), int((ended - started) * 1000))
        yield Notification("turn/completed", TurnCompletedNotification(self.id, turn, flash))

    # One `flash --json` run: yields notifications for what happened and returns flash's result.
    def _exec(self, message: str, items: "_Translator", env: Dict[str, str], control: "_Control") -> Iterator[Notification]:
        argv = [find_binary(self._client.config.flash_bin, env)] + self._args()
        if self._dir and os.path.isdir(self._dir):
            argv += ["--resume", self._dir]
        elif self._dir:
            argv += ["--session-dir", self._dir]
        else:
            argv += ["--resume", self.id]
        argv += ["-p", "-"]
        if control.interrupted:
            return {"status": "interrupted"}
        try:
            proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
                                    cwd=self._client.config.cwd, text=True, encoding="utf-8", bufsize=1)
        except OSError as e:
            raise FlashError(f"could not start {argv[0]}: {e}") from e
        control.proc = proc
        if control.interrupted:  # interrupt() came while it was starting
            proc.send_signal(signal.SIGINT)
        stderr: List[str] = []
        reader = threading.Thread(target=lambda: stderr.extend(proc.stderr), daemon=True)  # type: ignore[arg-type]
        reader.start()
        assert proc.stdin is not None and proc.stdout is not None
        try:
            proc.stdin.write(message)
            proc.stdin.close()
        except BrokenPipeError:
            pass
        result: Optional[Dict[str, Any]] = None
        try:
            for line in proc.stdout:
                if not line.strip():
                    continue
                event = json.loads(line)
                if event.get("type") == "result":
                    result = event
                    if self._dir is None:
                        self._dir = event.get("session")
                yield from items.feed(event)
            code = proc.wait()
            reader.join(timeout=5)
            if result is None:
                if control.interrupted:  # stopped before flash could write its result
                    return {"status": "interrupted"}
                text = "".join(stderr).strip()
                raise FlashError(text or f"flash exited with code {code} and no result", exit_code=code, stderr=text)
            return result
        finally:
            control.proc = None
            if proc.poll() is None:  # stopped early: interrupt like Ctrl+C, then make sure it ends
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

    # flash's flags for the settings: config first, so the thread's own options win over it.
    def _args(self) -> List[str]:
        c = self._client.config
        s = self._settings
        args = ["--json"]
        config = s.get("config") or {}
        for key, value in config.items():
            if key == "model_reasoning_effort":
                args += ["--effort", _EFFORT.get(str(_value(value)), str(_value(value)))]
            elif key == "model":
                args += ["--model", str(value)]
            else:
                args += ["--set", f"{key}={json.dumps(value)}"]
        for raw in c.config_overrides:
            args += ["--set", raw]
        if c.api_base:
            args += ["--api-base", c.api_base]
        provider = s.get("provider") if s.get("provider") in ("anthropic", "openai-chat") else c.provider
        if provider:
            args += ["--provider", provider]
        if self._client._api_key:
            args += ["--api-key-env", _KEY_ENV]
        elif c.api_key_env:
            args += ["--api-key-env", c.api_key_env]
        if s.get("model"):
            args += ["--model", s["model"]]
        if s.get("cwd"):
            args += ["--workdir", s["cwd"]]
        if s.get("effort"):
            effort = str(_value(s["effort"]))
            args += ["--effort", _EFFORT.get(effort, effort)]
        sandbox = s.get("sandbox")
        if sandbox is not None:
            sandbox = _value(sandbox)
            args += ["--sandbox", "off" if sandbox == "full-access" else sandbox]
        # Codex keeps a sandboxed command off the network unless asked; so does this, unless config says otherwise
        sandboxed = sandbox in ("read-only", "workspace-write")
        if s.get("network") is False or (sandboxed and s.get("network") is not True and "sandbox_network" not in config):
            args.append("--no-network")
        mode = s.get("approval_mode")
        if mode is not None:
            args += ["--permissions", "yolo" if _value(mode) == "deny_all" else "auto"]
        if s.get("max_turns") is not None:
            args += ["--max-turns", str(s["max_turns"])]
        if s.get("max_cost") is not None:
            args += ["--max-cost", str(s["max_cost"])]
        return args


class _Control:
    def __init__(self) -> None:
        self.interrupted = False
        self.proc: Optional[subprocess.Popen] = None


_END = object()


class TurnHandle:
    """A turn that has started: read its events with `stream()`, stop it with `interrupt()`, or wait with `run()`."""

    def __init__(self, thread: Thread, turn_id: str, prompt: str, schema: Optional[Dict[str, Any]]):
        self.id = turn_id
        self.thread_id = thread.id
        self._queue: "queue.Queue[Any]" = queue.Queue()
        self._control = _Control()
        self._consumed = False
        worker = threading.Thread(target=self._work, args=(thread, prompt, schema), daemon=True)
        worker.start()

    def _work(self, thread: Thread, prompt: str, schema: Optional[Dict[str, Any]]) -> None:
        try:
            for n in thread._events(self.id, prompt, schema, self._control):
                self._queue.put(n)
        except BaseException as e:  # handed to whoever reads the turn
            self._queue.put(e)
        finally:
            self._queue.put(_END)

    def _next(self) -> Any:
        return self._queue.get()

    def stream(self) -> Iterator[Notification]:
        """The turn's notifications as they come, ending with "turn/completed"."""
        if self._consumed:
            raise RuntimeError("this turn's events were already read")
        self._consumed = True
        while True:
            n = self._next()
            if n is _END:
                return
            if isinstance(n, BaseException):
                raise n
            yield n

    def interrupt(self) -> None:
        """Stop the turn like Ctrl+C: the session is kept, and the turn ends with status `interrupted`."""
        self._control.interrupted = True
        proc = self._control.proc
        if proc is not None and proc.poll() is None:
            proc.send_signal(signal.SIGINT)

    def steer(self, input: Any) -> None:
        raise NotImplementedError("flash cannot take more input while a turn runs: interrupt it and run a new turn")

    def run(self) -> TurnResult:
        """Wait for the turn to end and return its result. Raises RuntimeError with the reason when it failed."""
        return _collect(self.stream())


def _collect(stream: Iterator[Notification]) -> TurnResult:
    items: List[ThreadItem] = []
    usage: Optional[ThreadTokenUsage] = None
    done: Optional[TurnCompletedNotification] = None
    for n in stream:
        if n.method == "item/completed":
            items.append(n.payload.item)
        elif n.method == "thread/tokenUsage/updated":
            usage = n.payload.token_usage
        elif n.method == "turn/completed":
            done = n.payload
    if done is None:
        raise RuntimeError("turn completed event not received")
    turn = done.turn
    if turn.status == TurnStatus.failed:
        raise RuntimeError(turn.error.message if turn.error else "turn failed")
    final = next((i.text for i in reversed(items) if isinstance(i, AgentMessageThreadItem)), None)
    return TurnResult(turn.id, turn.status, turn.error, turn.started_at, turn.completed_at, turn.duration_ms, final, items,
                      usage, done.flash)


# ---- async, the same shape: each call runs the blocking one on a worker thread -------------------------------------


async def _off(fn: Any, *args: Any) -> Any:
    return await asyncio.get_running_loop().run_in_executor(None, fn, *args)


class AsyncFlash:
    """`Flash` for asyncio: `async with AsyncFlash() as flash: thread = await flash.thread_start()`."""

    def __init__(self, config: Optional[FlashConfig] = None):
        self._sync = Flash(config)

    async def __aenter__(self) -> "AsyncFlash":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()

    async def close(self) -> None:
        self._sync.close()

    async def login_api_key(self, api_key: str) -> None:
        self._sync.login_api_key(api_key)

    async def thread_start(self, **options: Any) -> "AsyncThread":
        return AsyncThread(self._sync.thread_start(**options))

    async def thread_resume(self, thread_id: str, **options: Any) -> "AsyncThread":
        return AsyncThread(self._sync.thread_resume(thread_id, **options))


class AsyncThread:
    def __init__(self, thread: Thread):
        self._sync = thread

    @property
    def id(self) -> str:
        return self._sync.id

    async def run(self, input: RunInput, **options: Any) -> TurnResult:
        handle = await self.turn(input, **options)
        return await handle.run()

    async def turn(self, input: RunInput, **options: Any) -> "AsyncTurnHandle":
        return AsyncTurnHandle(self._sync.turn(input, **options))


class AsyncTurnHandle:
    def __init__(self, handle: TurnHandle):
        self._sync = handle
        self.id = handle.id

    async def stream(self) -> AsyncIterator[Notification]:
        if self._sync._consumed:
            raise RuntimeError("this turn's events were already read")
        self._sync._consumed = True
        while True:
            n = await _off(self._sync._next)
            if n is _END:
                return
            if isinstance(n, BaseException):
                raise n
            yield n

    async def interrupt(self) -> None:
        self._sync.interrupt()

    async def steer(self, input: Any) -> None:
        self._sync.steer(input)

    async def run(self) -> TurnResult:
        items: List[Notification] = [n async for n in self.stream()]
        return _collect(iter(items))


# ---- translation ----------------------------------------------------------------------------------------------------


class _Translator:
    """flash's events → Codex's notifications. Text and thinking collect until the next step, command or the end."""

    def __init__(self, thread_id: str, turn_id: str, schema: Optional[Dict[str, Any]]):
        self.thread_id = thread_id
        self.turn_id = turn_id
        self.schema = schema
        self.n = 0
        self.text = ""
        self.message_id: Optional[str] = None
        self.thinking = ""
        self.command: Optional[CommandExecutionThreadItem] = None
        self.answer_fits = False

    def next_id(self) -> str:
        self.n += 1
        return f"item_{self.n - 1}"

    def started(self, item: ThreadItem) -> Notification:
        return Notification("item/started", ItemStartedNotification(self.thread_id, self.turn_id, item))

    def completed(self, item: ThreadItem) -> Notification:
        return Notification("item/completed", ItemCompletedNotification(self.thread_id, self.turn_id, item))

    def feed(self, e: Dict[str, Any]) -> Iterator[Notification]:
        kind = e.get("type")
        if kind == "text":
            if self.message_id is None:
                self.message_id = self.next_id()
                yield self.started(AgentMessageThreadItem(self.message_id, ""))
            self.text += e["delta"]
            yield Notification("item/agentMessage/delta",
                               AgentMessageDeltaNotification(self.thread_id, self.turn_id, self.message_id, e["delta"]))
        elif kind == "thinking":
            self.thinking += e["delta"]
        elif kind == "turn":
            yield from self.flush(False)
        elif kind == "tool_start":
            yield from self.flush(False)
            self.command = CommandExecutionThreadItem(self.next_id(), e["command"], CommandExecutionStatus.in_progress)
            yield self.started(self.command)
        elif kind == "tool_end" and self.command is not None:
            ok = e["exit"] == 0 and not e.get("killed")
            item = CommandExecutionThreadItem(
                self.command.id, self.command.command,
                CommandExecutionStatus.completed if ok else CommandExecutionStatus.failed,
                aggregated_output=_TRAILER.sub("", e["output"]), exit_code=e["exit"],
                duration_ms=int(e.get("duration_s", 0) * 1000))
            self.command = None
            yield self.completed(item)
        elif kind == "result":
            yield from self.flush(e.get("status") == "done")

    def flush(self, last: bool) -> Iterator[Notification]:
        if self.thinking.strip():
            yield self.completed(ReasoningThreadItem(self.next_id(), summary=[self.thinking.strip()]))
        text = self.text.strip()
        if last and self.schema is not None:
            fitted = _fits_schema(text, self.schema)
            self.answer_fits = fitted is not None
            if fitted is not None:
                text = fitted
        if self.message_id is not None or text:
            yield self.completed(AgentMessageThreadItem(self.message_id or self.next_id(), text))
        self.text = ""
        self.thinking = ""
        self.message_id = None


# ---- helpers ------------------------------------------------------------------------------------------------------


def _value(v: Any) -> Any:
    return v.value if isinstance(v, Enum) else v


def _settings(**given: Any) -> Dict[str, Any]:
    return dict(given)


def _prompt_of(input: RunInput) -> str:
    if isinstance(input, str):
        return input
    parts = input if isinstance(input, (list, tuple)) else [input]
    texts: List[str] = []
    for p in parts:
        if isinstance(p, str):
            texts.append(p)
        elif isinstance(p, TextInput) or getattr(p, "type", None) == "text":
            texts.append(p.text)
        else:
            raise FlashError("flash cannot take images in a run from code yet; describe the image in text instead")
    return "\n\n".join(texts)


def _schema_note(schema: Dict[str, Any]) -> str:
    return ("\n\nWhen you are done, reply with only a JSON value of this shape (JSON Schema), with no other words and "
            f"no code fences:\n{json.dumps(schema, separators=(',', ':'))}")


def _fits_schema(text: str, schema: Dict[str, Any]) -> Optional[str]:
    """The answer as JSON text when it is a JSON value of the schema's top-level shape (a fence around it is fine)."""
    bare = re.sub(r"\n?```\s*$", "", re.sub(r"^```[a-zA-Z]*\s*\n?", "", text)).strip()
    try:
        value = json.loads(bare)
    except ValueError:
        return None
    kind = ("array" if isinstance(value, list) else "object" if isinstance(value, dict) else "string" if isinstance(value, str)
            else "boolean" if isinstance(value, bool) else "null" if value is None else "number")
    want = schema.get("type") if isinstance(schema, dict) else None
    wants = want if isinstance(want, list) else [want] if want else []
    if wants and not any(w == kind or (w == "integer" and isinstance(value, int) and not isinstance(value, bool)) for w in wants):
        return None
    if kind == "object" and isinstance(schema.get("required"), list) and not all(k in value for k in schema["required"]):
        return None
    return bare


def _breakdown(input_tokens: int, cached: int, output: int) -> TokenUsageBreakdown:
    return TokenUsageBreakdown(input_tokens=input_tokens, cached_input_tokens=cached, output_tokens=output,
                               total_tokens=input_tokens + output)


def _read_totals(folder: Optional[str]) -> Dict[str, Any]:
    try:
        with open(os.path.join(folder or "", ".state", "meta.json"), encoding="utf-8") as f:
            m = json.load(f)
        return {"input_tokens": m.get("input_tokens", 0), "cached_tokens": m.get("cached_tokens", 0),
                "output_tokens": m.get("output_tokens", 0), "cost_usd": m.get("cost_usd", 0)}
    except (OSError, ValueError):
        return {"input_tokens": 0, "cached_tokens": 0, "output_tokens": 0, "cost_usd": 0}


def _new_session_id() -> str:
    return time.strftime("%Y%m%d-%H%M%S") + "-" + secrets.token_hex(3)
