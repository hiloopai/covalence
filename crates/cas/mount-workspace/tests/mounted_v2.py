"""Check V2 timestamp, rename, mmap and advisory lock syscalls as the mount owner."""

import ctypes
import errno
import fcntl
import mmap
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import time

from mounted_timestamps import mounted
from mounted_compat import verify_libc_cookies


LIBC = ctypes.CDLL(None, use_errno=True)
AT_FDCWD = -100
UTIME_NOW = (1 << 30) - 1
UTIME_OMIT = (1 << 30) - 2
RENAME_NOREPLACE = 1
RENAME_EXCHANGE = 2
NS = 1_000_000_000


class Timespec(ctypes.Structure):
    _fields_ = [("seconds", ctypes.c_long), ("nanoseconds", ctypes.c_long)]


class Flock(ctypes.Structure):
    _fields_ = [("type", ctypes.c_short), ("whence", ctypes.c_short),
                ("start", ctypes.c_int64), ("length", ctypes.c_int64),
                ("pid", ctypes.c_int)]


def checked(result):
    if result == -1:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))


def expect_errno(code, run):
    try:
        run()
    except OSError as error:
        assert error.errno == code, error
    else:
        raise AssertionError(f"expected {os.strerror(code)}")


def timestamp_calls(root):
    file = root / "times"
    file.touch()
    explicit = (Timespec * 2)(Timespec(2**31, 123), Timespec(2**32, 456))
    omitted = Timespec(0, UTIME_OMIT)
    now = Timespec(0, UTIME_NOW)
    with file.open("rb") as handle:
        time.sleep(0.01)  # ext4 may reuse a clock tick across syscalls.
        before = file.stat()
        checked(LIBC.utimensat(AT_FDCWD, os.fsencode(file), explicit, 0))
        future = os.fstat(handle.fileno())
        assert (future.st_atime_ns, future.st_mtime_ns) == (2**31 * NS + 123, 2**32 * NS + 456)
        assert future.st_ctime_ns > before.st_ctime_ns

        time.sleep(0.01)
        checked(LIBC.futimens(handle.fileno(), (Timespec * 2)(omitted, Timespec(-2, 12345))))
        negative = file.stat()
        assert negative.st_atime_ns == future.st_atime_ns
        assert negative.st_mtime_ns == -2 * NS + 12345
        assert negative.st_ctime_ns > future.st_ctime_ns

        time.sleep(0.01)
        start = time.time_ns()
        checked(LIBC.utimensat(AT_FDCWD, os.fsencode(file), (Timespec * 2)(now, omitted), 0))
        updated = file.stat()
        # ext4 can round the sampled wall time back by one clock tick.
        assert start - 10_000_000 <= updated.st_atime_ns <= time.time_ns(), updated
        assert updated.st_mtime_ns == negative.st_mtime_ns
        assert updated.st_ctime_ns > negative.st_ctime_ns

        time.sleep(0.01)
        checked(LIBC.futimens(handle.fileno(), (Timespec * 2)(now, now)))
        both = os.fstat(handle.fileno())
        assert both.st_atime_ns == both.st_mtime_ns
        assert both.st_ctime_ns > updated.st_ctime_ns

        checked(LIBC.futimens(handle.fileno(), (Timespec * 2)(omitted, omitted)))
        after = file.stat()
        assert (after.st_atime_ns, after.st_mtime_ns, after.st_ctime_ns) == (
            both.st_atime_ns, both.st_mtime_ns, both.st_ctime_ns)


def rename_calls(root, control):
    left, right = root / "left", root / "right"
    left.mkdir()
    right.mkdir()
    src, dst = left / "src", right / "dst"
    src.mkdir()
    assert (left.stat().st_nlink, right.stat().st_nlink) == (3, 2)
    assert (src / "..").stat().st_ino == left.stat().st_ino
    src.rename(dst)
    assert (left.stat().st_nlink, right.stat().st_nlink) == (2, 3)
    assert (dst / "..").stat().st_ino == right.stat().st_ino

    src, dst = left / "file", right / "file"
    src.write_bytes(b"left")
    dst.write_bytes(b"right")

    def rename_flags(flags):
        checked(LIBC.renameat2(AT_FDCWD, os.fsencode(src), AT_FDCWD, os.fsencode(dst), flags))

    expect_errno(errno.EEXIST, lambda: rename_flags(RENAME_NOREPLACE))
    if control:
        rename_flags(RENAME_EXCHANGE)
        assert (src.read_bytes(), dst.read_bytes()) == (b"right", b"left")
        rename_flags(RENAME_EXCHANGE)
    else:
        expect_errno(errno.EOPNOTSUPP, lambda: rename_flags(RENAME_EXCHANGE))
    assert (src.read_bytes(), dst.read_bytes()) == (b"left", b"right")
    dst.unlink()
    rename_flags(RENAME_NOREPLACE)
    assert not src.exists() and dst.read_bytes() == b"left"


def mmap_calls(root, control):
    file = root / "mapped"
    file.write_bytes(b"x" * mmap.PAGESIZE)
    with file.open("r+b") as handle:
        with mmap.mmap(handle.fileno(), 0, flags=mmap.MAP_PRIVATE) as private:
            assert private[0] == ord("x")
            private[0] = ord("p")
            assert os.pread(handle.fileno(), 1, 0) == b"x"

        def shared():
            return mmap.mmap(handle.fileno(), 0, flags=mmap.MAP_SHARED)

        if control:
            with shared() as mapped:
                mapped[0] = ord("s")
                assert os.pread(handle.fileno(), 1, 0) == b"s"
        else:
            expect_errno(errno.ENODEV, shared)


def lock_calls(root, ofd):
    path = root / ("ofd" if ofd else "posix")
    path.touch()
    setlk, setlkw, getlk = (
        (fcntl.F_OFD_SETLK, fcntl.F_OFD_SETLKW, fcntl.F_OFD_GETLK) if ofd else
        (fcntl.F_SETLK, fcntl.F_SETLKW, fcntl.F_GETLK))
    lock = bytes(Flock(fcntl.F_WRLCK, os.SEEK_SET, 0, 1, 0))
    unlock = bytes(Flock(fcntl.F_UNLCK, os.SEEK_SET, 0, 1, 0))
    owner = os.getpid()
    with path.open("r+b") as holder:
        # The second open is independent even in the OFD case.
        fcntl.fcntl(holder, setlk, lock)
        reader, writer = socket.socketpair()
        with reader, writer:
            child = os.fork()
            if child == 0:
                try:
                    reader.close()
                    holder.close()
                    with path.open("r+b") as contender:
                        conflict = Flock.from_buffer_copy(fcntl.fcntl(contender, getlk, lock))
                        assert conflict.type == fcntl.F_WRLCK
                        assert conflict.pid == (-1 if ofd else owner), conflict.pid
                        try:
                            fcntl.fcntl(contender, setlk, lock)
                        except OSError as error:
                            assert error.errno in (errno.EACCES, errno.EAGAIN), error
                        else:
                            raise AssertionError("conflicting lock succeeded")
                        writer.sendall(b"w")
                        fcntl.fcntl(contender, setlkw, lock)
                        writer.sendall(b"a")
                except BaseException:
                    import traceback
                    traceback.print_exc()
                    os._exit(1)
                os._exit(0)
            writer.close()
            reader.settimeout(5)
            try:
                assert reader.recv(1) == b"w"
                assert not select.select([reader], [], [], 0.05)[0], "SETLKW did not block"
                fcntl.fcntl(holder, setlk, unlock)
                assert reader.recv(1) == b"a"
            finally:
                holder.close()
                _, status = os.waitpid(child, 0)
            assert os.waitstatus_to_exitcode(status) == 0, status


def worker(root, control):
    timestamp_calls(root)
    print("utimensat/futimens, NOW/OMIT, negative time, Y2038 and ctime: pass", flush=True)
    rename_calls(root, control)
    print("rename flags, directory parents and link counts: pass", flush=True)
    mmap_calls(root, control)
    print("private and shared writable mmap: pass", flush=True)
    for ofd in (False, True):
        lock_calls(root, ofd)
        print(f"{'OFD' if ofd else 'POSIX'} GETLK/SETLK/SETLKW: pass", flush=True)
    directory = root / "cookies"
    directory.mkdir()
    entries = {f"entry-{index:04}".encode() for index in range(300)}
    for name in sorted(entries):
        (directory / os.fsdecode(name)).touch()
    verify_libc_cookies(directory, entries | {b".", b".."})
    print("telldir/seekdir after reading past 128 names: pass", flush=True)


def run_worker(root, control=False):
    owner = 65534
    subprocess.run([sys.executable, "-B", __file__, "--worker", root, str(int(control))],
                   user=owner, group=owner, extra_groups=[], timeout=30, check=True)


def main(daemon, control=None):
    if control is not None:
        print("ext4", flush=True)
        run_worker(Path(control), control=True)
    for profile in ("timestamps", "worker"):
        print(profile, flush=True)
        with tempfile.TemporaryDirectory(prefix="cas-v2-") as tmp:
            root = Path(tmp)
            root.chmod(0o755)
            state = root / "state"
            state.mkdir(mode=0o700)
            with mounted(Path(daemon).resolve(), root, state, False,
                         create_op=f"create-empty-{profile}") as mount:
                run_worker(mount)


if __name__ == "__main__":
    if sys.argv[1] == "--worker":
        worker(Path(sys.argv[2]), bool(int(sys.argv[3])))
    else:
        main(*sys.argv[1:])
