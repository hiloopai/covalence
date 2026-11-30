"""A mismatched live INIT must fail and leave neither a mount nor a socket."""

import errno
import os
from pathlib import Path
import subprocess
import sys
import tempfile

with tempfile.TemporaryDirectory(prefix="casfs-init-") as tmp:
    mount, state, socket = (Path(tmp) / suffix for suffix in ("mount", "state", "socket"))
    mount.mkdir()
    state.mkdir()
    result = subprocess.run([
        sys.argv[1], "--admitted-probe", "7.999", "create-empty", state, f"{1:032x}", mount,
        socket, "65534", "65534",
    ], capture_output=True, check=False, timeout=15)
    if result.returncode != 1 or f"code: {errno.EPROTO},".encode() not in result.stderr:
        raise RuntimeError(f"expected EPROTO from INIT, got {result}")
    if socket.exists() or os.path.ismount(mount):
        raise RuntimeError("refused mount left a published endpoint")
