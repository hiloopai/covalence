#!/usr/bin/env python3
"""Mounted nanosecond stat and same-size incremental-build oracles (Linux)."""

import argparse
import contextlib
import errno
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time


def run(*argv, cwd=None, env=None):
    proc = subprocess.run(argv, cwd=cwd, env=env, text=True, capture_output=True, timeout=60)
    if proc.returncode:
        raise RuntimeError(f"{argv[0]} exit {proc.returncode}: {proc.stderr[-1500:]}")
    return proc.stdout


def ns(stat):
    return stat.st_mtime_ns, stat.st_ctime_ns


def data_changed(before, after):
    assert all(a > b for b, a in zip(ns(before), ns(after))), (ns(before), ns(after))


def metadata_changed(before, after):
    assert after.st_mtime_ns == before.st_mtime_ns, (ns(before), ns(after))
    assert after.st_ctime_ns > before.st_ctime_ns, (ns(before), ns(after))


def create_times(root):
    # mkdir/00.t and open/00.t #30: compare the child's atime with the
    # parent's ctime from before creation. Observe the empty file before I/O.
    observed = {}
    for name in ("dir", "file", "symlink", "mknod"):
        before = root.stat().st_ctime_ns
        time.sleep(0.025)  # Let a native filesystem clock tick.
        path = root / name
        if name == "dir":
            path.mkdir()
        elif name == "symlink":
            path.symlink_to("absent")  # lstat must observe the link itself.
        elif name == "mknod":
            os.mknod(path, stat.S_IFREG | 0o644)
        else:
            fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644)
            try:
                by_fd, by_path = os.fstat(fd), path.stat()
                assert by_fd.st_ino == by_path.st_ino
                assert (by_fd.st_atime_ns, *ns(by_fd)) == (by_path.st_atime_ns, *ns(by_path))
            finally:
                os.close(fd)
        st = path.lstat()
        observed[name] = [before, st.st_atime_ns, st.st_mtime_ns, st.st_ctime_ns]
        assert before < st.st_atime_ns == st.st_mtime_ns == st.st_ctime_ns, observed
    return observed


def attrs(root):
    control = os.environ.get("CAS_TIMESTAMP_CONTROL")

    def tick():
        # Native filesystems can reuse a wall-clock tick across syscalls.
        # The CAS regression must pass immediately without this delay.
        if control:
            time.sleep(0.025)

    a, b = root / "a", root / "b"
    a.mkdir()
    b.mkdir()
    file, target = a / "input", b / "output"
    file.write_bytes(b"aaaa")
    target.write_bytes(b"old!")
    fd = os.open(file, os.O_RDWR)
    other = os.open(target, os.O_RDONLY)
    try:
        old = file.stat()  # Prime both path and FD observations before writing.
        assert ns(os.fstat(fd)) == ns(old)
        tick()
        assert os.pwrite(fd, b"bbbb", 0) == 4
        written = file.stat()
        assert written.st_size == old.st_size == 4
        data_changed(old, written)
        assert ns(os.fstat(fd)) == ns(written)
        tick()
        os.ftruncate(fd, 4)  # Same-size truncate still changes both timestamps.
        truncated = os.fstat(fd)
        data_changed(written, truncated)
        tick()
        os.fchmod(fd, 0o755)
        mode = file.stat()
        metadata_changed(truncated, mode)

        dir_before = a.stat()
        assert dir_before.st_mode & 0o777 == 0o755
        tick()
        os.chmod(a, 0o755)
        dir_after = a.stat()
        metadata_changed(dir_before, dir_after)
        assert dir_after.st_mode == dir_before.st_mode

        assert (mode.st_uid, mode.st_gid) == (os.getuid(), os.getgid())
        tick()
        os.chown(file, os.getuid(), os.getgid())
        owner = file.stat()
        metadata_changed(mode, owner)
        assert (owner.st_uid, owner.st_gid) == (mode.st_uid, mode.st_gid)
        assert ns(os.fstat(fd)) == ns(owner)

        parents = dir_after, b.stat()
        previous_target = os.fstat(other)
        tick()
        file.rename(target)
        moved = target.stat()
        assert moved.st_ino == old.st_ino
        metadata_changed(owner, moved)
        held_target = os.fstat(other)
        if not control or control == "ext4":
            metadata_changed(previous_target, held_target)
        data_changed(parents[0], a.stat())
        data_changed(parents[1], b.stat())
        assert ns(os.fstat(fd)) == ns(moved)
        target.rename(target)
        assert ns(target.stat()) == ns(moved)

        copy = b / "hardlink"
        if control:
            tick()
            os.link(target, copy)
            if control == "ext4":
                metadata_changed(moved, target.stat())
            assert copy.stat().st_ino == moved.st_ino
        else:
            try:
                os.link(target, copy)
            except OSError as exc:
                assert exc.errno == errno.EOPNOTSUPP, exc
            else:
                raise AssertionError("source profile unexpectedly allowed a hardlink")
            assert ns(target.stat()) == ns(moved)

        before = target.stat()
        tick()
        os.close(os.open(target, os.O_WRONLY | os.O_TRUNC))
        emptied = target.stat()
        assert emptied.st_size == 0
        data_changed(before, emptied)
        return {"write_before_ns": ns(old), "write_after_ns": ns(written), "rename_ns": ns(moved),
                "dir_chmod_before_ns": ns(dir_before), "dir_chmod_after_ns": ns(dir_after),
                "same_owner_before_ns": ns(mode), "same_owner_after_ns": ns(owner),
                "replaced_before_ns": ns(previous_target), "replaced_after_ns": ns(held_target)}
    finally:
        os.close(other)
        os.close(fd)


def build(root, tool):
    source, output = root / "input", root / "output"
    source.write_bytes(b"aaa\n")
    if tool == "make":
        (root / "Makefile").write_text("output: input\n\tcat input > output\n")
    else:
        (root / "build.ninja").write_text("rule copy\n  command = cat $in > $out\n"
                                          "build output: copy input\n")
    run(tool, "output", cwd=root)
    assert output.read_bytes() == b"aaa\n"
    before = source.stat()
    built = output.stat().st_mtime_ns
    if os.environ.get("CAS_TIMESTAMP_CONTROL"):
        time.sleep(0.025)  # Let the native clock tick; never delay the CAS arm.
    with source.open("r+b", buffering=0) as handle:
        assert os.pwrite(handle.fileno(), b"bbb\n", 0) == 4
    after = source.stat()
    run(tool, "output", cwd=root)
    detail = dict(before_ns=before.st_mtime_ns, built_ns=built, after_ns=after.st_mtime_ns,
                  size=after.st_size, output=output.read_text())
    assert after.st_size == before.st_size == 4, detail
    assert after.st_mtime_ns > max(before.st_mtime_ns, built) and detail["output"] == "bbb\n", detail
    return detail


def lua(root, split):
    # Compare the same bytes, command, and runtime marker across builds.
    src = root / "src/lua.c"
    original = src.read_bytes()
    edited = original.replace(b'"LUA_INIT"', b'"LUB_INIT"', 1)
    assert edited != original and len(edited) == len(original)
    src.write_bytes(edited)
    try:
        output = root / "src/lua"
        env = {**os.environ, "LUB_INIT": "print('MOUNT-BUILD-OK')"}
        make_output = (run("make", "-j2", "lua.o", cwd=root / "src") if split
                       else run("make", "-j2", "generic", cwd=root))
        tus = [line for line in make_output.splitlines() if " -c " in line]
        assert len(tus) == 1 and "lua.c" in tus[0], f"expected only lua.c to rebuild: {tus}"
        if split:
            # gVisor may not mmap or exec the mount. Compile on the mount,
            # then link and execute on the local filesystem as a separate oracle.
            with tempfile.TemporaryDirectory(prefix="lua-link-") as tmp:
                for name in ("lua.o", "liblua.a"):
                    shutil.copyfile(root / "src" / name, Path(tmp) / name)
                run("gcc", "-o", "lua", "lua.o", "liblua.a", "-lm", cwd=tmp)
                marker = run("./lua", "-e", "", cwd=tmp, env=env)
        else:
            marker = run(output, "-e", "", cwd=root, env=env)
        assert marker == "MOUNT-BUILD-OK\n", marker
        return {"rebuilt_translation_units": len(tus), "marker": marker.strip(), "split": split}
    finally:
        src.write_bytes(original)


def worker(root, cases):
    failed = False
    for case in cases:
        try:
            if case in ("lua", "lua-split"):
                detail = lua(root, split=case == "lua-split")
            else:
                directory = root / case
                directory.mkdir()
                if case == "create-times":
                    detail = create_times(directory)
                elif case == "attrs":
                    detail = attrs(directory)
                else:
                    detail = build(directory, case)
            record = dict(case=case, status="pass", **detail)
        except (AssertionError, OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            failed = True
            record = dict(case=case, status="fail", detail=repr(exc))
        print(json.dumps(record), flush=True)
    return int(failed)


@contextlib.contextmanager
def mounted(daemon, root, state, seeded, *, owner=(65534, 65534), options=(), create_op="create-empty"):
    mount, sock = root / "mount", root / "control.sock"
    mount.mkdir()
    proc = subprocess.Popen([daemon, "open-existing" if seeded else create_op, state,
                             "0" * 31 + "1", mount, sock, *map(str, owner), *options])
    try:
        for _ in range(200):
            if mount.is_mount() and sock.is_socket():
                break
            if proc.poll() is not None:
                raise RuntimeError(f"daemon exited {proc.returncode} before mount")
            time.sleep(0.05)
        else:
            raise RuntimeError("timed out waiting for mount")
        yield mount
    finally:
        if proc.poll() is None:
            proc.send_signal(signal.SIGTERM)
        try:
            exitcode = proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            exitcode = proc.wait()
        detached = not mount.is_mount()
        if not detached:
            subprocess.run(["umount", "-l", mount], check=True, timeout=5)
        print(json.dumps(dict(daemon_exit=exitcode, detached_by_daemon=detached)), flush=True)
        if not detached:
            raise RuntimeError("mount did not detach on daemon shutdown")
        if exitcode:
            raise RuntimeError(f"mount daemon exited {exitcode}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", default=["create-times", "attrs", "make", "ninja"])
    parser.add_argument("--daemon", type=Path, help="mount and run cases as UID/GID 65534")
    parser.add_argument("--state", type=Path, help="existing seeded state (for the Lua rebuild check)")
    parser.add_argument("--control", type=Path, help="run as UID/GID 65534 on this existing native directory")
    parser.add_argument("--root", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.root:
        return worker(args.root, args.cases)

    def as_worker(mount, control=""):
        return subprocess.run([sys.executable, "-I", "-B", Path(__file__).resolve(),
                               "--root", mount, *args.cases], user=65534, group=65534, extra_groups=[],
                              env={**os.environ, "CAS_TIMESTAMP_CONTROL": control},
                              timeout=360).returncode

    if args.control:
        root = args.control.resolve()
        return as_worker(root, control=run("findmnt", "-T", root, "-no", "FSTYPE").strip())
    if not args.daemon:
        parser.error("choose --daemon or --control")
    with tempfile.TemporaryDirectory(prefix="cas-ts-") as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        state = args.state.resolve() if args.state else root / "state"
        with mounted(args.daemon.resolve(), root, state, args.state is not None) as mount:
            return as_worker(mount)


if __name__ == "__main__":
    sys.exit(main())
