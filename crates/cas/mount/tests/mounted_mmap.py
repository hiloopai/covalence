"""Map files replaced by rename, including Git's, on a native revocable mount.

Usage: sudo python3 -B mounted_mmap.py DAEMON [OPS]

DAEMON is `casfs-fixture-revocation`; its writable mode serves an in-memory
workspace with a revocable grant and kernel caching off. On native Linux such a
mount answers mmap faults through page-cache fills (READs without a lock owner).
The client runs as UID 65534 and checks:

- mmap after rename: write `config.lock`, fsync, rename it over `config`, flip
  the mode as Git's file-mode probe does, then stat, mmap and read every byte;
- Git 2.x: `init`, `add`, `commit`, `status`, `fsck` and `log` in a fresh
  directory, with no system or global configuration;
- an fsx-style random sequence of writes, truncates, rename-overs, reads and
  fresh private mappings, compared with a model after every step.
"""

import mmap
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import time


UID = 65534
PAGE = mmap.PAGESIZE
GIT_ENV = {
    "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    "HOME": "/nonexistent",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_AUTHOR_NAME": "casfs",
    "GIT_AUTHOR_EMAIL": "casfs@example.invalid",
    "GIT_COMMITTER_NAME": "casfs",
    "GIT_COMMITTER_EMAIL": "casfs@example.invalid",
}


def mapped(path):
    """Read every byte of `path` through a fresh read-only private mapping."""
    with open(path, "rb", buffering=0) as handle:
        size = os.fstat(handle.fileno()).st_size
        if size == 0:
            return b""
        with mmap.mmap(handle.fileno(), size, mmap.MAP_PRIVATE, mmap.PROT_READ) as view:
            return view[:]


def replace(path, data):
    """Replace `path` as Git's lock files do: write, fsync, close, rename."""
    lock = path.with_name(path.name + ".lock")
    fd = os.open(lock, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
    try:
        assert os.write(fd, data) == len(data)
        os.fsync(fd)
    finally:
        os.close(fd)
    os.rename(lock, path)


def rename_over(root):
    config = root / "config"
    for size in (36, PAGE - 1, PAGE, PAGE + 1, 3 * PAGE + 5):
        for round_ in range(2):
            data = bytes((size + round_ + i) % 251 for i in range(size))
            replace(config, data)
            mode = config.stat().st_mode
            os.chmod(config, mode ^ 0o100)
            os.chmod(config, mode)
            assert config.stat().st_size == size, (size, config.stat().st_size)
            assert mapped(config) == data, size
            assert config.read_bytes() == data, size
    print("mmap after rename: ok")


def git(root, *args):
    result = subprocess.run(["git", *args], cwd=root, env=GIT_ENV, capture_output=True,
                            text=True, timeout=60)
    assert result.returncode == 0, (args, result.returncode, result.stderr)
    return result.stdout


def git_workflow(root):
    root.mkdir()
    git(root, "init", "--quiet")
    for i in range(128):
        (root / f"input-{i:03}.txt").write_text(f"input {i}\n")
    (root / "main.c").write_text("int main(void) { return 0; }\n")
    (root / "Makefile").write_text("main: main.c\n\tcc -o main main.c\n")
    git(root, "add", "-A")
    git(root, "commit", "--quiet", "-m", "fixture")
    assert git(root, "status", "--porcelain") == ""
    # The fixture reports every time as the epoch, so change the size.
    (root / "main.c").write_text("int main(void) { return 10; }\n")
    status = git(root, "status", "--porcelain")
    assert status == " M main.c\n", status
    git(root, "commit", "--quiet", "-am", "edit")
    assert git(root, "status", "--porcelain") == ""
    git(root, "fsck", "--strict", "--no-progress")
    assert len(git(root, "log", "--oneline").splitlines()) == 2
    print("git init/add/commit/status/fsck/log: ok")


def fsx(root, ops, seed=115):
    rng = random.Random(seed)
    path = root / "fsx"
    model = bytearray(rng.randbytes(2 * PAGE + 17))
    replace(path, bytes(model))
    counts = {}
    for step in range(ops):
        op = rng.choice(["write", "truncate", "rename", "map", "read"])
        counts[op] = counts.get(op, 0) + 1
        if op == "write":
            offset = rng.randrange(0, len(model) + PAGE)
            data = rng.randbytes(rng.randrange(1, 2 * PAGE))
            fd = os.open(path, os.O_WRONLY)
            try:
                assert os.pwrite(fd, data, offset) == len(data)
            finally:
                os.close(fd)
            if offset > len(model):
                model.extend(bytes(offset - len(model)))
            model[offset:offset + len(data)] = data
        elif op == "truncate":
            size = rng.randrange(0, 4 * PAGE)
            os.truncate(path, size)
            model = model[:size] + bytearray(max(0, size - len(model)))
        elif op == "rename":
            model = bytearray(rng.randbytes(rng.randrange(0, 4 * PAGE)))
            replace(path, bytes(model))
        elif op == "map":
            assert mapped(path) == model, step
        else:
            assert path.read_bytes() == model, step
        assert path.stat().st_size == len(model), (step, op)
    assert mapped(path) == model
    print(f"fsx {ops} steps {sorted(counts.items())}: ok")


def client(mount, ops):
    work = Path(tempfile.mkdtemp(prefix="mmap-", dir=mount))
    rename_over(work)
    git_workflow(work / "repo")
    fsx(work, ops)


def wait_for(path, process):
    deadline = time.monotonic() + 15
    while not path.exists():
        assert process.poll() is None, (path, process.returncode)
        assert time.monotonic() < deadline, path
        time.sleep(0.01)


def main(daemon, ops):
    with tempfile.TemporaryDirectory(prefix="cas-mmap-") as tmp:
        base = Path(tmp)
        base.chmod(0o755)
        (base / "mount").mkdir()
        signals = base / "signals"
        signals.mkdir(mode=0o700)
        os.chown(signals, UID, UID)
        with subprocess.Popen([daemon, base, str(UID), "writable"]) as mount:
            try:
                wait_for(base / "socket", mount)
                subprocess.run(
                    [sys.executable, "-I", "-B", __file__, "client", base / "mount", str(ops)],
                    user=UID, group=UID, extra_groups=[], check=True, timeout=300,
                )
            finally:
                mount.terminate()
                assert mount.wait(timeout=15) == 0


if __name__ == "__main__":
    if sys.argv[1] == "client":
        client(Path(sys.argv[2]), int(sys.argv[3]))
    else:
        main(Path(sys.argv[1]).resolve(), int(sys.argv[2]) if len(sys.argv) > 2 else 400)
