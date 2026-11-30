"""Run the broker on native Linux with three UIDs and only CAP_SYS_ADMIN on the daemon."""

import array
import ctypes
import errno
import fcntl
import os
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from mounted_fork import BASE, ROOT, TENANT, frame, must_fail, packet, wait
from workspace import Mount, _rpc, fork, release_child

DAEMON, CLIENT, OTHER, GROUP = range(61000, 61004)
DIRECTORY = os.O_RDONLY | os.O_DIRECTORY


def as_user(uid, *command, group=False, mount_cap=False):
    caps = "+sys_admin" if mount_cap else "-all"
    bounded = "-all,+sys_admin" if mount_cap else "-all"
    groups = ["--groups", str(GROUP)] if group else ["--clear-groups"]
    return [
        "setpriv",
        "--reuid",
        str(uid),
        "--regid",
        str(uid),
        *groups,
        "--inh-caps",
        caps,
        "--ambient-caps",
        caps,
        "--bounding-set",
        bounded,
        "--no-new-privs",
        *command,
    ]


def attributes(pid):
    return dict(
        line.split(":\t", 1)
        for line in Path(f"/proc/{pid}/status").read_text().splitlines()
        if ":\t" in line
    )


def check_creds(uid, cap=0, pid="self"):
    status = attributes(pid)
    assert status["Uid"].split() == [str(uid)] * 4, status["Uid"]
    for field in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"]:
        assert int(status[field], 16) == cap, (field, status[field])
    assert status["NoNewPrivs"] == "1"


def denied_private_paths(state):
    must_fail(errno.EACCES, lambda: os.listdir(state))
    for name in ["broker-v2.sqlite", "blocks.sqlite", "credentials"]:
        must_fail(errno.EACCES, lambda name=name: os.open(state / name, os.O_RDONLY))


def release_after_close(mount, child):
    # The socket sender can still hold its copy of the delivered root FD.
    deadline = time.monotonic() + 3
    while True:
        try:
            return release_child(mount, child)
        except OSError as error:
            if error.errno != errno.EBUSY or time.monotonic() >= deadline:
                raise
            time.sleep(0.01)


def client(base, method, channel):
    check_creds(CLIENT)
    runtime = base / "broker"
    control = runtime / "parent.sock"
    denied_private_paths(base / "state")
    must_fail(errno.EACCES, lambda: control.unlink())
    must_fail(
        errno.EACCES, lambda: (runtime / "slots/left").rename(runtime / "slots/moved")
    )
    must_fail(
        errno.EACCES,
        lambda: (runtime / "substitute").symlink_to(runtime / "slots/left"),
    )
    libc = ctypes.CDLL(None, use_errno=True)
    assert (
        libc.mount(b"none", os.fsencode(runtime / "slots/left"), b"tmpfs", 0, None)
        == -1
    )
    assert ctypes.get_errno() == errno.EPERM

    must_fail(errno.EACCES, lambda: _rpc(control, 0, b"", [], size=0, right=True))
    parent = _rpc(control, 0, b"", [], size=0, right=True, daemon_uid=DAEMON)
    mount = Mount(control, parent, method, daemon_uid=DAEMON)
    info = mount.control(5, frame())
    assert info[192:208].hex() == ROOT
    issue_time = int(time.time())

    def fork_frame(path, request, basis=info[56:120]):
        target = os.open(path, DIRECTORY)
        try:
            handle = _rpc(control, 2, b"", [parent, target], size=8, daemon_uid=DAEMON)
        finally:
            os.close(target)
        request_frame = frame(struct.pack("<QQ", issue_time, request))
        request_frame[32:40] = handle
        request_frame[40:104] = basis
        return request_frame

    def issue(slot, request):
        result = mount.control(6, fork_frame(runtime / "slots" / slot, request))
        return bytes(result[32:48]), bytes(result[48:56])

    left_request = 1
    child_id, ticket = issue("left", left_request)
    child = _rpc(control, 3, ticket, [parent], size=0, right=True, daemon_uid=DAEMON)
    child_control = runtime / "control-left"
    assert Mount(child_control, child, method, daemon_uid=DAEMON).info()[1] == child_id
    must_fail(errno.ETIMEDOUT, lambda: packet(control, 3, ticket, [parent]))
    private = os.open(
        "private", os.O_CREAT | os.O_RDWR | os.O_EXCL, 0o600, dir_fd=child
    )
    os.write(private, b"still mounted")
    must_fail(errno.EBUSY, lambda: release_child(mount, child_id))
    assert os.pread(private, 13, 0) == b"still mounted"
    os.close(private)

    must_fail(errno.EALREADY, lambda: issue("right", left_request))
    must_fail(errno.EACCES, lambda: issue("..", 2))
    foreign = bytearray(info[56:120])
    foreign[foreign[0]] ^= 1  # Keep the CID codec and padding, change the digest.
    must_fail(
        errno.EACCES,
        lambda: mount.control(6, fork_frame(runtime / "slots/right", 3, foreign)),
    )
    must_fail(errno.EACCES, lambda: packet(control, 2, fds=[child, parent]))

    again, ticket = issue("left", left_request)
    assert again == child_id
    must_fail(errno.EACCES, lambda: packet(child_control, 3, ticket, [parent]))
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as connected:
        connected.settimeout(3)
        connected.connect(str(control))
        peer = connected.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        assert struct.unpack("iII", peer)[1] == DAEMON
        channel.sendmsg(
            [ticket],
            [
                (
                    socket.SOL_SOCKET,
                    socket.SCM_RIGHTS,
                    array.array("i", [parent, child, connected.fileno()]),
                )
            ],
        )
        assert channel.recv(16) == b"denied"

    # A different sender's failed request did not spend the client's ticket.
    (redeemed,) = packet(control, 3, ticket, [parent])[1]
    os.close(redeemed)
    must_fail(errno.ETIMEDOUT, lambda: packet(control, 3, ticket, [parent]))
    os.close(child)
    release_after_close(mount, child_id)
    must_fail(errno.ENOENT, lambda: release_child(mount, child_id))

    right = os.open(runtime / "slots/right", DIRECTORY)
    try:
        origin = info[57 : 57 + info[56]]
        sdk_child, sdk_root = fork(
            mount, ("tree", origin), right, struct.pack("<QQ", issue_time, 4)
        )
    finally:
        os.close(right)
    os.close(sdk_root)
    release_after_close(mount, sdk_child)
    again, unspent = issue("right", 4)
    assert again == sdk_child
    pending = fork_frame(runtime / "slots/right", 4)
    channel.send(b"revoke")
    assert channel.recv(16) == b"revoked"
    must_fail(errno.EACCES, lambda: mount.control(6, pending))
    for old in [ticket, unspent]:
        must_fail(errno.EACCES, lambda old=old: packet(control, 3, old, [parent]))
    os.close(parent)


def other(base, ticket, parent, child, connected):
    check_creds(OTHER)
    with socket.socket(fileno=connected) as sock:
        sock.settimeout(3)
        sock.sendmsg(
            [struct.pack("<I", 3), ticket],
            [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [parent]))],
        )
        data, control, _, _ = sock.recvmsg(512, 128)
        assert data == struct.pack("<i", errno.EACCES) and not control
    denied_private_paths(base / "state")
    control = base / "broker/parent.sock"
    child_control = base / "broker/control-left"
    must_fail(errno.EACCES, lambda: packet(control, 3, ticket, [parent]))
    must_fail(errno.EACCES, lambda: packet(child_control, 0))
    for fd in [parent, child]:
        must_fail(errno.EACCES, lambda fd=fd: fcntl.ioctl(fd, BASE + 5, frame(), True))
    must_fail(errno.EACCES, lambda: os.open("private", os.O_RDONLY, dir_fd=child))


def run(daemon, method, tools):
    assert os.geteuid() == 0
    assert stat.S_ISCHR(Path("/dev/fuse").stat().st_mode)
    script = Path(__file__).resolve()
    with tempfile.TemporaryDirectory(dir="/run", prefix="cv-nonroot-") as tmp:
        base = Path(tmp)
        base.chmod(0o755)
        state, runtime = base / "state", base / "broker"
        for path, mode in [
            (state, 0o700),
            (runtime, 0o2750),
            (runtime / "parent", 0o750),
            (runtime / "slots", 0o750),
            (runtime / "slots/left", 0o750),
            (runtime / "slots/right", 0o750),
        ]:
            path.mkdir()
            os.chown(path, DAEMON, GROUP)
            path.chmod(mode)
        secret = state / "credentials"
        secret.write_text("fixture credential")
        os.chown(secret, DAEMON, DAEMON)
        secret.chmod(0o600)
        control = runtime / "parent.sock"
        helper = base / "helper"
        helper.write_text(f"#!/bin/sh\n: > '{state}/helper-used'\nexit 1\n")
        helper.chmod(0o755)
        env = dict(os.environ, FUSERMOUNT_PATH=str(helper))
        policy = [daemon, "policy", state, TENANT, ROOT]
        worker = [
            daemon,
            "create-empty",
            state,
            ROOT,
            runtime / "parent",
            control,
            str(CLIENT),
            str(CLIENT),
            TENANT,
            runtime,
        ]

        def startup_refusal(command, code):
            proc = subprocess.run(
                as_user(DAEMON, *command),
                check=False,
                capture_output=True,
                env=env,
                text=True,
                timeout=10,
            )
            assert proc.returncode == 1 and f"code: {code}," in proc.stderr, proc.stderr
            assert not control.exists() and not (state / "helper-used").exists()

        for mode in [0o750, 0o770, 0o707]:
            state.chmod(mode)
            startup_refusal([*policy, str(CLIENT), "1"], errno.EACCES)
        state.chmod(0o700)
        os.chown(state, 0, 0)
        startup_refusal([*policy, str(CLIENT), "1"], errno.EACCES)
        os.chown(state, DAEMON, GROUP)
        startup_refusal([*policy, str(DAEMON), "1"], errno.EACCES)
        assert not (state / "broker-v2.sqlite").exists()
        subprocess.run(
            as_user(DAEMON, *policy, str(CLIENT), "1"), check=True, timeout=10
        )

        runtime.chmod(0o2770)
        startup_refusal(worker, errno.EACCES)
        runtime.chmod(0o2750)
        base.chmod(0o775)
        startup_refusal(worker, errno.EACCES)
        base.chmod(0o755)
        foreign = base / "foreign"
        foreign.mkdir(mode=0o755)
        startup_refusal([*worker[:5], foreign / "control", *worker[6:]], errno.EACCES)
        alias = base / "alias"
        alias.symlink_to(runtime, target_is_directory=True)
        startup_refusal([*worker[:5], alias / "parent.sock", *worker[6:]], errno.EACCES)
        startup_refusal(worker, errno.EOPNOTSUPP)
        # Startup reaches Store::create before the mount syscall. Reopen that store.
        worker[1] = "open-existing"

        proc = subprocess.Popen(
            [
                "unshare",
                "--mount",
                "--propagation",
                "private",
                *as_user(DAEMON, *worker, mount_cap=True),
            ],
            env=env,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:

            def ready():
                if proc.poll() is not None:
                    raise RuntimeError(proc.stderr.read())
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as sock:
                        sock.connect(str(control))
                except (FileNotFoundError, ConnectionRefusedError):
                    return False
                return True

            wait(ready)
            check_creds(DAEMON, 1 << 21, proc.pid)
            assert os.readlink(f"/proc/{proc.pid}/ns/mnt") != os.readlink(
                "/proc/self/ns/mnt"
            )
            mounts = Path(f"/proc/{proc.pid}/mountinfo").read_text()
            root_mount = next(
                line for line in mounts.splitlines() if str(runtime / "parent") in line
            )
            for option in ["default_permissions", "allow_other", f"user_id={DAEMON}"]:
                assert option in root_mount, root_mount
            inode = control.stat()
            assert (inode.st_uid, inode.st_gid, stat.S_IMODE(inode.st_mode)) == (
                DAEMON,
                GROUP,
                0o660,
            )
            casctl = as_user(
                CLIENT, tools / "casctl", "socket", control, "INFO_V2", group=True
            )
            independent = as_user(
                CLIENT, tools / "independent", "socket", control, "info", group=True
            )
            client_env = dict(os.environ)
            client_env.pop("CASFS_DAEMON_UID", None)
            for command in [casctl, independent]:
                refused = subprocess.run(
                    command,
                    input=frame(),
                    env=client_env,
                    check=False,
                    capture_output=True,
                    timeout=5,
                )
                assert refused.returncode == 2, refused
            client_env["CASFS_DAEMON_UID"] = str(DAEMON)
            output = subprocess.check_output(
                casctl, input=frame(), env=client_env, timeout=5
            )
            assert output[192:208].hex() == ROOT
            output = subprocess.check_output(independent, env=client_env, timeout=5)
            assert f"workspace={ROOT}\n".encode() in output
            subprocess.run(
                as_user(
                    OTHER,
                    sys.executable,
                    "-B",
                    "-c",
                    "import errno, socket, sys\n"
                    "s=socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)\n"
                    "try: s.connect(sys.argv[1])\n"
                    "except OSError as e: assert e.errno == errno.EACCES\n"
                    "else: raise AssertionError('socket accessible without group')\n",
                    control,
                ),
                check=True,
                timeout=10,
            )

            channel, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            with channel, peer:
                channel.settimeout(35)
                pid = subprocess.Popen(
                    as_user(
                        CLIENT,
                        sys.executable,
                        "-B",
                        script,
                        "client",
                        base,
                        method,
                        str(peer.fileno()),
                        group=True,
                    ),
                    pass_fds=[peer.fileno()],
                )
                peer.close()
                try:
                    ticket, rights, flags, _ = channel.recvmsg(
                        8, 64, socket.MSG_CMSG_CLOEXEC
                    )
                    if not ticket:
                        raise RuntimeError(
                            f"client exited before issuing a ticket ({pid.wait(timeout=5)})"
                        )
                    assert len(ticket) == 8 and flags & socket.MSG_CTRUNC == 0
                    ((level, typ, raw),) = rights
                    assert (level, typ) == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
                    fds = struct.unpack("iii", raw)
                    try:
                        subprocess.run(
                            as_user(
                                OTHER,
                                sys.executable,
                                "-B",
                                script,
                                "other",
                                base,
                                ticket.hex(),
                                *map(str, fds),
                                group=True,
                            ),
                            pass_fds=fds,
                            check=True,
                            timeout=10,
                        )
                    finally:
                        for fd in fds:
                            os.close(fd)
                    channel.send(b"denied")
                    if channel.recv(16) != b"revoke":
                        raise RuntimeError(
                            f"client exited before revocation ({pid.wait(timeout=5)})"
                        )
                    subprocess.run(
                        as_user(DAEMON, *policy, "deny", "2"), check=True, timeout=10
                    )
                    channel.send(b"revoked")
                    assert pid.wait(timeout=15) == 0
                finally:
                    if pid.poll() is None:
                        pid.kill()
                        pid.wait()
            proc.send_signal(signal.SIGTERM)
            _, log = proc.communicate(timeout=15)
            assert proc.returncode == 0, log
            assert not any(p.is_socket() for p in runtime.iterdir())
            assert not (state / "helper-used").exists()
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    print(f"non-root broker {method}: passed")


if __name__ == "__main__":
    if sys.argv[1] == "client":
        with socket.socket(fileno=int(sys.argv[4])) as channel:
            channel.settimeout(35)
            client(Path(sys.argv[2]), sys.argv[3], channel)
    elif sys.argv[1] == "other":
        other(Path(sys.argv[2]), bytes.fromhex(sys.argv[3]), *map(int, sys.argv[4:]))
    else:
        run(
            Path(sys.argv[1]).resolve(strict=True),
            sys.argv[2],
            Path(sys.argv[3]).resolve(),
        )
