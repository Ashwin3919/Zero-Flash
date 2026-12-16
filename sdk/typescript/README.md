# flash-sdk (Node)

Run [flash](../../README.md), the coding agent, from Node: a task in, events and a result out.

```js
import { run } from "flash-sdk";
const result = await run("fix the failing test", { workdir: "/repo", permissions: "yolo", sandbox: "workspace-write" });
console.log(result.status, result.summary, result.files_changed);
```

Needs the `flash` binary (on PATH, `FLASH_BIN`, or `{ binary }`). Node 18+, no dependencies, types included.

```bash
npm install ./sdk/typescript
node --test sdk/typescript/test/sdk.test.js   # tests: build flash first (cargo build)
```

Options, events and the result: [docs/SDK.md](../../docs/SDK.md).
