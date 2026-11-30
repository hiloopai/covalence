"""Exercise root's EPERM fallback with a real fusermount3 mount and unmount.

Build the test-only interposer: cc -shared -fPIC deny_mount.c -o deny_mount.so
Run as root: python3 helper_fallback.py /path/to/casfs-volatile ./deny_mount.so
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time


def mounted(path):
    return any(line.split()[4] == str(path) for line in Path('/proc/self/mountinfo').read_text().splitlines())


def check(daemon, interposer, expect_busy):
    helper = shutil.which('fusermount3')
    if os.geteuid() != 0 or not helper:
        raise RuntimeError('requires root, fusermount3 and /dev/fuse')
    with tempfile.TemporaryDirectory(dir='/tmp') as directory:
        root = Path(directory)
        mount, socket, trace = root / 'mount', root / 'socket', root / 'calls'
        mount.mkdir()
        wrapper = root / 'helper'
        wrapper.write_text('#!/bin/sh\nunset LD_PRELOAD\nprintf "%s\\n" "$*" >> "$TRACE"\nexec "$HELPER" "$@"\n')
        wrapper.chmod(0o700)
        env = dict(os.environ, LD_PRELOAD=str(interposer), FUSERMOUNT_PATH=str(wrapper),
                   HELPER=helper, TRACE=str(trace))
        process = subprocess.Popen([daemon, mount, socket, '0', '0'], env=env,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            deadline = time.monotonic() + 15
            while not socket.is_socket():
                if process.poll() is not None:
                    raise RuntimeError(process.communicate()[0])
                if time.monotonic() >= deadline:
                    raise TimeoutError('control socket not ready')
                time.sleep(0.02)
            assert mounted(mount)
            process.send_signal(signal.SIGTERM)
            output, _ = process.communicate(timeout=15)
            calls = trace.read_text().splitlines()
            print(json.dumps(dict(kernel=os.uname().release, calls=calls, output=output.strip(),
                                  daemon_exit=process.returncode, detached=not mounted(mount))), flush=True)
            assert len(calls) == 2 and calls[0].startswith('-o ') and calls[0].endswith(f' -- {mount}')
            assert calls[1] == f'-u -q -z -- {mount}'
            assert f'denied direct mount: {mount}\n' in output
            assert f'denied direct unmount: {mount}\n' in output
            assert not mounted(mount) and not socket.exists()
            if expect_busy:
                assert process.returncode == 1 and ('os error 16' in output or 'code: 16,' in output)
            else:
                assert process.returncode == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            if mounted(mount):
                subprocess.run([helper, '-u', '-z', '--', mount], check=True, timeout=10)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('daemon', type=Path)
    parser.add_argument('interposer', type=Path)
    parser.add_argument('--expect-connection-busy', action='store_true',
                        help='require the upstream gVisor post-detach connection check to report EBUSY')
    args = parser.parse_args()
    check(args.daemon.resolve(strict=True), args.interposer.resolve(strict=True), args.expect_connection_busy)
