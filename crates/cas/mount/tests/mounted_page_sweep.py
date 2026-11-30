"""Measure page-cache eviction on a native revocable mount, also on a busy teardown.

Usage: sudo python3 -B mounted_page_sweep.py DAEMON VECTORS

DAEMON is `casfs-fixture-revocation`; its writable mode serves an in-memory
workspace with a revocable grant and kernel caching off. VECTORS is
`revocation-delivery.json`: it gives the sweep period P and the deadline D for
the kernel to apply a sweep. The client runs as UID 65534 and checks:

- latency under load: four rounds map 256 files, 32 at a time, and fault
  their pages in, while four other processes read, stat and map other files.
  `mincore` shows when each page leaves the page cache. The longest time from fault to
  eviction must be at most P + D + 50 ms, and the mount must still serve
  reads afterwards (it did not fail closed);
- remote latency: in `slow` mode one backend read in ten takes 50 to 500 ms.
  A serial reader touches 64 one-page files at random for 20 s, mapping a
  file anew on one touch in ten, and must never see `SIGBUS` (the mount did
  not fail closed). Meanwhile independent mapped pages must still leave the
  page cache within P + D + 50 ms of their fault;
- busy teardown: a process keeps refilling a mapped page while the daemon
  stops, and another keeps the mapping. The refiller reports that it runs
  before the stop and must end by `SIGBUS` or by its next open failing.
  After the stop the page must be out of the page cache, and touching it
  must raise SIGBUS instead of returning the old bytes.
"""

import ctypes
import errno
import json
import mmap
import os
from pathlib import Path
import random
import signal
import subprocess
import sys
import tempfile
import time


UID = 65534
PAGE = mmap.PAGESIZE
SLACK = 0.050
BATCH = 32
libc = ctypes.CDLL(None, use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [
    ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long,
]
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_char_p]


class Mapping:
    """A read-only private mapping of a whole file; the file itself is closed."""

    def __init__(self, path):
        fd = os.open(path, os.O_RDONLY)
        try:
            self.size = os.fstat(fd).st_size
            addr = libc.mmap(None, self.size, mmap.PROT_READ, mmap.MAP_PRIVATE, fd, 0)
        finally:
            os.close(fd)
        if addr is None or addr == ctypes.c_void_p(-1).value:
            raise OSError(ctypes.get_errno(), "mmap", str(path))
        self.addr = addr
        self.vec = ctypes.create_string_buffer((self.size + PAGE - 1) // PAGE)

    def touch(self):
        """Read every byte, faulting in each page that is not resident."""
        return ctypes.string_at(self.addr, self.size)

    def resident(self):
        """Whether any page of the mapping is in the page cache."""
        if libc.mincore(self.addr, self.size, self.vec) != 0:
            raise OSError(ctypes.get_errno(), "mincore")
        return any(byte & 1 for byte in self.vec.raw)

    def close(self):
        libc.munmap(self.addr, self.size)


def load(work, seconds):
    """Unrelated backend requests: direct reads, stats and page faults on other files."""
    rng = random.Random(os.getpid())
    others = sorted(work.glob("other-*"))
    end = time.monotonic() + seconds
    with open(work / "load", "rb", buffering=0) as handle:
        size = os.fstat(handle.fileno()).st_size
        while time.monotonic() < end:
            os.pread(handle.fileno(), 65536, rng.randrange(0, size - 65536))
            os.stat(rng.choice(others))
            view = Mapping(rng.choice(others))
            view.touch()
            view.close()


def latency(mount, period, deadline):
    work = Path(tempfile.mkdtemp(prefix="sweep-", dir=mount))
    files = [work / f"page-{i}" for i in range(256)]
    for i, path in enumerate(files):
        path.write_bytes(bytes([i % 251 + 1]) * (2 * PAGE))
    for i in range(16):
        (work / f"other-{i}").write_bytes(b"o" * (8 * PAGE))
    (work / "load").write_bytes(os.urandom(1 << 22))
    loaders = [
        subprocess.Popen([sys.executable, "-I", "-B", __file__, "load", str(work), "60"])
        for _ in range(4)
    ]
    delays = []
    try:
        for _ in range(4):
            # Map a batch first, then fault each mapping in, so polling starts
            # within a few milliseconds of the earliest fault.
            for first in range(0, len(files), BATCH):
                batch = [(i, Mapping(files[i])) for i in range(first, first + BATCH)]
                waiting = []
                for i, view in batch:
                    assert view.touch() == bytes([i % 251 + 1]) * (2 * PAGE), files[i]
                    waiting.append((view, time.monotonic()))
                give_up = time.monotonic() + 10
                while waiting:
                    assert time.monotonic() < give_up, f"{len(waiting)} mappings stayed resident"
                    still = []
                    for view, filled in waiting:
                        if view.resident():
                            still.append((view, filled))
                        else:
                            delays.append(time.monotonic() - filled)
                            view.close()
                    waiting = still
                    time.sleep(0.0005)
        assert all(loader.poll() is None for loader in loaders), "a load process failed"
    finally:
        for loader in loaders:
            loader.kill()
            loader.wait()
    delays.sort()

    def ms(q):
        return 1000 * delays[min(len(delays) - 1, int(q * len(delays)))]

    bound = period + deadline + SLACK
    print(
        f"page eviction under load: n={len(delays)} p50={ms(0.5):.1f} ms "
        f"p90={ms(0.9):.1f} ms p99={ms(0.99):.1f} ms p100={1000 * delays[-1]:.1f} ms "
        f"bound={1000 * bound:.0f} ms"
    )
    assert delays[-1] <= bound, delays[-1]
    # The mount did not fail closed: it still serves fills and direct reads.
    view = Mapping(files[0])
    assert view.touch()[:1] == b"\x01"
    view.close()
    with open(work / "load", "rb", buffering=0) as handle:
        assert len(handle.read(4096)) == 4096


def remote_reader(work, seconds):
    """One serial reader: 20 ms mean think time, a new mapping on one touch in ten."""
    rng = random.Random(os.getpid())
    files = sorted(work.glob("remote-*"))
    views = {}
    touches = 0
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        time.sleep(rng.expovariate(1 / 0.020))
        path = rng.choice(files)
        if path not in views or rng.random() < 0.1:
            if path in views:
                views[path].close()
            views[path] = Mapping(path)
        # A refused fill raises SIGBUS here and kills this process.
        expected = bytes([int(path.name.split("-")[1]) + 1]) * PAGE
        assert views[path].touch() == expected, path
        touches += 1
    print(f"remote reader: {touches} touches of {len(files)} files", flush=True)


def remote(mount, period, deadline):
    work = Path(tempfile.mkdtemp(prefix="remote-", dir=mount))
    for i in range(64):
        (work / f"remote-{i}").write_bytes(bytes([i + 1]) * PAGE)
    pages = [work / f"page-{i}" for i in range(16)]
    for i, path in enumerate(pages):
        path.write_bytes(bytes([101 + i]) * PAGE)
    seconds = 20
    reader = subprocess.Popen(
        [sys.executable, "-I", "-B", __file__, "remote-reader", str(work), str(seconds)]
    )
    views = [Mapping(path) for path in pages]
    delays = []
    end = time.monotonic() + seconds - 1
    while time.monotonic() < end:
        # One page at a time, so that polling starts as its fault returns.
        for i, view in enumerate(views):
            assert view.touch() == bytes([101 + i]) * PAGE, pages[i]
            filled = time.monotonic()
            while view.resident():
                assert time.monotonic() < filled + 10, f"{pages[i]} stayed resident"
                time.sleep(0.0005)
            delays.append(time.monotonic() - filled)
    assert reader.wait(timeout=60) == 0, f"remote reader exited {reader.returncode}"
    delays.sort()
    bound = period + deadline + SLACK
    print(
        f"independent page eviction under remote latency: n={len(delays)} "
        f"p50={1000 * delays[len(delays) // 2]:.1f} ms "
        f"p99={1000 * delays[min(len(delays) - 1, int(0.99 * len(delays)))]:.1f} ms "
        f"p100={1000 * delays[-1]:.1f} ms bound={1000 * bound:.0f} ms"
    )
    assert delays[-1] <= bound, delays[-1]
    # The mount did not fail closed.
    view = Mapping(work / "remote-0")
    assert view.touch()[:1] == b"\x01"


def refill(path):
    """Keep faulting the page of `path` back in; reports once it runs.

    Ends with SIGBUS once fills are refused, or exits 3 when its next open
    fails after the teardown.
    """
    started = False
    while True:
        try:
            view = Mapping(path)
        except OSError as error:
            print(f"open failed: {errno.errorcode.get(error.errno, error.errno)}", flush=True)
            sys.exit(3)
        view.touch()
        view.close()
        if not started:
            print("refilling", flush=True)
            started = True
        time.sleep(0.005)


def retain(mount):
    work = Path(tempfile.mkdtemp(prefix="retain-", dir=mount))
    path = work / "config"
    path.write_bytes(b"[core]\n\tbare = false\n".ljust(PAGE, b"#"))
    view = Mapping(path)
    assert view.touch()[:6] == b"[core]"
    refiller = subprocess.Popen(
        [sys.executable, "-I", "-B", __file__, "refill", str(path)],
        stdout=subprocess.PIPE,
        text=True,
    )
    assert refiller.stdout.readline().strip() == "refilling"
    while not view.resident():
        time.sleep(0.001)
    # Still refilling as the daemon is told to stop.
    assert refiller.poll() is None, refiller.returncode
    print("mapped", flush=True)
    assert sys.stdin.readline().strip() == "stopped"
    resident = view.resident()
    ended, _ = refiller.communicate(timeout=10)
    sigbus_refill = refiller.returncode == -signal.SIGBUS
    assert sigbus_refill or (refiller.returncode == 3 and "open failed" in ended), (
        refiller.returncode,
        ended,
    )
    pid = os.fork()
    if pid == 0:
        try:
            view.touch()
        finally:
            os._exit(0)
    _, status = os.waitpid(pid, 0)
    sigbus = os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGBUS
    refill_end = "SIGBUS" if sigbus_refill else ended.strip()
    print(
        f"retained mapping after teardown: resident={resident} touch_sigbus={sigbus} "
        f"refiller ended by {refill_end}"
    )
    assert not resident and sigbus, (resident, status)


def wait_for(path, process):
    deadline = time.monotonic() + 15
    while not path.exists():
        assert process.poll() is None, (path, process.returncode)
        assert time.monotonic() < deadline, path
        time.sleep(0.01)


def serve(daemon, tmp, mode="writable"):
    base = Path(tmp)
    base.chmod(0o755)
    (base / "mount").mkdir()
    signals = base / "signals"
    signals.mkdir(mode=0o700)
    os.chown(signals, UID, UID)
    daemon = subprocess.Popen([daemon, base, str(UID), mode])
    wait_for(base / "socket", daemon)
    return base / "mount", daemon


def client(*args, **kwargs):
    command = [sys.executable, "-I", "-B", __file__, *map(str, args)]
    return subprocess.Popen(command, user=UID, group=UID, extra_groups=[], cwd="/", **kwargs)


def main(daemon, vectors):
    v = json.loads(vectors.read_text())
    period, deadline = v["page_sweep_ms"] / 1000, v["sweep_deadline_ms"] / 1000
    with tempfile.TemporaryDirectory(prefix="cas-sweep-") as tmp:
        mount, process = serve(daemon, tmp)
        try:
            measured = client("latency", mount, period, deadline)
            assert measured.wait(timeout=300) == 0
        finally:
            process.terminate()
            assert process.wait(timeout=15) == 0
    with tempfile.TemporaryDirectory(prefix="cas-sweep-") as tmp:
        mount, process = serve(daemon, tmp, "slow")
        try:
            measured = client("remote", mount, period, deadline)
            assert measured.wait(timeout=300) == 0
        finally:
            process.terminate()
            assert process.wait(timeout=15) == 0
    with tempfile.TemporaryDirectory(prefix="cas-sweep-") as tmp:
        mount, process = serve(daemon, tmp)
        try:
            retained = client("retain", mount, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True)
            assert retained.stdout.readline().strip() == "mapped"
            process.terminate()
            print(f"daemon exited {process.wait(timeout=30)} with a mapping retained")
            out, _ = retained.communicate("stopped\n", timeout=60)
            print(out.strip())
            assert retained.returncode == 0, out
        finally:
            if process.poll() is None:
                process.kill()
            subprocess.run(["umount", "-l", mount], check=False)


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "latency":
        latency(Path(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4]))
    elif mode == "remote":
        remote(Path(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4]))
    elif mode == "remote-reader":
        remote_reader(Path(sys.argv[2]), float(sys.argv[3]))
    elif mode == "load":
        load(Path(sys.argv[2]), float(sys.argv[3]))
    elif mode == "retain":
        retain(Path(sys.argv[2]))
    elif mode == "refill":
        refill(Path(sys.argv[2]))
    else:
        main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]))
