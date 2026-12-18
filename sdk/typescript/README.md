# flash-agent-sdk (Node)

Run [flash](../../README.md), the coding agent, from Node: a task in, events and a result out.

```js
import { run } from "flash-agent-sdk";
const result = await run("fix the failing test", { workdir: "/repo", permissions: "yolo", sandbox: "workspace-write" });
console.log(result.status, result.summary, result.files_changed);
```

Or the same classes as the Codex SDK, so Codex code moves over by changing the import:

```js
import { Flash } from "flash-agent-sdk";
const thread = new Flash().startThread({ workingDirectory: "/repo", sandboxMode: "workspace-write" });
const turn = await thread.run("fix the failing test");
console.log(turn.finalResponse, turn.flash.cost_usd);
```

Needs the `flash` binary (on PATH, `FLASH_BIN`, or `{ binary }` / `{ flashPathOverride }`). Node 18+, no
dependencies, types included.

```bash
npm install ./sdk/typescript
cd sdk/typescript && npm test   # tests: build flash first (cargo build)
```

Options, events and the result: [docs/SDK.md](../../docs/SDK.md). From Codex: [docs/FROM-CODEX.md](../../docs/FROM-CODEX.md).
