"""What both ways in (run/stream and the Flash class) share: the error type and finding the flash binary."""

from __future__ import annotations

import os
import shutil
from typing import Mapping, Optional


class FlashError(Exception):
    """flash stopped without a result: a bad option, a missing binary, a session that cannot be opened."""

    def __init__(self, message: str, exit_code: Optional[int] = None, stderr: str = ""):
        super().__init__(message)
        self.exit_code = exit_code
        self.stderr = stderr


def find_binary(given: Optional[str], env: Optional[Mapping[str, str]] = None) -> str:
    """The flash binary: the one given, then FLASH_BIN, then `flash` on PATH."""
    env = os.environ if env is None else env
    b = given or env.get("FLASH_BIN") or shutil.which("flash", path=env.get("PATH"))
    if not b:
        raise FlashError("flash is not installed: put it on PATH, set FLASH_BIN, or pass the path to the binary")
    return b
