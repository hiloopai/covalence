"""V2 syscall and application contracts. Run one case on a disposable mount."""

import argparse
import ctypes
import errno
import fcntl
import hashlib
import json
import os
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import stat
import subprocess
import sys
import threading
import time


OWNER = 65534
OTHER = 65533
SOURCE = b"source fixture\n"
ENV = {"PATH": "/usr/bin:/bin", "LC_ALL": "C", "HOME": "/nonexistent",
       "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"}


class ContractError(Exception):
    def __init__(self, signature, detail):
        super().__init__(detail)
        self.signature = signature


def require(condition, signature, detail):
    if not condition:
        raise ContractError(signature, detail)


def expect_errno(code, operation):
    try:
        operation()
    except OSError as error:
        if error.errno != code:
            raise
    else:
        raise ContractError("unexpected-success", f"expected {errno.errorcode[code]}")


@contextmanager
def fd(path, flags, mode=0o666):
    handle = os.open(path, flags, mode)
    try:
        yield handle
    finally:
        os.close(handle)


def command(*args, check=True, **kwargs):
    result = subprocess.run(args, env=ENV, capture_output=True, text=True, **kwargs)
    print(json.dumps({"argv": args, "exit": result.returncode, "stdout": result.stdout,
                      "stderr": result.stderr}), flush=True)
    if check:
        result.check_returncode()
    return result


def git_checkout(root):
    os.chdir(root)

    def git(*args, **kwargs):
        return command("git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                       *args, **kwargs)

    init = git("init", "-b", "main", "--object-format=sha1", check=False)
    if (init.returncode == 128 and "unable to mmap" in init.stderr and "/.git/config" in init.stderr
            and "Function not implemented" in init.stderr):
        raise ContractError("git-mmap-ENOSYS", init.stderr)
    init.check_returncode()
    tracked = Path("tracked")
    tracked.write_bytes(b"first\n")
    git("add", "tracked")
    git("commit", "-m", "first")
    git("checkout", "-b", "next")
    tracked.write_bytes(b"second version\n")
    git("add", "tracked")
    git("commit", "-m", "second")
    lock = Path(".git/index.lock")
    with lock.open("xb", buffering=0) as handle:
        handle.write(b"held by fixture")
        blocked = git("checkout", "main", check=False)
        require(blocked.returncode != 0 and "index.lock" in blocked.stderr
                and "File exists" in blocked.stderr, "index-lock", "checkout bypassed index lock")
        require(lock.read_bytes() == b"held by fixture" and tracked.read_bytes() == b"second version\n",
                "index-lock", "failed checkout modified index lock or worktree")
    lock.unlink()
    git("checkout", "main")
    require(tracked.read_bytes() == b"first\n", "checkout-bytes", "wrong checkout bytes")
    require(git("status", "--porcelain").stdout == "", "git-status", "checkout was not clean")
    tracked.write_bytes(b"uncommitted\n")
    require(git("status", "--porcelain").stdout == " M tracked\n", "git-status", "dirty file missed")
    require(not lock.exists(), "index-lock", "successful Git operation leaked index.lock")


def atomic_save(root):
    target, temp = root / "document", root / ".editor.tmp"
    target.write_bytes(b"old document")
    with temp.open("xb") as stream:
        stream.write(b"new document")
        stream.flush()
        os.fsync(stream.fileno())
    ready = threading.Event()
    replaced = threading.Event()

    def read_across_rename():
        require(target.read_bytes() == b"old document", "early-save", "temp write changed destination")
        ready.set()
        while not replaced.is_set():
            require(target.read_bytes() in (b"old document", b"new document"),
                    "torn-save", "reader saw an incomplete replacement")
        require(target.read_bytes() == b"new document", "late-save", "reader did not see replacement")

    with ThreadPoolExecutor(max_workers=1) as pool:
        reader = pool.submit(read_across_rename)
        try:
            if not ready.wait(5):
                reader.result()
                raise TimeoutError("rename reader did not start")
            os.replace(temp, target)
        finally:
            replaced.set()
        reader.result()
    require(target.read_bytes() == b"new document" and not temp.exists(),
            "editor-rename", "editor rename did not replace destination")


def incremental_make(root):
    os.chdir(root)
    source = Path("input")
    source.write_bytes(b"aaa\n")
    Path("Makefile").write_bytes(b"output: input\n\tcat input > output\n")
    command("make", "output")
    require(Path("output").read_bytes() == b"aaa\n", "make-seed", "first build is incorrect")
    before = source.stat()
    built = Path("output").stat().st_mtime_ns
    time.sleep(1.1)
    with fd(source, os.O_WRONLY) as handle:
        require(os.pwrite(handle, b"bbb\n", 0) == 4, "make-write", "short source edit")
    after = source.stat()
    command("make", "output")
    output = Path("output").read_bytes()
    detail = {"before_ns": before.st_mtime_ns, "built_ns": built, "after_ns": after.st_mtime_ns,
              "after_size": after.st_size, "output": output.decode(errors="replace")}
    require(before.st_size == after.st_size == 4, "make-size", detail)
    require(not (before.st_mtime_ns == built == after.st_mtime_ns == 0 and output == b"aaa\n"),
            "epoch-stale-make", detail)
    require(after.st_mtime_ns > max(before.st_mtime_ns, built) and output == b"bbb\n",
            "incremental-make", detail)


def native_exec(root):
    os.chdir(root)
    Path("hello.c").write_text('#include <stdio.h>\nint main(void) { puts("mounted"); }\n')
    command("cc", "hello.c", "-o", "hello")
    require(Path("hello").stat().st_mode & stat.S_IXUSR, "linker-exec-bit", "linker output lacks +x")
    try:
        result = command("./hello")
    except OSError as error:
        raise ContractError(f"exec-{errno.errorcode.get(error.errno)}", str(error)) from error
    require(result.stdout == "mounted\n", "exec-output", "wrong program output")


def private_create(root):
    target = root / "secret"
    with fd(target, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600) as handle:
        os.write(handle, b"private fixture")
    require(target.read_bytes() == b"private fixture", "owner-read", "owner could not read secret")
    mode = stat.S_IMODE(target.stat().st_mode)
    # The parent driver independently tries open as OTHER even when this fails.
    require(mode != 0o644, "private-mode-0644", f"expected 0600, got {mode:04o}")
    require(mode == 0o600, "private-mode", f"expected 0600, got {mode:04o}")


def private_denied(root):
    def read():
        with (root / "secret").open("rb") as stream:
            stream.read()
    expect_errno(errno.EACCES, read)


def umask_exec(root):
    old = os.umask(0o077)
    try:
        observed = []
        for name, requested, expected in (("file", 0o666, 0o600), ("exec", 0o777, 0o700)):
            path = root / name
            with fd(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, requested):
                pass
            observed.append((stat.S_IMODE(path.stat().st_mode), expected))
        (root / "exec").chmod(0o600)
        observed.append((stat.S_IMODE((root / "exec").stat().st_mode), 0o600))
        require([mode for mode, _ in observed] != [0o644, 0o755, 0o644],
                "projected-modes", str(observed))
        require(all(mode == expected for mode, expected in observed), "umask-exec", str(observed))
    finally:
        os.umask(old)


OLD_BYTES = b"original open-file payload\x00\xff"


def check_old_bytes(handle, expected, signature):
    # Read one extra byte so a matching prefix with a wrong file length fails.
    actual = os.pread(handle, len(expected) + 1, 0)
    require(actual == expected, signature, {
        "expected_sha256": hashlib.sha256(expected).hexdigest(),
        "actual_sha256": hashlib.sha256(actual).hexdigest(),
        "expected_bytes": len(expected), "actual_bytes_read": len(actual),
    })


def edit_old_bytes(handle):
    check_old_bytes(handle, OLD_BYTES, "old-fd-original-bytes")
    prefix = b"OLD"
    require(os.pwrite(handle, prefix, 0) == len(prefix), "old-fd-short-write", "short partial overwrite")
    check_old_bytes(handle, prefix + OLD_BYTES[len(prefix):], "old-fd-edited-bytes")


def unlink_recreate(root):
    path = root / "name"
    path.write_bytes(OLD_BYTES)
    with fd(path, os.O_RDWR) as old:
        path.unlink()
        expect_errno(errno.ENOENT, path.stat)
        path.write_bytes(b"new")
        edit_old_bytes(old)
        require(os.fstat(old).st_nlink == 0 and os.fstat(old).st_ino != path.stat().st_ino
                and path.read_bytes() == b"new",
                "unlink-identity", "unlinked descriptor retargeted or reported linked")


def rename_open_target(root):
    source, target = root / "source", root / "target"
    source.write_bytes(b"new")
    target.write_bytes(OLD_BYTES)
    with fd(target, os.O_RDWR) as old, fd(source, os.O_RDONLY) as moved:
        os.replace(source, target)
        expect_errno(errno.ENOENT, source.stat)
        edit_old_bytes(old)
        require(os.fstat(old).st_nlink == 0 and os.fstat(moved).st_ino == target.stat().st_ino
                and os.fstat(old).st_ino != target.stat().st_ino and target.read_bytes() == b"new"
                and os.pread(moved, 3, 0) == b"new", "rename-identity", "descriptor retargeted")


def append(root):
    path = root / "append"
    path.touch()
    writers, records = 8, 64
    start = threading.Barrier(writers, timeout=10)

    def record(writer, number):
        return f"{writer:02}:{number:04}".encode().ljust(127, b".") + b"\n"

    def writer(index):
        with fd(path, os.O_WRONLY | os.O_APPEND) as handle:
            for number in range(records):
                start.wait()
                require(os.write(handle, record(index, number)) == 128, "append-short", "short write")

    with ThreadPoolExecutor(max_workers=writers) as pool:
        list(pool.map(writer, range(writers)))
    expected = sorted(record(w, n) for w in range(writers) for n in range(records))
    actual = path.read_bytes().splitlines(keepends=True)
    require(sorted(actual) == expected, "append-records", f"got {len(actual)} of {len(expected)} records")


def dirsync(root, *, sync_parent=os.fsync):
    left, right = root / "left", root / "right"
    left.mkdir()
    right.mkdir()
    with fd(left / "pending", os.O_CREAT | os.O_EXCL | os.O_WRONLY) as handle:
        payload = b"synced rename"
        require(os.write(handle, payload) == len(payload), "rename-short-write", "short seed write")
        os.fsync(handle)
    os.rename(left / "pending", right / "ready")
    for parent in (left, right):
        with fd(parent, os.O_RDONLY | os.O_DIRECTORY) as handle:
            sync_parent(handle)


def dirsync_readback(root):
    expect_errno(errno.ENOENT, (root / "left/pending").stat)
    require((root / "right/ready").read_bytes() == b"synced rename", "rename-sync", "wrong synced bytes")


def cookies(root, *, check_cas_fences=False):
    libc = ctypes.CDLL(None, use_errno=True)
    getdents = libc.getdents64
    getdents.argtypes = (ctypes.c_int, ctypes.c_void_p, ctypes.c_size_t)
    getdents.restype = ctypes.c_ssize_t
    expected = {f"entry-{index:04}".encode() for index in range(300)}
    for name in sorted(expected):
        (root / name.decode()).touch()

    def page(handle):
        data = ctypes.create_string_buffer(64)
        size = getdents(handle, data, len(data))
        if size < 0:
            code = ctypes.get_errno()
            raise OSError(code, os.strerror(code))
        names = []
        cursor = 0
        while cursor < size:
            length = int.from_bytes(data.raw[cursor + 16:cursor + 18], sys.byteorder)
            require(20 <= length <= size - cursor, "bad-dirent", f"record length {length}")
            names.append(data.raw[cursor + 19:cursor + length].split(b"\0", 1)[0])
            cursor += length
        return names

    with fd(root, os.O_RDONLY | os.O_DIRECTORY) as handle:
        seen = []
        while len(seen) < 12:
            early = page(handle)
            require(early, "short-readdir", "EOF before cookie checkpoint")
            seen.extend(early)
        cookie = os.lseek(handle, 0, os.SEEK_CUR)
        next_page = page(handle)
        seen.extend(next_page)
        while chunk := page(handle):
            seen.extend(chunk)
            require(len(seen) <= len(expected) + 2, "readdir-duplicates", "too many records")
        require(set(seen) == expected | {b".", b".."} and len(seen) == 302,
                "readdir-entries", "wrong initial directory listing")
        try:
            os.lseek(handle, cookie, os.SEEK_SET)
            resumed = page(handle)
        except OSError as error:
            if error.errno != errno.ESTALE:
                raise
            raise ContractError("cookie-estale", f"cookie {cookie} returned ESTALE after 302 entries") from error
        require(resumed == next_page, "directory-seek", "saved cookie did not resume at the same entries")
        if check_cas_fences:
            # Re-evict the early cookie and remember the last (recent) one.
            while page(handle):
                pass
            recent = os.lseek(handle, 0, os.SEEK_CUR)
            with fd(root, os.O_RDONLY | os.O_DIRECTORY) as fresh:
                os.lseek(fresh, cookie, os.SEEK_SET)
                expect_errno(errno.ESTALE, lambda: page(fresh))
            (root / "entry-0299").unlink()
            (root / "new-last").touch()
            os.lseek(handle, cookie, os.SEEK_SET)
            expect_errno(errno.ESTALE, lambda: page(handle))
            os.lseek(handle, recent, os.SEEK_SET)
            require(page(handle) == [b"new-last"], "recent-cookie", "lost the deleted name's boundary")


def source_read(root):
    target = root / "hello"
    require(target.read_bytes() == SOURCE and (root / "alias").readlink() == Path("hello"),
            "source-bytes", "wrong immutable file or symlink")
    require(stat.S_IMODE(target.stat().st_mode) == 0o755, "source-exec", "source executable bit lost")
    expect_errno(errno.ENOENT, (root / "missing").stat)


def source_permissions(root):
    target = root / "hello"
    os.chdir(root)
    require(os.access(target, os.R_OK | os.X_OK), "source-access", "owner lost read or execute access")
    expect_errno(errno.ENOEXEC, lambda: subprocess.run([target], check=True))
    plain = root / "g0000/n0000"
    require(not os.access(plain, os.X_OK), "source-access", "non-executable file passed X_OK")
    expect_errno(errno.EACCES, lambda: subprocess.run([plain], check=True))


def source_foreign(root):
    target = root / "hello"
    expect_errno(errno.EACCES, target.stat)
    expect_errno(errno.EACCES, target.read_bytes)
    expect_errno(errno.EACCES, lambda: target.open("rb"))
    expect_errno(errno.EACCES, lambda: os.listdir(root))
    expect_errno(errno.EACCES, lambda: os.chdir(root))
    libc = ctypes.CDLL(None, use_errno=True)
    for path in (root, target):
        require(libc.access(os.fsencode(path), os.R_OK) == -1 and ctypes.get_errno() == errno.EACCES,
                "source-foreign-access", str(path))


def source_readonly(root):
    def create():
        with fd(root / "new", os.O_WRONLY | os.O_CREAT | os.O_EXCL):
            pass
    expect_errno(errno.EROFS, create)
    expect_errno(errno.EROFS, (root / "hello").unlink)


def verify_libc_cookies(directory, entries):
    libc = ctypes.CDLL(None, use_errno=True)
    libc.opendir.argtypes = (ctypes.c_char_p,)
    libc.opendir.restype = ctypes.c_void_p
    libc.readdir64.argtypes = (ctypes.c_void_p,)
    libc.readdir64.restype = ctypes.c_void_p
    libc.telldir.argtypes = (ctypes.c_void_p,)
    libc.telldir.restype = ctypes.c_long
    libc.seekdir.argtypes = (ctypes.c_void_p, ctypes.c_long)
    libc.seekdir.restype = None
    libc.closedir.argtypes = (ctypes.c_void_p,)
    stream = libc.opendir(os.fsencode(directory))
    require(stream, "opendir", str(directory))

    def names():
        for _ in range(len(entries) + 1):
            ctypes.set_errno(0)
            record = libc.readdir64(stream)
            if not record:
                code = ctypes.get_errno()
                if code:
                    raise OSError(code, os.strerror(code))
                return
            yield ctypes.string_at(record + 19)  # d_name in Linux struct dirent64
        raise ContractError("libc-readdir", "too many directory entries")

    try:
        listing = names()
        head = [next(listing) for _ in range(12)]
        cookie = libc.telldir(stream)
        require(cookie != -1, "telldir", str(directory))
        tail = list(listing)
        require(len(head) + len(tail) == len(entries) and set(head + tail) == entries,
                "libc-readdir", "wrong initial directory listing")
        libc.seekdir(stream, cookie)
        require(list(names()) == tail, "seekdir", "saved cookie resumed at a different suffix")
    finally:
        libc.closedir(stream)


def source_cookies(root):
    verify_libc_cookies(root / "g0000", {b".", b".."} | {f"n{i:04}".encode() for i in range(1000)})


def lookups(root, count):
    # Each group shares one CAS directory's bytes but has independent path identities.
    # Keep an early FD live; do not retain any of the other inodes via open descriptors.
    with fd(root / "g0000/n0000", os.O_RDONLY) as early:
        for index in range(count):
            name = root / f"g{index // 1000:04}" / f"n{index % 1000:04}"
            try:
                result = name.stat()
            except OSError as error:
                if error.errno != errno.ENOSPC:
                    raise
                raise ContractError("lookup-enospc", {"completed": index, "requested": count}) from error
            require(stat.S_ISREG(result.st_mode) and result.st_size == 0, "lookup-entry", str(name))
        require(os.fstat(early).st_size == 0, "lookup-pinned-fd", "held FD stopped resolving")
        print(json.dumps({"lookups": count}), flush=True)


def lock_holder(root):
    path = root / "locked"
    path.write_bytes(b"locked reader")
    with fd(path, os.O_RDONLY) as handle:
        os.fsync(handle)
        with fd(root, os.O_RDONLY | os.O_DIRECTORY) as directory:
            os.fsync(directory)
        fcntl.lockf(handle, fcntl.LOCK_SH | fcntl.LOCK_NB)
        print("LOCK_READY", flush=True)
        if sys.stdin.readline() == "probe\n":
            try:
                os.pread(handle, 32, 0)
            except OSError as error:
                require(error.errno in (errno.ENOTCONN, errno.EIO), "dead-fd-errno", str(error))
                print(f"DEAD_FD_{errno.errorcode[error.errno]}", flush=True)
            else:
                raise ContractError("old-fd-live", "old mount FD returned bytes after daemon death")
            sys.stdin.readline()


def lock_contender(root, blocked):
    with fd(root / "locked", os.O_RDWR) as handle:
        if blocked:
            try:
                fcntl.lockf(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as error:
                if error.errno not in (errno.EAGAIN, errno.EACCES):
                    raise
            else:
                raise ContractError("lock-not-exclusive", "contender acquired lock while reader held it")
        else:
            fcntl.lockf(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            require(os.pread(handle, 32, 0) == b"locked reader", "lock-reopen-data", "wrong reopened bytes")


WORKER = {
    "git-checkout": git_checkout, "atomic-save": atomic_save, "incremental-make": incremental_make,
    "native-exec": native_exec, "private-create": private_create, "private-other-uid": private_denied,
    "umask-exec": umask_exec, "unlink-recreate": unlink_recreate, "rename-open-target": rename_open_target,
    "concurrent-append": append, "directory-cookies": cookies,
}
SOURCE_CASES = {"source-read": source_read, "source-readonly": source_readonly,
                "source-permissions": source_permissions,
                "source-cookies": source_cookies, "source-foreign": source_foreign}
CASES = {**WORKER, **SOURCE_CASES, "directory-fsync": dirsync,
         "directory-fsync-noop": lambda root: dirsync(root, sync_parent=lambda _: None),
         "directory-fsync-readback": dirsync_readback,
         "lock-holder": lock_holder, "lock-blocked": lambda root: lock_contender(root, True),
         "lock-reopened": lambda root: lock_contender(root, False)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", choices=(*CASES, "lookup-churn"))
    parser.add_argument("root", type=Path)
    parser.add_argument("--lookups", type=int, default=2_000_000)
    args = parser.parse_args()
    try:
        if args.case == "lookup-churn":
            lookups(args.root, args.lookups)
        else:
            CASES[args.case](args.root)
    except ContractError as error:
        print(json.dumps({"failure": error.signature, "detail": error.args[0]}), flush=True)
        return 1
    except OSError as error:
        print(json.dumps({"failure": "syscall", "errno": errno.errorcode.get(error.errno),
                          "detail": str(error)}), flush=True)
        raise
    return 0


if __name__ == "__main__":
    sys.exit(main())
