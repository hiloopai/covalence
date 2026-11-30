"""Check shutdown of a disposable casfs-volatile process on a FUSE-capable Linux host."""

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time


def check(daemon, scenario, expect_idle_busy):
    with tempfile.TemporaryDirectory() as scratch:
        parent = Path(scratch)
        mount = parent / "mount"
        mount.mkdir()
        socket = parent / "control"
        collision = scenario == "failed-bind"
        if collision:
            socket.write_bytes(b"preexisting")
        process = subprocess.Popen(
            [daemon, mount, socket, str(os.getuid()), str(os.getgid())],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        held = None
        try:
            if not collision:
                deadline = time.monotonic() + 10
                while not socket.is_socket() and process.poll() is None:
                    if time.monotonic() >= deadline:
                        raise TimeoutError("control socket not ready")
                    time.sleep(0.02)
                if not socket.is_socket() or not mount.is_mount():
                    raise RuntimeError(process.communicate(timeout=2)[0])
                if scenario == "held-dir":
                    held = os.open(mount, os.O_RDONLY | os.O_DIRECTORY)
                process.send_signal(signal.SIGTERM)
            output, _ = process.communicate(timeout=15)
        finally:
            if held is not None:
                os.close(held)
            if process.poll() is None:
                process.kill()
                process.wait()
        busy = "code: 16," in output or "os error 16)" in output
        expected_busy = expect_idle_busy or scenario == "held-dir"
        print(json.dumps({"case": scenario, "exit": process.returncode,
                          "detached": not mount.is_mount(), "diagnostic": output.strip()}), flush=True)
        assert not mount.is_mount()
        assert busy == expected_busy, output
        assert (process.returncode != 0) == (expected_busy or collision), output
        if collision:
            assert "code: 98," in output or "os error 98)" in output, output
            assert socket.read_bytes() == b"preexisting"
        else:
            assert not socket.exists()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("daemon", type=Path)
    parser.add_argument("--expect-idle-busy", action="store_true",
                        help="require the observed gVisor idle-worker EBUSY instead of a clean join")
    args = parser.parse_args()
    for case in ["idle-sigterm", "held-dir", "failed-bind"]:
        check(args.daemon.resolve(), case, args.expect_idle_busy)
