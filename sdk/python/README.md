# flash-sdk (Python)

Run [flash](../../README.md), the coding agent, from Python: a task in, events and a result out.

```python
from flash_sdk import run
result = run("fix the failing test", workdir="/repo", permissions="yolo", sandbox="workspace-write")
print(result.status, result.summary, result.files_changed)
```

Needs the `flash` binary (on PATH, `FLASH_BIN`, or `binary=`). Python 3.8+, no dependencies.

```bash
pip install ./sdk/python
python3 -m unittest discover -s sdk/python/tests   # tests: build flash first (cargo build)
```

Options, events and the result: [docs/SDK.md](../../docs/SDK.md).
