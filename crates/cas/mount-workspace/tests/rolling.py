"""Read a legacy journal across a rolling upgrade; negotiate on both live daemons."""

import errno
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from mounted_fork import TENANT, Mount, frame, must_fail, packet, wait


def client(base, expected, method):
    path = base / "control"
    (fd,) = packet(path, 0)[1]
    m = Mount(path, fd, method)
    version, identity, _ = m.info()
    assert version == expected and int.from_bytes(identity, "big") == 1
    f = frame()
    f[0] = 1
    assert int.from_bytes(m.control(1, f)[120:128], "little") == 1
    if version == 1:
        must_fail(errno.ENOTTY, lambda: m.control(5, frame()))
        file = os.open("kept", os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600, dir_fd=fd)
        os.write(file, b"legacy")
        os.fsync(file)
        os.close(file)
        os.fsync(fd)
    else:
        with os.fdopen(os.open("kept", os.O_RDONLY, dir_fd=fd), "rb") as file:
            assert file.read() == b"legacy"


def run(old, new, method):
    with tempfile.TemporaryDirectory(dir="/run") as tmp:
        b = Path(tmp)
        b.chmod(0o755)
        (b / "state").mkdir(mode=0o700)
        (b / "root").mkdir()
        (b / "slots").mkdir()
        id = f"{1:032x}"
        for version, exe, op in [(1, old, "create-empty"), (2, new, "open-existing")]:
            if version == 2:
                subprocess.run(
                    [new, "policy", b / "state", TENANT, id, "65534", "1"], check=True
                )
            p = subprocess.Popen(
                [
                    "unshare",
                    "-m",
                    "--propagation",
                    "private",
                    exe,
                    op,
                    b / "state",
                    id,
                    b / "root",
                    b / "control",
                    "65534",
                    "65534",
                    *([TENANT, b] if version == 2 else []),
                ]
            )
            try:
                wait(lambda: (b / "control").is_socket())
                subprocess.run(
                    [
                        "setpriv",
                        "--reuid=65534",
                        "--regid=65534",
                        "--clear-groups",
                        sys.executable,
                        __file__,
                        "client",
                        b,
                        str(version),
                        method,
                    ],
                    check=True,
                    timeout=15,
                )
            finally:
                p.terminate()
                rc = p.wait(timeout=12)
            assert rc == 0 or ("gvisor" in os.uname().release and rc == 1)
            assert not (b / "control").exists()
        print(
            f"rolling {method}: old/new clients and daemons, fsynced legacy file preserved"
        )


if __name__ == "__main__":
    if sys.argv[1] == "client":
        client(Path(sys.argv[2]), int(sys.argv[3]), sys.argv[4])
    else:
        run(*sys.argv[1:])
