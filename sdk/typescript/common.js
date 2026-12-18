// What both ways in (run/stream and the Flash class) share: the error type and finding the flash binary.
import { execFileSync } from "node:child_process";

/** flash stopped without a result: a bad option, a missing binary, a session that cannot be opened. */
export class FlashError extends Error {
  constructor(message, exitCode = null, stderr = "") {
    super(message);
    this.name = "FlashError";
    this.exitCode = exitCode;
    this.stderr = stderr;
  }
}

/** The flash binary: the one given, then FLASH_BIN, then `flash` on PATH. */
export function findBinary(given, env = process.env) {
  if (given) return given;
  if (env.FLASH_BIN) return env.FLASH_BIN;
  try {
    return execFileSync("sh", ["-c", "command -v flash"], { encoding: "utf8", env }).trim() || "flash";
  } catch {
    throw new FlashError("flash is not installed: put it on PATH, set FLASH_BIN, or pass the path to the binary");
  }
}
