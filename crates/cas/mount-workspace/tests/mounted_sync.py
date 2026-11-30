"""Run as root on a disposable Linux FUSE host: python3 mounted_sync.py CASFS_WORKSPACE."""

import argparse
import ctypes
import errno
import os
from pathlib import Path
import select
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing, contextmanager


UID = 65534
WORKSPACE = f"{1:032x}"
TIMEOUT = 12
ENV = {"PATH": "/usr/bin:/bin", "LC_ALL": "C"}
SEED = b"old"
MNT_DETACH = 2
UMOUNT_NOFOLLOW = 8


def client(action, path, flag, kind, expected):
    os.setgroups([])
    os.setgid(UID)
    os.setuid(UID)
    payload = f"{flag}/{kind} sync data".encode()
    if action == "read":
        try:
            data = path.read_bytes()
        except FileNotFoundError:
            data = None
        valid = (SEED,) if kind == "existing" else (None, b"")
        if expected == "accepted":
            valid = (payload,)
        if data not in valid:
            raise RuntimeError("mounted data does not match the write outcome")
        return

    if kind == "existing":
        with path.open("xb", buffering=0) as seed:
            if seed.write(SEED) != len(SEED):
                raise RuntimeError("short seed write")
            os.fsync(seed.fileno())
    flags = os.O_WRONLY | getattr(os, flag)
    if kind == "create":
        flags |= os.O_CREAT | os.O_EXCL
    try:
        descriptor = os.open(path, flags, 0o600)
    except OSError as error:
        if error.errno != errno.EOPNOTSUPP:
            raise
        print("open-refused", flush=True)
        return
    try:
        print("open", flush=True)
        if os.read(0, 1) != b"w":
            raise RuntimeError("write not requested")
        try:
            written = os.write(descriptor, payload)
        except OSError as error:
            if error.errno != errno.EOPNOTSUPP:
                raise
            outcome = "write-refused"
        else:
            if written != len(payload):
                raise RuntimeError(f"short sync write: {written}/{len(payload)}")
            outcome = "accepted"
        print(outcome, flush=True)
        os.read(0, 1)
    finally:
        os.close(descriptor)


def stop(process):
    if process.poll() is None:
        process.kill()
    process.wait(timeout=TIMEOUT)


@contextmanager
def helper(action, path, flag, kind, expected=""):
    process = subprocess.Popen(
        [sys.executable, "-I", "-B", __file__, "--client", action, str(path), flag, kind, expected],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=ENV,
    )
    try:
        yield process
    finally:
        stop(process)
        process.stdin.close()
        process.stdout.close()


def message(worker):
    if not select.select([worker.stdout], [], [], TIMEOUT)[0]:
        raise TimeoutError("sync syscall helper did not reply")
    reply = os.read(worker.stdout.fileno(), 64).decode().strip()
    if not reply:
        raise RuntimeError("sync syscall helper exited without a result")
    return reply


def mount_entry(path):
    entries = map(str.split, Path("/proc/self/mountinfo").read_text().splitlines())
    matches = [entry for entry in entries if entry[4] == str(path)]
    if len(matches) > 1:
        raise RuntimeError(f"stacked mounts at {path}; refusing to detach")
    if not matches:
        return None
    entry = matches[0]
    fstype = entry[entry.index("-") + 1]
    if fstype != "fuse" and not fstype.startswith("fuse."):
        raise RuntimeError(f"unexpected filesystem {fstype} at {path}")
    return entry[0]


def detach(path, original):
    current = mount_entry(path)
    if current is None:
        return
    if original is not None and current != original:
        raise RuntimeError(f"mount ID changed at {path}; refusing to detach")
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.umount2(os.fsencode(path), MNT_DETACH | UMOUNT_NOFOLLOW) != 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code), path)
    if mount_entry(path) is not None:
        raise RuntimeError(f"mount still attached at {path}")


@contextmanager
def daemon(binary, parent, operation):
    mount = parent / operation
    mount.mkdir(mode=0o700)
    socket = parent / (operation + ".sock")
    process = subprocess.Popen(
        [binary, operation, parent / "state", WORKSPACE, mount, socket, str(UID), str(UID)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=ENV,
    )
    original = None
    try:
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise RuntimeError(f"{operation} daemon exited {process.returncode} before readiness")
            original = mount_entry(mount)
            if original is not None and socket.is_socket():
                break
            time.sleep(0.05)
        else:
            raise TimeoutError(f"{operation} mount/socket not ready")
        yield process, mount / "probe"
    finally:
        stop(process)
        detach(mount, original)


def journal(parent):
    path = parent / "state" / "workspaces" / WORKSPACE / "journal.sqlite"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=2)) as db:
        revision, synced = db.execute("SELECT revision, synced FROM ws_state WHERE id=1").fetchone()
        return revision, synced


def verify(path, flag, kind, outcome):
    with helper("read", path, flag, kind, outcome) as reader:
        if reader.wait(timeout=TIMEOUT) != 0:
            raise RuntimeError("UID 65534 readback failed")


def run_case(binary, flag, kind):
    parent = Path(tempfile.mkdtemp(prefix="casfs-sync-", dir="/tmp"))
    parent.chmod(0o711)
    (parent / "state").mkdir(mode=0o700)
    durable = True
    try:
        with daemon(binary, parent, "create-empty") as (process, path):
            with helper("write", path, flag, kind) as writer:
                outcome = message(writer)
                if outcome == "open":
                    before, _ = journal(parent)
                    os.write(writer.stdin.fileno(), b"w")
                    outcome = message(writer)
                    if outcome not in ("accepted", "write-refused"):
                        raise RuntimeError(f"unexpected write outcome {outcome}")
                    if outcome == "accepted":
                        revision, synced = journal(parent)
                        print(f"fd=open before={before} revision={revision} synced={synced}", flush=True)
                        durable = revision > before and synced == revision
                    if writer.poll() is not None:
                        raise RuntimeError("writer exited before crash")
                elif outcome != "open-refused":
                    raise RuntimeError(f"unexpected open outcome {outcome}")
                if outcome != "accepted":
                    verify(path, flag, kind, outcome)
                process.kill()
                if process.wait(timeout=TIMEOUT) != -signal.SIGKILL:
                    raise RuntimeError("daemon did not die from SIGKILL")
        with daemon(binary, parent, "open-existing") as (_, path):
            verify(path, flag, kind, outcome)
    except BaseException:
        print(f"failed case; retained {parent}", file=sys.stderr, flush=True)
        raise
    shutil.rmtree(parent)
    if not durable:
        raise RuntimeError("SIGKILL/reopen preserved bytes, but synced did not reach the new revision before close")
    print(f"PASS {flag}/{kind}: {outcome}, SIGKILL/reopen verified", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("daemon", type=Path)
    binary = parser.parse_args().daemon.resolve(strict=True)
    if sys.platform != "linux" or os.geteuid() != 0:
        parser.error("requires root on a disposable Linux FUSE host")
    host = os.uname()
    print(f"host={host.nodename} kernel={host.release} arch={host.machine} launcher_uid=0 "
          f"client_uid={UID} transport=mounted-FUSE/open+write", flush=True)
    failed = False
    for flag in ("O_SYNC", "O_DSYNC"):
        for kind in ("existing", "create"):
            print(f"case={flag}/{kind}", flush=True)
            try:
                run_case(binary, flag, kind)
            except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
                print(f"FAIL {flag}/{kind}: {error}", file=sys.stderr, flush=True)
                failed = True
    return int(failed)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--client"]:
        action, target, flag, kind, expected = sys.argv[2:]
        client(action, Path(target), flag, kind, expected)
    else:
        sys.exit(main())
