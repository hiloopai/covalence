"""Drive real Linux syscalls on a disposable checked, no-cache FUSE mount.

After revocation a direct request (`read`, or `sendfile`/`splice` of an
`O_DIRECT` descriptor) fails with the daemon's errno. `sendfile` and `splice`
of a plain descriptor fill the page cache before Linux 7.3.6 and 7.4; the test
sees that with `mincore` while authorized and then takes either fill errno from
the vectors: the reply's before 6.19, `EIO` from 6.19 through 7.3.5.
"""

from contextlib import contextmanager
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
def source_fd(path, flags):
    fd = os.open(path, flags)
    try:
        yield fd
    finally:
        try:
            os.close(fd)
        except OSError as error:
            # FUSE flush checks the grant even on close.
            if error.errno != errno.EACCES:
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
    else:
        vectors = json.loads(Path(sys.argv[2]).read_text())
        expected = {row["op"]: row["revoked_errno_by_path"] for row in vectors["data"]}
        expected["page_sweep_ms"] = vectors["page_sweep_ms"]
        for mode in ("readonly", "writable"):
            run(Path(sys.argv[1]), expected, mode)
