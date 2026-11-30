"""Exercise a real read-only FUSE mount against a separate loopback HTTP fixture.

Build casfs-readonly-http with --features http-demo. Run this script on Linux
with the binary and `crates/cas/vfs/tests/golden/acceptance.golden.json` as arguments.
The origin serves untrusted fixture bytes. A local checked view checks a direct
grant per CID before releasing even a cached fact.
"""

import argparse
import errno
import json
import os
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


CHUNK = 1 << 20
OFFSET = CHUNK + 28
README = b"# Acceptance fixture\n"
ORIGIN = "bafyr4idp7622xgaqfbgub5z5kd44xokzhrn355fw6qq6tp45nwugzibgbe"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def counters(start, length):
    first, skip = divmod(start, 4)
    count = (skip + length + 3) // 4
    return struct.pack(f">{count}I", *range(first, first + count))[skip:skip + length]


def provision(path):
    report = json.loads(path.read_text())
    require(report["trees"]["origin"] == ORIGIN, "not the expected filesystem fixture origin")
    blocks = report["blocks"]
    closure = set()
    todo = [ORIGIN]
    while todo:
        cid = todo.pop()
        if cid not in closure:
            closure.add(cid)
            todo.extend(blocks[cid]["links"])
    data = {cid: bytes.fromhex(blocks[cid]["hex"]) for cid in closure if "hex" in blocks[cid]}
    large = closure - data.keys()
    (chunks,) = [blocks[cid]["links"] for cid in closure if set(blocks[cid]["links"]) == large]
    start = 0
    for cid in chunks:
        length = blocks[cid]["length"]
        data[cid] = counters(start, length)
        start += length
    require(start == 3158073 and set(data) == closure, "incomplete origin closure")
    return data, chunks, {cid for cid in closure if blocks[cid]["kind"] == "raw"}


class Origin(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        cid = self.path.removeprefix("/blocks/") if self.path.startswith("/blocks/") else None
        body = self.server.blocks.get(cid, b"")
        code = 200 if cid in self.server.blocks else 404
        if cid == self.server.target:
            fault = self.server.fault
            if fault == "tamper":
                body = body[:-1] + bytes([body[-1] ^ 1])
            elif fault == "oversize":
                body = bytes(2 * CHUNK + 1)
            elif fault:
                code, body = {"missing": 404, "denied": 403, "redirect": 302}[fault], b""
        self.server.events.append((cid, code, len(body)))
        self.send_response(code)
        if code == 302:
            self.send_header("Location", "/redirect-must-not-be-followed")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass


def expect_errno(operation, expected):
    try:
        operation()
    except OSError as error:
        if error.errno == expected:
            return errno.errorcode[expected]
        raise
    raise RuntimeError(f"expected {errno.errorcode[expected]}, operation succeeded")


def worker(mount, phase):
    uid = os.geteuid()
    require(uid != 0, "worker must not run as root")
    result = {"phase": phase, "uid": uid, "gid": os.getegid()}
    if phase == "metadata":
        name = b"caf\xe9-\xff.txt"
        require(name in os.listdir(bytes(mount)), "raw name absent")
        target = os.readlink(bytes(mount / "link-to-binary-name"))
        require(target == name and os.listdir(mount / "empty/nested") == [], "bad link/directory")
        mode = stat.S_IMODE((mount / "bin/run.sh").stat().st_mode)
        big = (mount / "data/big.bin").stat()
        require(mode == 0o755 and big.st_size == 3158073 and big.st_uid == uid, "bad stat")
        result.update(name_hex=name.hex(), target_hex=target.hex(), executable_mode=oct(mode),
                      big_size=big.st_size, empty_dir=True,
                      absent=expect_errno(lambda: (mount / "absent").stat(), errno.ENOENT),
                      write=expect_errno(lambda: (mount / "new").touch(), errno.EROFS))
    elif phase == "sparse":
        with (mount / "data/big.bin").open("rb", buffering=0) as source:
            data = os.pread(source.fileno(), 16, OFFSET)
        require(data == counters(OFFSET, 16), "incorrect sparse read")
        result.update(offset=OFFSET, data_hex=data.hex())
    elif phase in {"recover", "regrant"}:
        require((mount / "README.md").read_bytes() == README, "bad recovered payload")
    else:
        expected = errno.EACCES if phase in {"denied", "revoke"} else errno.EIO
        result["read"] = expect_errno((mount / "README.md").read_bytes, expected)
    print(json.dumps(result), flush=True)


def exercise(server, binary, mount, socket, uid, gid, chunks, raw):
    address = f"127.0.0.1:{server.server_port}"
    env = dict(os.environ, HTTP_PROXY="http://127.0.0.1:1", http_proxy="http://127.0.0.1:1",
               NO_PROXY="", no_proxy="")
    grants = mount.parent / "grants"
    grants.mkdir(mode=0o700)
    for cid in server.blocks:
        (grants / cid).touch(mode=0o600)
    daemon = subprocess.Popen([binary, mount, socket, str(uid), str(gid), address, ORIGIN, grants], env=env)
    try:
        for _ in range(300):
            if socket.is_socket():
                break
            require(daemon.poll() is None, f"mount service exited: {daemon.returncode}")
            time.sleep(0.05)
        require(socket.is_socket() and os.path.ismount(mount), "no mounted service")
        require(server.events and not any(cid in raw for cid, _, _ in server.events),
                "startup must fetch metadata only")
        print(json.dumps(dict(phase="mount", root=ORIGIN, closure=len(server.blocks),
                              origin_pid=os.getpid(), daemon_pid=daemon.pid,
                              gets=len(server.events), raw_gets=0)), flush=True)
        worker_ids = {"user": uid, "group": gid, "extra_groups": []} if os.geteuid() == 0 else {}
        for phase in ("tamper", "missing", "denied", "redirect", "oversize", "recover", "revoke", "regrant", "metadata", "sparse"):
            server.fault = phase if phase in {"tamper", "missing", "denied", "redirect", "oversize"} else None
            if phase == "revoke":
                (grants / server.target).unlink()
            elif phase == "regrant":
                (grants / server.target).touch(mode=0o600)
            before = len(server.events)
            command = [sys.executable, "-IB", Path(__file__).resolve(), "--worker", mount, phase]
            reply = subprocess.run(command, stdout=subprocess.PIPE, check=True, timeout=30, **worker_ids)
            events = server.events[before:]
            leaves = [cid for cid, _, _ in events if cid in raw]
            if phase == "metadata":
                expected = [cid for cid in raw if server.blocks[cid] in
                            (b"a name that is not UTF-8\n", b"#!/bin/sh\necho hello from the fixture\n")]
            else:
                expected = [] if phase in {"revoke", "regrant"} else [chunks[1] if phase == "sparse" else server.target]
            require(sorted(leaves) == sorted(expected), f"{phase}: unexpected leaf GETs: {leaves}")
            require(all(cid in server.blocks for cid, _, _ in events), "unexpected/redirect GET")
            result = json.loads(reply.stdout)
            result.update(gets=len(events), raw_gets=len(leaves), raw_cids=leaves,
                          offered_body_bytes=sum(length for _, _, length in events))
            print(json.dumps(result), flush=True)
    finally:
        if daemon.poll() is None:
            daemon.terminate()
            try:
                daemon.wait(timeout=15)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
                raise
    require(daemon.returncode == 0 and not os.path.ismount(mount), "unclean unmount")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("golden", type=Path)
    parser.add_argument("--uid", type=int, default=os.geteuid() or 65534)
    parser.add_argument("--gid", type=int, default=os.getegid() or 65534)
    args = parser.parse_args()
    require(0 < args.uid < 2**32 - 1 and 0 < args.gid < 2**32 - 1, "use an ordinary UID/GID")
    data, chunks, raw = provision(args.golden)
    with HTTPServer(("127.0.0.1", 0), Origin) as server, tempfile.TemporaryDirectory() as temp:
        server.blocks, server.events, server.fault = data, [], None
        (server.target,) = [cid for cid, body in data.items() if body == README]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        work = Path(temp)
        work.chmod(0o711)
        mount = work / "mount"
        mount.mkdir()
        try:
            exercise(server, args.binary.resolve(), mount, work / "ctl", args.uid, args.gid, chunks, raw)
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--worker":
        worker(Path(sys.argv[2]), sys.argv[3])
    else:
        main()
