"""V2 control parity fixture. Root prepares the worker; all controls run as ordinary UIDs.

Linux x86_64 (ioctl numbers are checked against the C header by the runner).
The worker owns a private, non-propagating mount namespace. The client stays
outside it and uses SCM_RIGHTS, including for actual directory ioctls.
"""

import array
import errno
import fcntl
import json
import os
from pathlib import Path
import select
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "mount/clients"))
from socket_checks import exchange
from workspace import Mount, fork as sdk_fork, release_child

ROOT = "d3e400001234567889abcdef00000001"
TENANT = "4f00000000000000000000000000aa01"
BASE = 0xC200C700  # Linux asm-generic _IOWR(0xc7,0,512)


def frame(request=b""):
    f = bytearray(512)
    struct.pack_into("<HH", f, 0, 2, 512)
    f[8 : 8 + len(request)] = request
    return f


def req(i):
    return struct.pack("<QQ", int(os.environ["ISSUED"]), i)


def packet(path, cmd, body=b"", fds=()):
    e, result, rights = exchange(str(path), struct.pack("<I", cmd) + body, fds)
    if e:
        assert not result and not rights
        raise OSError(e, os.strerror(e))
    return result, rights


def must_fail(code, op):
    try:
        op()
    except OSError as e:
        assert e.errno == code, (e.errno, code)
    else:
        raise AssertionError(f"expected errno {code}")


def client(base, method, phase):
    assert os.getuid() in (65533, 65534)
    path = base / "control"

    def call(p, fd, nr, f):
        if method == "ioctl":
            f = bytearray(f)
            fcntl.ioctl(fd, BASE + nr, f, True)
            return f
        return packet(p, BASE + nr, f, [fd])[0]

    if phase == "denied":
        must_fail(errno.EACCES, lambda: packet(path, 0))
        return
    if phase == "vector":
        v = json.loads(os.environ["VECTOR"])
        try:
            (root,) = packet(path, 0)[1]
            m = Mount(path, root, method)
            raw = m.control(5, frame())[56:120]
            basis = {
                "tree": ("tree", raw[1 : 1 + raw[0]]),
                "current": ("current", b""),
            }[v["basis"]]
            dest = os.open(base / "slots" / v["slot"], os.O_RDONLY | os.O_DIRECTORY)
            child, fd = sdk_fork(m, basis, dest, req(51))
            assert Mount(base / ("control-" + v["slot"]), fd, method).info()[1] == child
            print(json.dumps(child.hex()))
        except OSError as e:
            print(json.dumps(errno.errorcode[e.errno]))
        return
    (root,) = packet(path, 0)[1]
    if phase == "concurrent-forks":
        parent = Mount(path, root, method)
        receipt = req(100)
        snapshot = frame(receipt)
        struct.pack_into("<II", snapshot, 32, 3, 1)
        parent.control(7, snapshot)

        def child(index):
            target = os.open(base / "slots" / str(index), os.O_RDONLY | os.O_DIRECTORY)
            try:
                workspace, fd = sdk_fork(parent, ("receipt", receipt), target, req(101 + index))
                os.close(fd)
                return workspace
            finally:
                os.close(target)

        with ThreadPoolExecutor(max_workers=8) as pool:
            children = list(pool.map(child, range(8)))
        assert len(set(children)) == 8
        for workspace in children:
            release_child(parent, workspace)
        os.close(root)
        return
    if phase == "revocation":
        target = os.open(base / "slots/left", os.O_RDONLY | os.O_DIRECTORY)
        h = packet(path, 2, fds=[root, target])[0]
        f = frame(req(1))
        f[32:40] = h
        f[40:104] = call(path, root, 5, frame())[56:120]
        print("armed", flush=True)
        assert input() == "revoked"
        must_fail(errno.EACCES, lambda: call(path, root, 6, f))
        must_fail(
            errno.EACCES,
            lambda: packet(path, 3, bytes.fromhex(os.environ["OLD_TICKET"]), [root]),
        )
        return
    info = call(path, root, 5, frame())
    assert info[192:208].hex() == ROOT and struct.unpack_from("<Q", info, 208)[0] == 600

    def fork(
        p, parent, slot, rid, at=0, arg=info[56:120], want_ticket=False, discard=False
    ):
        d = os.open(base / "slots" / slot, os.O_RDONLY | os.O_DIRECTORY)
        try:
            if not discard and not want_ticket:
                basis = [
                    ("tree", arg[1 : 1 + arg[0]] if arg else b""),
                    ("receipt", arg),
                    ("current", b""),
                ][at]
                return sdk_fork(Mount(p, parent, method), basis, d, rid)
            handle = packet(p, 2, fds=[parent, d])[0]
        finally:
            os.close(d)
        f = frame(rid)
        f[32:40] = handle
        struct.pack_into("<I", f, 104, at)
        if at == 0:
            f[40:104] = arg
        if at == 1:
            f[112:128] = arg
        if discard and method == "socket":
            # Disconnect immediately after send; neither response nor ticket reaches client.
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
                peer.connect(str(p))
                peer.sendmsg(
                    [struct.pack("<I", BASE + 6), f],
                    [
                        (
                            socket.SOL_SOCKET,
                            socket.SCM_RIGHTS,
                            array.array("i", [parent]),
                        )
                    ],
                )
                return
        reply = call(p, parent, 6, f)
        if discard:
            os._exit(
                0
            )  # kernel delivered to this process; application never recorded it
        ticket = bytes(reply[48:56])
        child = bytes(reply[32:48])
        if want_ticket:
            return ticket
        (fd,) = packet(p, 3, ticket, [parent])[1]
        assert call(base / f"control-{slot}", fd, 5, frame())[192:208] == child
        return child, fd

    def snapshot(slot, fd, rid, basis=3):
        f = frame(rid)
        struct.pack_into("<II", f, 32, basis, 1)
        return bytes(call(base / f"control-{slot}", fd, 7, f))

    if phase == "revoked-redeem":
        ticket = fork(path, root, "left", req(71), want_ticket=True)
        print("armed", flush=True)
        assert input() == "revoked"
        # packet() also asserts the denied SCM_RIGHTS message carries no FD.
        must_fail(errno.EACCES, lambda: packet(path, 3, ticket, [root]))
        return
    if phase == "contention-setup":
        child, fd = fork(path, root, "left", req(61))
        os.close(fd)
        print(json.dumps(child.hex()))
        return
    if phase.startswith("contention-"):
        child = bytes.fromhex(os.environ["CHILD"])
        release = lambda: release_child(Mount(path, root, method), child)
        if phase in ("contention-prepare", "contention-busy"):
            sock = base / "control-left"
            (held,) = packet(sock, 0)[1]
            must_fail(errno.EAGAIN if phase == "contention-prepare" else errno.EBUSY, release)
            assert Mount(sock, held, method).info()[1] == child
            os.close(held)
            if phase == "contention-prepare":
                must_fail(errno.EAGAIN, release)  # even with no outstanding reference
        elif phase == "contention-clear":
            must_fail(errno.EAGAIN, release)
            assert not (base / "control-left").exists()
        elif phase == "contention-first-clear-fault":
            must_fail(errno.EIO, release)
            assert not (base / "control-left").exists()
        else:
            assert phase == "contention-retry"
            release()
            must_fail(errno.ENOENT, release)
        return
    if phase in ("busy-close", "busy-kill"):
        parent = Mount(path, root, method)
        child, fd = fork(path, root, "left", req(60))
        held = os.open("held", os.O_CREAT | os.O_RDWR, 0o600, dir_fd=fd)
        os.close(fd)
        must_fail(errno.EBUSY, lambda: release_child(parent, child))
        os.write(held, b"still mounted")
        assert os.pread(held, 13, 0) == b"still mounted"
        if phase == "busy-close":
            os.close(held)
            release_child(parent, child)
            must_fail(errno.ENOENT, lambda: release_child(parent, child))
            return
        ticket = fork(path, root, "left", req(60), want_ticket=True)
        os.close(held)
        # An unredeemed right is itself a kernel reference. A busy release
        # through the legacy verb must not cancel it or change its identity.
        must_fail(errno.EBUSY, lambda: packet(path, 4, child, [root]))
        (fd,) = packet(path, 3, ticket, [root])[1]
        assert Mount(base / "control-left", fd, method).info()[1] == child
        ticket = fork(path, root, "left", req(60), want_ticket=True)
        must_fail(errno.EBUSY, lambda: release_child(parent, child))
        print(json.dumps([child.hex(), ticket.hex()]), flush=True)
        assert input() == "killed"
        os.close(fd)
        return
    if phase == "busy-recovered":
        parent = Mount(path, root, method)
        child = bytes.fromhex(os.environ["CHILD"])
        must_fail(errno.ETIMEDOUT, lambda: packet(path, 3, bytes.fromhex(os.environ["OLD_TICKET"]), [root]))
        must_fail(errno.ENOENT, lambda: release_child(parent, bytes(16)))
        release_child(parent, child)
        must_fail(errno.ENOENT, lambda: release_child(parent, child))
        assert not (base / "control-left").exists()
        return

    if phase == "health":
        (left,) = packet(base / "control-left", 0)[1]
        assert (
            call(base / "control-left", left, 5, frame())[192:208].hex()
            == os.environ["CHILD"]
        )
        return
    if phase == "release":
        child = bytes.fromhex(os.environ["CHILD"])
        parent = Mount(path, root, method)
        (left,) = packet(base / "control-left", 0)[1]
        nested = Mount(base / "control-left", left, method)
        must_fail(errno.ENOENT, lambda: release_child(nested, child))
        grandchild, fd = fork(nested.path, left, "dirty", req(54))
        os.close(fd)
        must_fail(errno.EBUSY, lambda: release_child(parent, child))
        release_child(nested, grandchild)
        os.close(left)
        release_child(parent, child)
        assert not (base / "control-left").exists()
        replacement, fd = fork(path, root, "left", req(53))
        assert replacement != child
        os.close(fd)
        must_fail(errno.ENOENT, lambda: release_child(parent, child))
        release_child(parent, replacement)
        assert not (base / "control-left").exists()
        return

    if phase == "lost":
        fork(path, root, "left", req(1), discard=True)
        return
    if phase == "foreign-ticket":
        must_fail(
            errno.ETIMEDOUT,
            lambda: packet(path, 3, bytes.fromhex(os.environ["OLD_TICKET"]), [root]),
        )
        return
    left, a = fork(path, root, "left", req(1))
    right, b = fork(path, root, "right", req(2))
    assert left != right and left.hex() != ROOT and right.hex() != ROOT
    if phase == "edits":
        for fd, value in [(a, b"L"), (b, b"R")]:
            f = os.open(b"value", os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=fd)
            os.write(f, value)
            os.fsync(f)
            os.close(f)
            os.fsync(fd)
        # Dirty fork takes its own cut, exactly once, including on replay.
        dirty, d = fork(base / "control-left", a, "dirty", req(8), 2)
        with os.fdopen(os.open("value", os.O_RDONLY, dir_fd=d), "rb") as f:
            assert f.read() == b"L"
        assert fork(base / "control-left", a, "dirty", req(8), 2)[0] == dirty
        os.close(d)
    snapshots = [snapshot(slot, fd, req(3)) for slot, fd in [("left", a), ("right", b)]]
    assert [struct.unpack_from("<QQ", r, 376) for r in snapshots] == [(2, 1), (1, 0)]
    assert (
        snapshots[0][56:120] != snapshots[1][56:120]
        and snapshots[1][248:312] == info[56:120]
    )
    assert snapshots[0][248:312] == snapshots[0][56:120]
    assert snapshots[0] == snapshot("left", a, req(3))
    must_fail(errno.EALREADY, lambda: snapshot("left", a, req(3), 1))
    must_fail(errno.EALREADY, lambda: fork(path, root, "right", req(1)))
    must_fail(errno.EALREADY, lambda: fork(path, root, "left", req(1), 2))
    must_fail(errno.EACCES, lambda: fork(path, root, "..", req(7)))
    must_fail(
        errno.ETIMEDOUT, lambda: fork(path, root, "left", struct.pack("<QQ", 1, 1))
    )
    f = frame()
    f[4] = 1
    must_fail(errno.EINVAL, lambda: call(path, root, 5, f))
    f = frame()
    f[0] = 1
    must_fail(errno.EOPNOTSUPP, lambda: call(path, root, 5, f))
    f = frame()
    f[2:4] = b"\xff\xff"
    must_fail(errno.EINVAL, lambda: call(path, root, 5, f))
    cid, c = fork(base / "control-right", b, "receipt", req(9), 1, req(3))
    assert call(base / "control-receipt", c, 5, frame())[56:120] == snapshots[1][56:120]
    for fd, v in [(a, b"L"), (b, b"R")]:
        with os.fdopen(os.open("value", os.O_RDONLY, dir_fd=fd), "rb") as file:
            assert file.read() == v
    if phase == "recover":
        os.unlink("value", dir_fd=b)
        os.fsync(b)
        reverted = snapshot("right", b, req(17))
        assert reverted[56:120] == reverted[120:184] == info[56:120]
        assert reverted[248:312] == snapshots[1][56:120] and struct.unpack_from(
            "<QQ", reverted, 376
        ) == (2, 1)
        assert snapshot("right", b, req(3)) == snapshots[1]
    print(
        json.dumps(
            dict(
                left=left.hex(),
                right=right.hex(),
                receipt=cid.hex(),
                trees=[s[56:120].hex() for s in snapshots],
                ticket=fork(path, root, "left", req(1), want_ticket=True).hex(),
            )
        )
    )


def wait(pred):
    end = time.monotonic() + 15
    while not pred():
        if time.monotonic() > end:
            raise TimeoutError("worker readiness timed out")
        time.sleep(0.05)


def run(daemon, method, vectors=None):
    assert os.geteuid() == 0 and method in ("ioctl", "socket")
    with tempfile.TemporaryDirectory(dir="/run", prefix="cv-v1-") as tmp:
        base = Path(tmp)
        base.chmod(0o755)
        (base / "state").mkdir(mode=0o700)
        for s in (
            "root",
            "slots",
            "slots/left",
            "slots/right",
            "slots/dirty",
            "slots/receipt",
        ):
            (base / s).mkdir()
        if vectors == "concurrent-forks":
            for index in range(8):
                (base / "slots" / str(index)).mkdir()
        state = base / "state"
        uid = 65534
        env = dict(os.environ, ISSUED=str(int(time.time())))

        def policy(principal, epoch):
            subprocess.run(
                [daemon, "policy", state, TENANT, ROOT, str(principal), str(epoch)],
                check=True,
            )

        def action(name, principal=None):
            p = subprocess.run(
                [
                    "setpriv",
                    "--reuid",
                    str(principal or uid),
                    "--regid",
                    str(principal or uid),
                    "--clear-groups",
                    sys.executable,
                    __file__,
                    "client",
                    base,
                    method,
                    name,
                ],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            if p.returncode:
                raise RuntimeError(p.stderr)
            return json.loads(p.stdout) if p.stdout else None

        def record():
            with sqlite3.connect(state / "broker-v2.sqlite") as db:
                return db.execute(
                    "select hex(outcome) from replay_v2 where op=1 and id=?",
                    (struct.pack("<QQ", int(env["ISSUED"]), 1),),
                ).fetchone()

        def start(op):
            with (base / "daemon.log").open("a") as log:
                proc = subprocess.Popen(
                    [
                        "unshare",
                        "--mount",
                        "--propagation",
                        "private",
                        daemon,
                        op,
                        state,
                        ROOT,
                        base / "root",
                        base / "control",
                        str(uid),
                        str(uid),
                        TENANT,
                        base,
                    ],
                    stdin=subprocess.DEVNULL,
                    stderr=log if vectors and vectors != "busy-release" else None,
                )

            def ready():
                if proc.poll() is not None:
                    raise RuntimeError("daemon failed to start")
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as sock:
                        sock.connect(str(base / "control"))
                except (FileNotFoundError, ConnectionRefusedError):
                    return False
                return True

            try:
                wait(ready)
            except BaseException:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=10)
                raise
            return proc

        def kill(proc):
            ns = os.readlink(f"/proc/{proc.pid}/ns/mnt")
            assert ns != os.readlink("/proc/self/ns/mnt")
            mounts = [
                line
                for line in Path(f"/proc/{proc.pid}/mountinfo").read_text().splitlines()
                if f" {base}/" in line and " - fuse" in line
            ]
            assert mounts
            fd_dir = Path(f"/proc/{proc.pid}/fd")
            before = len(list(fd_dir.iterdir()))
            assert before > 0
            proc.kill()
            # WNOWAIT keeps the PID reserved. Some kernels remove the fd
            # directory and others expose an empty directory for a zombie.
            wait(
                lambda: os.waitid(
                    os.P_PID, proc.pid, os.WEXITED | os.WNOWAIT | os.WNOHANG
                )
            )
            assert Path(f"/proc/{proc.pid}/status").is_file()
            try:
                remaining = list(fd_dir.iterdir())
            except FileNotFoundError:
                remaining = []
            assert not remaining, remaining
            assert proc.wait(timeout=10) == -signal.SIGKILL
            for view in ("self", "1"):
                assert str(base) not in Path(f"/proc/{view}/mountinfo").read_text()
            for procns in Path("/proc").glob("[0-9]*/ns/mnt"):
                try:
                    assert os.readlink(procns) != ns
                except FileNotFoundError:
                    pass
            print(
                json.dumps(
                    {
                        "event": "forced-exit",
                        "mounts_before": len(mounts),
                        "namespace_survivors": 0,
                        "attached_mounts_in_fixture_and_guest_pid1": 0,
                        "fds_before_kill": before,
                        "fds_before_reap": len(remaining),
                    }
                ),
                flush=True,
            )

        policy(uid, 1)
        proc = start("create-empty" if vectors == "concurrent-forks" else "map-empty")
        try:
            if vectors == "concurrent-forks":
                action(vectors)
                return
            if vectors == "revoked-redeem":
                with subprocess.Popen(
                    ["setpriv", "--reuid", str(uid), "--regid", str(uid), "--clear-groups",
                     sys.executable, __file__, "client", base, method, "revoked-redeem"],
                    env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                ) as held:
                    assert select.select([held.stdout], [], [], 30)[0], "ticket issuer timed out"
                    assert held.stdout.readline() == "armed\n"
                    try:
                        policy("deny", 2)
                        held.communicate("revoked\n", timeout=10)
                        assert held.returncode == 0
                    finally:
                        if held.poll() is None:
                            held.kill()
                print("mounted fork: fresh ticket denied with EACCES and no SCM_RIGHTS")
                return
            if vectors == "busy-release":
                env["CHILD"] = action("contention-setup")
                with sqlite3.connect(state / "broker-v2.sqlite", isolation_level=None) as writer:
                    def ack_count():
                        return writer.execute("SELECT count(*) FROM busy_release WHERE child=?",
                                              [bytes.fromhex(env["CHILD"])]).fetchone()[0]
                    writer.execute("BEGIN IMMEDIATE")
                    action("contention-prepare")
                    assert ack_count() == 0 and (base / "control-left").is_socket()
                    writer.rollback()
                    action("contention-busy")
                    assert ack_count() == 1
                    writer.execute("BEGIN IMMEDIATE")
                    action("contention-clear")
                    assert ack_count() == 1
                    writer.rollback()
                    action("contention-retry")
                    assert ack_count() == 0
                    # A first, uncontended unmount must also write ahead, even if
                    # the child has never been busy. Fail *only* the final DELETE.
                    env["CHILD"] = action("contention-setup")
                    assert ack_count() == 0
                    writer.execute("CREATE TRIGGER fail_clear BEFORE DELETE ON busy_release "
                                   "BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END")
                    action("contention-first-clear-fault")
                    assert ack_count() == 1
                    writer.execute("DROP TRIGGER fail_clear")
                    action("contention-retry")
                    assert ack_count() == 0
                print(json.dumps(dict(event="release-journal", transport=method,
                    prepare_locked="EAGAIN/live", kernel_busy="EBUSY/live+ack",
                    clear_locked="EAGAIN/detached+ack", first_clear_fault="EIO/detached+ack",
                    retry="OK", duplicate="ENOENT")), flush=True)
                action("busy-close")
                assert not (base / "control-left").exists()
                with subprocess.Popen(
                    ["setpriv", "--reuid", str(uid), "--regid", str(uid), "--clear-groups",
                     sys.executable, __file__, "client", base, method, "busy-kill"],
                    env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                ) as held:
                    assert select.select([held.stdout], [], [], 30)[0], "busy holder timed out"
                    env["CHILD"], env["OLD_TICKET"] = json.loads(held.stdout.readline())
                    kill(proc)
                    held.communicate("killed\n", timeout=10)
                    assert held.returncode == 0
                proc = start("open-existing")
                action("busy-recovered")
                print(json.dumps(dict(event="busy-release", transport=method,
                    after_close="OK", restart_retry="OK", duplicate="ENOENT", old_ticket="ETIMEDOUT")), flush=True)
                return
            if vectors:
                regression_vectors(Path(vectors), state, base, env, uid, policy, action)
                return
            action("lost")
            wait(
                lambda: (base / "control-left").is_socket() and record() and record()[0]
            )
            first = record()[0].lower()
            kill(proc)
            policy(uid, 2)
            proc = start("open-existing")
            a = action("edits")
            assert a["left"] == first
            env["OLD_TICKET"] = a.pop("ticket")
            # A second principal even inherits a connected capability socket and parent FD.
            # SO_PASSCRED must authenticate the actual packet sender, not its opener.
            # SCM_CREDENTIALS on native Linux reports the real UID. Permanently
            # drop credentials in the issuer; switching euid alone isn't enough.
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as sock:
                recv, send = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                issuer = os.fork()
                if issuer == 0:
                    try:
                        recv.close()
                        os.setgroups([])
                        os.setgid(uid)
                        os.setuid(uid)
                        (parent_fd,) = packet(base / "control", 0)[1]
                        sock.connect(str(base / "control"))
                        send.sendmsg(
                            [b"r"],
                            [
                                (
                                    socket.SOL_SOCKET,
                                    socket.SCM_RIGHTS,
                                    array.array("i", [parent_fd]),
                                )
                            ],
                        )
                        os._exit(0)
                    except BaseException:
                        os._exit(2)
                send.close()
                assert os.waitpid(issuer, 0)[1] == 0
                with recv:
                    data, rights, _, _ = recv.recvmsg(1, 128, socket.MSG_CMSG_CLOEXEC)
                    assert (
                        data == b"r"
                        and len(rights) == 1
                        and rights[0][:2] == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
                    )
                    (parent_fd,) = struct.unpack("i", rights[0][2])
                pid = os.fork()
                if pid == 0:
                    try:
                        os.setgroups([])
                        os.setgid(65533)
                        os.setuid(65533)
                        sock.sendmsg(
                            [struct.pack("<I", 3), bytes.fromhex(env["OLD_TICKET"])],
                            [
                                (
                                    socket.SOL_SOCKET,
                                    socket.SCM_RIGHTS,
                                    array.array("i", [parent_fd]),
                                )
                            ],
                        )
                        data, cmsgs, _, _ = sock.recvmsg(1024, 128)
                        os._exit(
                            0
                            if data == struct.pack("<i", errno.EACCES) and not cmsgs
                            else 1
                        )
                    except BaseException:
                        os._exit(2)
                os.close(parent_fd)
                assert os.waitpid(pid, 0)[1] == 0
            with subprocess.Popen(
                [
                    "setpriv",
                    "--reuid",
                    str(uid),
                    "--regid",
                    str(uid),
                    "--clear-groups",
                    sys.executable,
                    __file__,
                    "client",
                    base,
                    method,
                    "revocation",
                ],
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            ) as held:
                assert held.stdout.readline() == "armed\n"
                policy("deny", 3)
                assert (
                    held.communicate("revoked\n", timeout=10)[0] == ""
                    and held.returncode == 0
                )
            action("denied")
            policy(uid, 4)
            kill(proc)
            uid = 65533
            policy(uid, 5)
            proc = start("open-existing")
            action("foreign-ticket")
            b = action("recover")
            b.pop("ticket")
            assert a == b
            print(
                json.dumps(
                    {
                        "event": "recovered",
                        "transport": method,
                        "uid": uid,
                        "child_ids": [a["left"], a["right"]],
                        "cursor_versions": [2, 1],
                        "lost_reply": (
                            "socket disconnect"
                            if method == "socket"
                            else "application exited before recording ioctl result"
                        ),
                        "live_revocation_errno": errno.EACCES,
                        "foreign_ticket_errno": errno.EACCES,
                        "changed_input_errno": errno.EALREADY,
                        "stale_ticket_errno": errno.ETIMEDOUT,
                    }
                ),
                flush=True,
            )
        finally:
            if proc.poll() is None:
                kill(proc)
        if verifier := os.environ.get("VERIFY_LOCAL_CUTS"):
            subprocess.run(
                [verifier, state, a["left"], a["right"]], check=True, timeout=30
            )


def regression_vectors(vectors, state, base, env, uid, policy, action):
    issued = int(env["ISSUED"])
    trace = json.loads(vectors.read_text())
    first = None
    with sqlite3.connect(state / "broker-v2.sqlite", isolation_level=None) as db:
        for epoch, v in enumerate(trace, 2):
            policy(uid if v["allow"] else "deny", epoch)
            # Inject a previously observed high-water mark without changing
            # the machine clock. The next call must collect and enforce it;
            # after rollback the real wall clock is still near issue time.
            if v["wall"]:
                db.execute(
                    "UPDATE clock_v2 SET floor=max(floor,?)", (issued + v["wall"],)
                )
            env["VECTOR"] = json.dumps(v)
            result = action("vector")
            if v["expect"] == "first":
                assert len(bytes.fromhex(result)) == 16
                if first is None:
                    first = result
                assert result == first
            else:
                assert result == v["expect"], (v, result)
            print("broker vector:", v, "observed:", result, flush=True)
        assert db.execute("SELECT count(*) FROM replay_v2").fetchone() == (0,)
        env["CHILD"] = first

        # Insert an unrelated row due one second from now and keep the write
        # lock for longer than the old five-second busy timeout.
        def due():
            db.execute(
                "INSERT INTO replay_v2 VALUES(?,?,1,?,?,?,1,1,?,?,NULL)",
                (b"t", b"p", b"id", b"fp", uid, b"seed", int(time.time()) + 1),
            )

        def collected():
            return db.execute("SELECT count(*) FROM replay_v2").fetchone() == (0,)

        log = base / "daemon.log"
        due()
        db.execute("BEGIN IMMEDIATE")
        start = time.monotonic()
        time.sleep(6)
        action("health")
        db.rollback()
        elapsed = time.monotonic() - start
        assert "os error 16" in log.read_text(), log.read_text()
        wait(collected)
        print(
            f"cleanup: writer held {elapsed:.3f}s; parent and child served; retry collected"
        )

        # SQLite reports SQLITE_FULL when an AUTOINCREMENT table exhausts
        # ROWIDs. Trigger that exact error on DELETE, without filling host disk.
        db.executescript(
            """CREATE TABLE exhausted(id INTEGER PRIMARY KEY AUTOINCREMENT);
            INSERT INTO exhausted VALUES(9223372036854775807);
            CREATE TRIGGER full BEFORE DELETE ON replay_v2 BEGIN
              INSERT INTO exhausted VALUES(NULL); END;"""
        )
        due()
        wait(lambda: "os error 28" in log.read_text())
        assert not collected()
        action("health")
        db.execute("DROP TRIGGER full")
        wait(collected)
        action("health")
        print(
            "cleanup: SQLITE_FULL -> ENOSPC; parent and child served; retry collected"
        )
        print(log.read_text(), end="")
        env["ISSUED"] = str(db.execute("SELECT floor FROM clock_v2").fetchone()[0])
        action("release")
        print(
            "released child, reused slot, stale release refused; parent stayed mounted"
        )


if __name__ == "__main__":
    if sys.argv[1] == "client":
        client(Path(sys.argv[2]), *sys.argv[3:])
    else:
        run(os.path.abspath(sys.argv[1]), *sys.argv[2:])
