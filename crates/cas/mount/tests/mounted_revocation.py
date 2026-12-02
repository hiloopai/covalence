"""Drive real Linux syscalls on a disposable checked, no-cache FUSE mount.

After revocation a direct request (`read`, or `sendfile`/`splice` of an
`O_DIRECT` descriptor) fails with the daemon's errno. `sendfile` and `splice`
of a plain descriptor fill the page cache before Linux 7.3.6 and 7.4; the test
sees that with `mincore` while authorized and then takes either fill errno from
the vectors: the reply's before 6.19, `EIO` from 6.19 through 7.3.5.

The dispatcher cases hold one prepared read per worker across grant removal
or a fence advance and verify that both those reads and later reads copy no bytes.
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import ctypes
import errno
import json
import mmap
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


MIB = 1 << 20
PAGE = mmap.PAGESIZE
UID = 65534
DISPATCHERS = 8
MOUNT_THREADS_ENV = "COVALENCE_CAS_MOUNT_THREADS"
PARALLEL_OFFSETS = (
    tuple(page * PAGE for page in range(DISPATCHERS)),
    (DISPATCHERS * PAGE, (DISPATCHERS + 1) * PAGE),
)
libc = ctypes.CDLL(None, use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [
    ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long,
]
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_char_p]


def denied(call, expected):
    """Assert `call` fails with one of `expected` and return that errno."""
    expected = {expected} if isinstance(expected, int) else set(expected)
    try:
        call()
    except OSError as error:
        assert error.errno in expected, (error, expected)
        return error.errno
    raise AssertionError("denied operation returned successfully")


def filled_by_transfer(fd, out):
    """Whether `sendfile` of a plain descriptor fills the page cache.

    An untouched private mapping (mapping a direct-I/O file drops its cached
    pages) shows each page's residency right after a transfer from it.
    """
    pages = 4
    addr = libc.mmap(None, pages * PAGE, mmap.PROT_READ, mmap.MAP_PRIVATE, fd, 0)
    if addr is None or addr == ctypes.c_void_p(-1).value:
        raise OSError(ctypes.get_errno(), "mmap")
    try:
        vec = ctypes.create_string_buffer(1)
        filled = False
        for page in range(1, pages):
            assert os.sendfile(out, fd, page * PAGE, PAGE) == PAGE
            if libc.mincore(addr + page * PAGE, PAGE, vec) != 0:
                raise OSError(ctypes.get_errno(), "mincore")
            filled |= bool(vec.raw[0] & 1)
        return filled
    finally:
        libc.munmap(addr, pages * PAGE)


def faults_with_sigbus(touch):
    """Run `touch` in a child and report whether a page fault killed it."""
    pid = os.fork()
    if pid == 0:
        try:
            touch()
        finally:
            os._exit(0)
    _, status = os.waitpid(pid, 0)
    return os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGBUS


@contextmanager
def source_fd(path, flags, close_errors=(errno.EACCES,)):
    fd = os.open(path, flags)
    try:
        yield fd
    finally:
        try:
            os.close(fd)
        except OSError as error:
            # FUSE flush checks the grant even on close.
            if error.errno not in close_errors:
                raise


def client(base, expected, mode):
    path = base / "mount/data"
    if mode == "writable":
        os.close(os.open(path, os.O_RDWR))
    with (
        source_fd(path, os.O_RDONLY) as fd,
        source_fd(path, os.O_RDONLY | os.O_DIRECT) as direct,
        os.fdopen(os.memfd_create("sendfile"), "wb", buffering=0) as target,
    ):
        out = target.fileno()
        read_end, write_end = os.pipe2(os.O_NONBLOCK)
        # While authorized: does a plain transfer reach the daemon as a fill?
        plain_path = ("fill", "fill_eio") if filled_by_transfer(fd, out) else ("direct",)
        mapped = mmap.mmap(fd, MIB, mmap.MAP_PRIVATE, mmap.PROT_READ)
        try:
            assert os.pread(fd, 4096, 0) == b"\x01" * 4096
            # Older native kernels route a plain FD through the page cache.
            # While the grant is live, those fills are released like direct reads.
            for fd_to_test in (direct, fd):
                os.ftruncate(out, 0)
                os.lseek(out, 0, os.SEEK_SET)
                assert os.sendfile(out, fd_to_test, 0, 4096) == 4096
                assert os.pread(out, 4096, 0) == b"\x01" * 4096
                assert os.splice(fd_to_test, write_end, 4096, offset_src=0) == 4096
                assert os.read(read_end, 4096) == b"\x01" * 4096
                denied(lambda: os.read(read_end, 1), errno.EAGAIN)
            # Private mappings fault pages in through the same fills.
            assert mapped[:4096] == b"\x01" * 4096
            assert mapped[MIB - 4096:] == b"\x01" * 4096

            if mode == "readonly":
                assert path.stat().st_size == os.fstat(fd).st_size == 8 * MIB
                assert os.access(path, os.R_OK)
                # The controller revokes inside a later callback of one read
                # syscall, after earlier replies have completed in the kernel.
                prefix = os.read(fd, 8 * MIB)
                assert 0 < len(prefix) <= 4 * MIB, len(prefix)
                assert prefix == b"".join(bytes([i]) * MIB for i in range(1, 5))[: len(prefix)]
                assert os.lseek(fd, 0, os.SEEK_CUR) == len(prefix)
                denied(lambda: os.read(fd, 4096), expected["read"]["direct"])
                denied(path.stat, errno.EACCES)
                denied(lambda: os.fstat(fd), errno.EACCES)
                denied(lambda: os.open(path, os.O_RDONLY), errno.EACCES)
                assert libc.access(os.fsencode(path), os.R_OK) == -1
                assert ctypes.get_errno() == errno.EACCES
                print(f"verified {len(prefix)}-byte prefix")
            else:
                (base / "signals/revoke").touch()
                wait_for(base / "applied")

            denied(lambda: os.pread(fd, 4096, 0), expected["read"]["direct"])
            # Direct reads fail at once. A filled page lasts until the next page
            # sweep (`revoked_pages_gone`); wait well past the sweep period.
            time.sleep(5 * expected["page_sweep_ms"] / 1000)
            assert faults_with_sigbus(lambda: mapped[0])
            assert faults_with_sigbus(lambda: mapped[MIB - 1])
            assert faults_with_sigbus(
                lambda: mmap.mmap(fd, 4096, mmap.MAP_PRIVATE, mmap.PROT_READ)[0]
            )
            os.ftruncate(out, 0)
            os.lseek(out, 0, os.SEEK_SET)
            seen = {}
            for name, fd_to_test, paths in (("plain", fd, plain_path), ("direct", direct, ("direct",))):
                with mmap.mmap(-1, 4096) as aligned:
                    denied(lambda: os.preadv(fd_to_test, [aligned], 0), expected["read"]["direct"])
                for op, call in (
                    ("sendfile", lambda: os.sendfile(out, fd_to_test, 0, 4096)),
                    ("splice", lambda: os.splice(fd_to_test, write_end, 4096, offset_src=0)),
                ):
                    allowed = {expected[op][path] for path in paths}
                    seen[f"{name} {op}"] = errno.errorcode[denied(call, allowed)]
                    assert os.fstat(out).st_size == 0
                    denied(lambda: os.read(read_end, 1), errno.EAGAIN)
            print(f"{mode}: plain transfer path {'/'.join(plain_path)}; revoked {seen}; "
                  f"page sweep {expected['page_sweep_ms']} ms")
        finally:
            mapped.close()
            os.close(write_end)
            os.close(read_end)


def wait_for(path, process=None):
    deadline = time.monotonic() + 15
    while not path.exists():
        if process is not None:
            assert process.poll() is None, (path, process.returncode)
        assert time.monotonic() < deadline, path
        time.sleep(0.01)


def parallel_client(base, busy):
    path = base / "mount/data"
    revoked = (errno.EACCES, errno.ESTALE)
    teardown = (errno.ECONNABORTED, errno.ENODEV, errno.ENOTCONN, errno.EIO) if busy else ()
    with (
        source_fd(path, os.O_RDWR, revoked + teardown) as first,
        source_fd(path, os.O_RDONLY, revoked + teardown) as second,
        ThreadPoolExecutor(max_workers=DISPATCHERS) as workers,
    ):
        payload = b"\x01" * MIB
        written = workers.map(lambda _: os.pwrite(first, payload, 0), range(DISPATCHERS))
        assert list(written) == [MIB] * DISPATCHERS
        for phase, offsets in enumerate(PARALLEL_OFFSETS):
            pending = [
                workers.submit(os.pread, (first, second)[i % 2], PAGE, offset)
                for i, offset in enumerate(offsets)
            ]
            for result in pending:
                if phase == 0:
                    assert result.result(timeout=15) == b"\x01" * PAGE
                else:
                    denied(lambda: result.result(timeout=15), revoked + teardown)


def is_mounted(path):
    return any(
        row.split()[4] == str(path)
        for row in Path("/proc/self/mountinfo").read_text().splitlines()
    )


def check_dispatcher_rss(pid):
    status = Path(f"/proc/{pid}/status").read_text().splitlines()
    rss = {
        line.split(":", 1)[0]: int(line.split()[1])
        for line in status
        if line.startswith(("VmRSS:", "VmHWM:"))
    }
    print(f"{DISPATCHERS} active reads after 1 MiB writes, daemon RSS {rss['VmRSS']} KiB, "
          f"high-water RSS {rss['VmHWM']} KiB", flush=True)
    assert rss["VmHWM"] < 128 * 1024, rss


def run_parallel(daemon, busy):
    with tempfile.TemporaryDirectory(prefix="cas-parallel-") as tmp:
        base = Path(tmp)
        base.chmod(0o755)
        mount = base / "mount"
        mount.mkdir()
        signals = base / "signals"
        signals.mkdir()
        with subprocess.Popen(
            [daemon, base, str(UID), "parallel"], stderr=subprocess.PIPE, text=True
        ) as service:
            try:
                wait_for(base / "socket", service)
                with subprocess.Popen(
                    [sys.executable, __file__, "parallel-client", base, str(int(busy))],
                    user=UID,
                    group=UID,
                    extra_groups=[],
                ) as reader:
                    try:
                        for phase, offsets in enumerate(PARALLEL_OFFSETS):
                            # All callbacks must arrive before any can return.
                            for offset in offsets:
                                wait_for(signals / f"reading-{offset}", reader)
                            if phase == 0:
                                check_dispatcher_rss(service.pid)
                            else:
                                (signals / "revoke").touch()
                                wait_for(base / "applied", service)
                                if busy:
                                    service.terminate()
                                    deadline = time.monotonic() + 4
                                    while is_mounted(mount):
                                        assert service.poll() is None
                                        assert time.monotonic() < deadline, "mount stayed attached"
                                        time.sleep(0.01)
                                    assert service.poll() is None, "shutdown did not join callbacks"
                            for offset in offsets:
                                (signals / f"release-{offset}").touch()
                        assert reader.wait(timeout=15) == 0
                    finally:
                        if reader.poll() is None:
                            reader.kill()
                if not busy:
                    service.terminate()
                _, output = service.communicate(timeout=15)
                if busy:
                    assert service.returncode == 1 and "code: 16," in output, output
                else:
                    assert service.returncode == 0, output
                assert not is_mounted(mount)
                assert not (base / "socket").exists()
            finally:
                if service.poll() is None:
                    service.kill()
    print(f"parallel reads and revocation verified (busy shutdown={busy})")


def dispatch_client(base, dispatchers, expected):
    with ExitStack() as files, ThreadPoolExecutor(dispatchers) as pool:
        fds = [
            files.enter_context(source_fd(base / f"mount/data-{i}", os.O_RDONLY, (expected,)))
            for i in range(dispatchers)
        ]
        assert os.pread(fds[0], PAGE, 2 * PAGE) == b"\x01" * PAGE

        def check(fd, offset):
            before = b"\x5a" * PAGE
            out = bytearray(before)
            denied(lambda: os.preadv(fd, [out], offset), expected)
            assert out == before, "denied read changed its output buffer"

        # The controller changes authority while every worker holds prepared data.
        list(pool.map(lambda fd: check(fd, 0), fds))
        # The backend keeps admitting preparations. The reply must still be denied.
        list(pool.map(lambda fd: check(fd, PAGE), fds))


def run_dispatch(daemon, dispatchers, loss):
    expected = {"grant": errno.EACCES, "fence": errno.ESTALE}[loss]
    env = os.environ.copy()
    env.pop(MOUNT_THREADS_ENV, None)
    mode = "dispatch"
    if loss == "fence":
        env[MOUNT_THREADS_ENV] = str(dispatchers)
        mode = "dispatch-env"
    with tempfile.TemporaryDirectory(prefix="cas-dispatch-") as tmp:
        base = Path(tmp)
        base.chmod(0o755)
        mount = base / "mount"
        mount.mkdir()
        signals = base / "signals"
        signals.mkdir()
        with subprocess.Popen([daemon, base, str(UID), mode, str(dispatchers), loss], env=env) as service:
            try:
                wait_for(base / "socket", service)
                with subprocess.Popen(
                    [sys.executable, __file__, "dispatch-client", base, str(dispatchers), str(expected)],
                    user=UID,
                    group=UID,
                    extra_groups=[],
                ) as reader:
                    try:
                        for index in range(dispatchers):
                            wait_for(signals / f"prepared-{index}", reader)
                        (signals / "change").touch()
                        wait_for(base / "applied", service)
                        for index in range(dispatchers):
                            (signals / f"release-{index}").touch()
                        assert reader.wait(timeout=15) == 0
                    finally:
                        if reader.poll() is None:
                            for index in range(dispatchers):
                                (signals / f"release-{index}").touch()
                            reader.kill()
                service.terminate()
                assert service.wait(timeout=15) == 0
                assert not is_mounted(mount)
                assert not (base / "socket").exists()
            finally:
                if service.poll() is None:
                    service.kill()
    print(f"{dispatchers} dispatchers, {loss} loss: "
          f"{dispatchers} prepared and {dispatchers} later reads returned {errno.errorcode[expected]}, "
          "zero bytes copied, clean shutdown")


def run(daemon, expected, mode):
    with tempfile.TemporaryDirectory(prefix="cas-revoke-") as tmp:
        base = Path(tmp)
        base.chmod(0o755)
        (base / "mount").mkdir()
        signals = base / "signals"
        signals.mkdir()
        signals.chmod(0o700)
        os.chown(signals, UID, UID)
        with subprocess.Popen([daemon, base, str(UID), mode]) as mount:
            try:
                wait_for(base / "socket", mount)
                with subprocess.Popen(
                    [sys.executable, __file__, "client", base, json.dumps(expected), mode],
                    user=UID,
                    group=UID,
                    extra_groups=[],
                ) as reader:
                    try:
                        if mode == "readonly":
                            wait_for(base / "reached", reader)
                            (base / "revoked").touch()
                        assert reader.wait(timeout=15) == 0
                    finally:
                        if reader.poll() is None:
                            reader.kill()
            finally:
                mount.terminate()
                assert mount.wait(timeout=15) == 0


if __name__ == "__main__":
    if sys.argv[1] == "client":
        client(Path(sys.argv[2]), json.loads(sys.argv[3]), sys.argv[4])
    elif sys.argv[1] == "parallel-client":
        parallel_client(Path(sys.argv[2]), bool(int(sys.argv[3])))
    elif sys.argv[1] == "dispatch-client":
        dispatch_client(Path(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]))
    else:
        daemon = Path(sys.argv[1])
        if sys.argv[2] != "--dispatch-only":
            vectors = json.loads(Path(sys.argv[2]).read_text())
            expected = {row["op"]: row["revoked_errno_by_path"] for row in vectors["data"]}
            expected["page_sweep_ms"] = vectors["page_sweep_ms"]
            for mode in ("readonly", "writable"):
                run(daemon, expected, mode)
            for busy in (False, True):
                run_parallel(daemon, busy)
        for dispatchers in (16, 32):
            for loss in ("grant", "fence"):
                run_dispatch(daemon, dispatchers, loss)
