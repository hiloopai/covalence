#!/usr/bin/env python3
"""Mount an OCI projection through a separately built casfs-readonly-http.

Build the OCI fixture producer and the read-only daemon:

    cargo build --locked -p covalence-cas-oci --example mount_blocks
    cargo build --locked -p covalence-cas-mount --features http-demo --bin casfs-readonly-http

Run as root in a private Linux mount namespace with the two binary paths:

    unshare --mount --propagation private python3 -IB \
      crates/cas/oci/tests/test_mount.py MOUNT_BLOCKS CASFS_READONLY_HTTP

This checks portable filesystem behavior, not OCI metadata fidelity or the
kernel ioctl ABI. The mount client runs as an ordinary UID.
"""

import argparse
import errno
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


CLIENT_UID = 65534
CLIENT_GID = 65534


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def emit(phase, **fields):
    print(json.dumps({"phase": phase, **fields}, sort_keys=True), flush=True)


def expect_errno(operation, expected):
    try:
        operation()
    except OSError as error:
        if error.errno == expected:
            return errno.errorcode[expected]
        raise
    raise RuntimeError(f"expected {errno.errorcode[expected]}, operation succeeded")


def worker(mount):
    require(os.geteuid() == CLIENT_UID and os.getegid() == CLIENT_GID, "client credentials")
    config = (mount / "etc/config").read_bytes()
    require(config == b"top\n", "upper layer did not replace the config")
    require(sorted(os.listdir(mount / "etc")) == ["config"], "whiteout is not applied")
    absent = expect_errno((mount / "etc/removed").stat, errno.ENOENT)
    target = os.readlink(mount / "run")
    require(target == "bin/run", "incorrect symlink target")
    run, alias = mount / "bin/run", mount / "bin/alias"
    program = b"#!/bin/sh\nexit 0\n"
    require((mount / "run").read_bytes() == run.read_bytes() == alias.read_bytes() == program,
            "incorrect projected program bytes")
    info, alias_info = run.stat(), alias.stat()
    require((info.st_uid, info.st_gid) == (CLIENT_UID, CLIENT_GID), "synthetic mount owner")
    require(stat.S_IMODE(info.st_mode) == 0o755 and info.st_mtime_ns == 0,
            "synthetic mode or timestamp")
    require(info.st_ino != alias_info.st_ino and info.st_nlink == alias_info.st_nlink == 1,
            "portable paths should have separate inode identities")
    write = expect_errno(lambda: (mount / "new").touch(), errno.EROFS)
    emit("worker", uid=info.st_uid, gid=info.st_gid, mode=oct(stat.S_IMODE(info.st_mode)),
         mtime_ns=info.st_mtime_ns, hardlink_identity_preserved=False, config=config.decode(),
         whiteout=absent, symlink=target, program_hex=program.hex(), write=write)


class Origin(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        body = self.server.blocks.get(self.path)
        status = 404 if body is None else 200
        self.server.requests.append((self.path, status, len(body or b"")))
        self.send_response(status)
        self.send_header("Content-Length", str(len(body or b"")))
        self.end_headers()
        if body is not None:
            self.wfile.write(body)


def exercise(daemon_binary, fixture, receipt, origin, work):
    mount, socket, grants = work / "mount", work / "control", work / "grants"
    mount.mkdir()
    grants.mkdir(mode=0o700)
    for path in fixture.joinpath("blocks").iterdir():
        origin.blocks[f"/blocks/{path.name}"] = path.read_bytes()
        (grants / path.name).touch(mode=0o600)
    require(len(origin.blocks) == receipt["blocks"], "unexpected block count")

    root = receipt["portable_root"]
    command = [daemon_binary, mount, socket, str(CLIENT_UID), str(CLIENT_GID),
               f"127.0.0.1:{origin.server_port}", root, grants]
    with subprocess.Popen(command) as daemon:
        try:
            deadline = time.monotonic() + 10
            while not socket.is_socket() and time.monotonic() < deadline:
                require(daemon.poll() is None, f"daemon exited: {daemon.returncode}")
                time.sleep(0.05)
            require(socket.is_socket() and os.path.ismount(mount), "mount did not become ready")
            startup = origin.requests[:]
            require(startup and all(path == f"/blocks/{root}" and status == 200
                                    for path, status, _ in startup), "unexpected startup GETs")
            emit("mount", daemon_pid=daemon.pid, startup_gets=startup)
            subprocess.run([sys.executable, "-IB", Path(__file__).resolve(), "--worker", mount],
                           user=CLIENT_UID, group=CLIENT_GID, extra_groups=[], timeout=15, check=True)
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()
                    raise
        require(daemon.returncode == 0 and not os.path.ismount(mount), "unclean unmount")
    require(all(status == 200 for _, status, _ in origin.requests), "unexpected HTTP miss")
    emit("unmount", daemon_exit=daemon.returncode, gets=origin.requests,
         metadata_loss="portable projection omits OCI ownership, full modes, timestamps, xattrs and hard-link identity",
         kernel_ioctl_validated=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("producer", type=Path)
    parser.add_argument("daemon", type=Path)
    args = parser.parse_args()
    require(sys.platform == "linux" and os.geteuid() == 0, "requires a root Linux FUSE daemon")
    with tempfile.TemporaryDirectory(prefix="oci-mount-") as temp, HTTPServer(("127.0.0.1", 0), Origin) as origin:
        work = Path(temp)
        work.chmod(0o711)
        fixture = work / "fixture"
        fixture.mkdir(mode=0o700)
        result = subprocess.run([args.producer.resolve(), fixture], stdout=subprocess.PIPE,
                                check=True, timeout=15)
        receipt = json.loads(result.stdout)
        emit("projection", **receipt)
        origin.blocks, origin.requests = {}, []
        thread = threading.Thread(target=origin.serve_forever)
        thread.start()
        try:
            exercise(args.daemon.resolve(), fixture, receipt, origin, work)
        finally:
            origin.shutdown()
            thread.join()


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--worker":
        worker(Path(sys.argv[2]))
    else:
        main()
