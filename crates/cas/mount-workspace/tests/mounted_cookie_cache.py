"""Seek on an owner-only local workspace with kernel metadata caching requested."""

import os
from pathlib import Path
import sys
import tempfile

from mounted_compat import cookies
from mounted_timestamps import mounted


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="cas-cookie-") as tmp:
        root = Path(tmp)
        with mounted(Path(sys.argv[1]).resolve(), root, root / "state", False,
                     owner=(os.geteuid(), os.getegid()), options=("--kernel-cache-ms=1000",)) as mount:
            cookies(mount, check_cas_fences=True)
