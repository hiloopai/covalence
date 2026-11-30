"""Linux x86-64 client for the experimental worker control ABI (casfs.h)."""

import array
import errno
import fcntl
import os
import platform
import socket
import struct
import time


def request_id():
    """Create an ID to persist *before* submitting a logical operation."""
    return struct.pack("<Q", int(time.time())) + os.urandom(8)


def _rpc(path, cmd, body, fds, *, size, right=False, daemon_uid=0):
    owned = array.array("i")
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
            peer.settimeout(30)
            peer.setsockopt(socket.SOL_SOCKET, socket.SO_PASSCRED, 1)
            peer.connect(os.fspath(path))
            _, uid, _ = struct.unpack(
                "iII", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
            )
            if uid != daemon_uid:
                raise OSError(errno.EACCES, "unexpected broker UID")
            data = struct.pack("<I", cmd) + body
            control = (
                [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))]
                if fds
                else []
            )
            if peer.sendmsg([data], control) != len(data):
                raise OSError(errno.EIO, "short send")
            raw, ancillary, flags, _ = peer.recvmsg(516, 256, socket.MSG_CMSG_CLOEXEC)
        uid = None
        for level, kind, payload in ancillary:
            if (level, kind) == (socket.SOL_SOCKET, socket.SCM_RIGHTS):
                owned.frombytes(payload)
            elif (level, kind) == (socket.SOL_SOCKET, socket.SCM_CREDENTIALS):
                uid = struct.unpack("iII", payload)[1]
        if uid != daemon_uid:
            raise OSError(errno.EACCES, "response was not issued by the broker")
        if flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) or len(raw) < 4:
            raise OSError(errno.EPROTO, "truncated reply")
        (code,) = struct.unpack_from("<I", raw)
        if code:
            if len(raw) != 4 or owned or code > 4095:
                raise OSError(errno.EPROTO, "malformed error")
            raise OSError(code, os.strerror(code))
        if len(raw) != 4 + size or len(owned) != int(right):
            raise OSError(errno.EPROTO, "malformed success")
        return owned.pop() if right else raw[4:]
    finally:
        for fd in owned:
            os.close(fd)


class Mount:
    """A root capability borrowed by the client (the caller owns root_fd).

    Set daemon_uid to the configured service UID for a non-root broker.
    """

    def __init__(self, path, root_fd, transport, *, daemon_uid=0):
        if platform.machine() != "x86_64" or transport not in ("ioctl", "socket"):
            raise OSError(errno.EOPNOTSUPP, "unsupported platform or transport")
        self.path, self.root_fd, self.transport = path, root_fd, transport
        self.daemon_uid = daemon_uid

    def control(self, nr, frame):
        """Submit a fixed frame over the selected transport; raise OSError on denial."""
        if len(frame) != 512:
            raise ValueError("frame must be 512 bytes")
        cmd = 0xC200C700 + nr
        if self.transport == "socket":
            return _rpc(
                self.path, cmd, frame, [self.root_fd], size=512, daemon_uid=self.daemon_uid
            )
        body = bytearray(frame)
        fcntl.ioctl(self.root_fd, cmd, body, True)
        return bytes(body)

    def info(self):
        """Return (ABI, canonical 16-byte ID, capabilities) with a read-only v1 fallback."""
        frame = bytearray(512)
        struct.pack_into("<HH", frame, 0, 2, 512)
        try:
            raw = self.control(5, frame)
        except OSError as e:
            if e.errno != errno.ENOTTY:
                raise
            frame[0] = 1
            raw = self.control(1, frame)
            return 1, struct.unpack_from("<Q", raw, 120)[0].to_bytes(16, "big"), 0
        return 2, raw[192:208], struct.unpack_from("<Q", raw, 48)[0]


def release_child(parent, child):
    """Release a direct child's mount after closing its descriptors and children."""
    if len(child) != 16:
        raise ValueError("invalid child ID")
    frame = bytearray(512)
    struct.pack_into("<HH", frame, 0, 2, 512)
    frame[32:48] = child
    parent.control(8, frame)


def fork(mount, pinned_tree_or_receipt, target_dir_fd, request_id):
    """Mount a child and return (canonical workspace ID, owned directory FD).

    Pass ('tree', binary CID), ('receipt', snapshot request ID), or ('current', b'').
    On ambiguous delivery, resubmit the same ID, input and approved directory.
    ETIMEDOUT ends automatic retry; do not silently mint another ID.
    """
    if len(request_id) != 16 or not any(request_id):
        raise ValueError("invalid request ID")
    kind, arg = pinned_tree_or_receipt
    frame = bytearray(512)
    struct.pack_into("<HH", frame, 0, 2, 512)
    frame[8:24] = request_id
    if kind == "tree" and 0 < len(arg) <= 63:
        frame[40] = len(arg)
        frame[41 : 41 + len(arg)] = arg
    elif kind == "receipt" and len(arg) == 16 and any(arg):
        frame[104] = 1
        frame[112:128] = arg
    elif kind == "current" and not arg:
        frame[104] = 2
    else:
        raise ValueError("invalid fork basis")
    version, _, caps = mount.info()
    if version != 2 or not caps & 1:
        raise OSError(errno.EOPNOTSUPP, "no durable fork")
    frame[32:40] = _rpc(
        mount.path, 2, b"", [mount.root_fd, target_dir_fd], size=8, daemon_uid=mount.daemon_uid
    )
    out = mount.control(6, frame)
    if out[:32] != frame[:32] or not any(out[32:48]):
        raise OSError(errno.EPROTO, "invalid fork result")
    return out[32:48], _rpc(
        mount.path, 3, out[48:56], [mount.root_fd], size=0, right=True, daemon_uid=mount.daemon_uid
    )
