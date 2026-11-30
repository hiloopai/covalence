"""Compare one set of frames across real directory ioctls and socket dispatch."""

import argparse
import errno
import hashlib
import json
import os
import re
import struct
import subprocess
from pathlib import Path


def frame():
    return bytearray(struct.pack("<HH", 1, 512).ljust(512, b"\0"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("client", help="compiled casctl")
    parser.add_argument("mount", help="mounted FUSE directory")
    parser.add_argument("socket", help="Unix control socket for the same workspace")
    parser.add_argument("--socket-only", action="store_true", help="exercise only socket dispatch; does not verify kernel ioctls")
    parser.add_argument("--apply-mkdir", action="store_true", help="create and remove a probe directory on a disposable APPLY-capable workspace")
    parser.add_argument("--fork-destination", help="register this disposable directory and request a fork")
    args = parser.parse_args()
    transports = [("ioctl", args.mount), ("socket", args.socket), ("ioctl-fd", args.socket)]
    if args.socket_only:
        transports = [("socket", args.socket)]

    def register(cmd, body, *extra):
        reply = subprocess.run([args.client, "socket", args.socket, cmd, *extra], input=body,
                               capture_output=True, check=True, timeout=15)
        if len(reply.stdout) != 8 or not any(reply.stdout):
            raise RuntimeError(f"{cmd}: invalid handle")
        return reply.stdout

    def compare(label, cmd, request, expected=None):
        answers = []
        for method, endpoint in transports:
            result = subprocess.run(
                [args.client, method, endpoint, cmd], input=request, capture_output=True, timeout=15
            )
            status = 0
            if result.returncode:
                match = re.fullmatch(rb"errno=(\d+)\n", result.stderr)
                if result.returncode != 1 or not match or result.stdout:
                    raise RuntimeError(f"{label} {method}: {result.stderr!r}")
                status = int(match[1])
            elif len(result.stdout) != 512 or result.stdout[:32] != request[:32]:
                raise RuntimeError(f"{label} {method}: invalid success frame")
            answers.append((status, result.stdout))
        if len(set(answers)) != 1:
            raise RuntimeError(f"{label}: transport mismatch: {[(s, len(b)) for s, b in answers]} (errno, bytes)")
        status, body = answers[0]
        if expected is not None and status not in expected:
            raise RuntimeError(f"{label}: expected {expected}, got errno {status}")
        print(json.dumps(dict(case=label, transports=[t for t, _ in transports], errno=status, response_sha256=hashlib.sha256(body).hexdigest())))
        return body

    info = compare("info", "GET_INFO", frame(), {0})
    mode, profile, revision, caps = struct.unpack_from("<IIQQ", info, 32)
    if mode not in {0, 1} or profile not in {0, 1, 2, 3} or caps & ~7 or not 0 < info[56] < 64:
        raise RuntimeError("invalid GET_INFO mode/profile/capabilities/origin")
    if not 0 < info[128] < 64 or any(info[129 + info[128]:192]):
        raise RuntimeError("invalid profile ID length or padding")
    fixture = Path(__file__).resolve().parents[1] / "fixtures/control/v1.tsv"
    shared = {"unknown-version", "size", "flags", "reserved", "tail", "number", "zero-id"}
    for line in fixture.read_text().splitlines():
        if line.startswith("#"):
            continue
        name, cmd, raw, expected = line.split("\t")
        if name in shared:
            compare(name, cmd, bytes.fromhex(raw), {getattr(errno, expected)})
            shared.remove(name)
    if shared:
        raise RuntimeError(f"missing wire fixtures: {shared}")
    for cmd in ["FORK", "APPLY", "SNAPSHOT"]:
        bad = frame()
        bad[8:24] = os.urandom(16)
        bad[24] = 1
        compare(f"{cmd}:reserved", cmd, bad, {errno.EINVAL})

    fork = frame()
    fork[8:24] = os.urandom(16)
    struct.pack_into("<Q", fork, 32, 0xFFFFFFFFFFFFFFFF)
    fork[40:104] = info[56:120]
    compare("fork:unregistered", "FORK", fork, {errno.ETIMEDOUT if caps & 1 else errno.EOPNOTSUPP})
    if args.fork_destination:
        fork[8:24] = os.urandom(16)
        fork[32:40] = register("REGISTER_DIRECTORY", b"", args.fork_destination)
        child = compare("fork:registered", "FORK", fork, {0})
        if not all(struct.unpack_from("<QQ", child, 32)):
            raise RuntimeError("missing fork workspace or ticket")
    apply = frame()
    apply[8:24] = os.urandom(16)
    struct.pack_into("<QQ", apply, 32, revision, 0xFFFFFFFFFFFFFFFF)
    compare("apply:unregistered", "APPLY", apply, {errno.EROFS if not mode else errno.ETIMEDOUT if caps & 2 else errno.EOPNOTSUPP})
    if args.apply_mkdir:
        name = b".casfs-probe-" + os.urandom(16).hex().encode()
        batch = struct.pack("<HHBBHI", 1, 1, 6, 0, len(name), 0) + name
        apply[8:24] = os.urandom(16)
        apply[40:48] = register("REGISTER_BATCH", batch)
        result = compare("apply:registered", "APPLY", apply, {0})
        if struct.unpack_from("<Q", result, 32)[0] <= revision:
            raise RuntimeError("successful edit did not advance revision")
        os.rmdir(os.path.join(os.fsencode(args.mount), name))
    snapshot = frame()
    snapshot[8:24] = os.urandom(16)
    struct.pack_into("<II", snapshot, 32, 3, 1)
    compare("snapshot:both:local", "SNAPSHOT", snapshot, {0, errno.EOPNOTSUPP, errno.EROFS})


if __name__ == "__main__":
    main()
