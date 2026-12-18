# flash-agent-sdk (Python)

Run [flash](../../README.md), the coding agent, from Python: a task in, events and a result out.

```python
from flash_agent_sdk import run
result = run("fix the failing test", workdir="/repo", permissions="yolo", sandbox="workspace-write")
print(result.status, result.summary, result.files_changed)
```

Or the same classes as the Codex SDK, so Codex code moves over by changing the import:

```python
from flash_agent_sdk import Flash, Sandbox

with Flash() as flash:
    thread = flash.thread_start(cwd="/repo", sandbox=Sandbox.workspace_write)
    result = thread.run("fix the failing test")
    print(result.final_response, result.flash["cost_usd"])
```

Needs the `flash` binary (on PATH, `FLASH_BIN`, or `binary=` / `FlashConfig(flash_bin=...)`). Python 3.8+, no
dependencies.

```bash
pip install ./sdk/python
python3 -m unittest discover -s sdk/python/tests   # tests: build flash first (cargo build)
```

Options, events and the result: [docs/SDK.md](../../docs/SDK.md). From Codex: [docs/FROM-CODEX.md](../../docs/FROM-CODEX.md).
