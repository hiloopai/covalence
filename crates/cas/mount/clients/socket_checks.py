"""Exercise descriptor authority and packet boundaries against a running server."""

import argparse
import array
import errno
import fcntl
import os
import socket
import stat
import struct


def exchange(path, body, fds=()):
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
        peer.settimeout(3)
        peer.connect(path)
        ancillary = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))] if fds else []
        if peer.sendmsg([body], ancillary) != len(body):
            raise RuntimeError("incomplete packet send")
        data, control, flags, _ = peer.recvmsg(65541, 128, socket.MSG_CMSG_CLOEXEC)
    if flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) or len(data) < 4:
        raise RuntimeError("truncated reply")
    rights = array.array("i")
    for level, kind, raw in control:
        if (level, kind) != (socket.SOL_SOCKET, socket.SCM_RIGHTS):
            raise RuntimeError("unexpected control message")
        rights.frombytes(raw)
    return struct.unpack_from("<i", data)[0], data[4:], tuple(rights)


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("socket")
    parser.add_argument("--foreign-root", default="/", help="root of another mounted workspace accessible to this UID")
    parser.add_argument("--denied", action="store_true", help="run under an unauthorized UID")
    args = parser.parse_args()
    acquire = bytes(4)

    def reject(label, packet, expected, rights=()):
        result = exchange(args.socket, packet, rights)
        require(result == (expected, b"", ()), f"{label}: expected errno={expected}, got {result}")
        print(f"ok {label}: errno={expected}")

    if args.denied:
        try:
            reject("unauthorized UID", acquire, errno.EACCES)
        except PermissionError:
            print("ok unauthorized UID: path access denied")
        return
    status, data, fds = exchange(args.socket, acquire)
    require((status, data, len(fds)) == (0, b"", 1), "bad acquisition reply")
    root = fds[0]
    require(stat.S_ISDIR(os.fstat(root).st_mode) and not os.get_inheritable(root), "not a cloexec directory FD")
    cmd = struct.pack("<I", 0xFFFFFFFF)
    with open("/dev/null", "rb") as foreign_file:
        reject("foreign file", cmd, errno.EACCES, [foreign_file.fileno()])
    foreign = os.open(args.foreign_root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        reject("foreign directory", cmd, errno.EACCES, [foreign])
        reject("foreign capability on registration", struct.pack("<I", 2), errno.EACCES, [foreign, root])
        reject("registration missing destination", struct.pack("<I", 2), errno.EINVAL, [root])
        reject("extra FD on ioctl command", cmd, errno.EINVAL, [root, foreign])
        reject("integer is not a descriptor", cmd + struct.pack("<i", root), errno.EACCES)
        reject("missing root", cmd, errno.EACCES)
        reject("short command", b"abc", errno.EINVAL)
        reject("acquire with data", acquire + b"a", errno.EINVAL)
        reject("acquire with rights", acquire, errno.EINVAL, [root])
        reject("oversized packet", cmd + bytes(65537), errno.EMSGSIZE, [root])
        reject("truncated ancillary", cmd, errno.EMSGSIZE, [root] * 32)
        closed = fcntl.fcntl(foreign, fcntl.F_DUPFD_CLOEXEC, 128)
        os.close(closed)
        try:
            exchange(args.socket, cmd, [closed])
        except OSError as error:
            require(error.errno == errno.EBADF, f"closed FD: {error}")
        else:
            raise RuntimeError("closed FD was accepted by sender kernel")
        print("ok closed FD: EBADF at sender")
    finally:
        os.close(foreign)
        os.close(root)


if __name__ == "__main__":
    main()
