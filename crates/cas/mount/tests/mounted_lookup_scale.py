"""Run the V2 distinct-name scan against one real FUSE mount as an ordinary UID."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def check_wide_lookup(mount, uid):
    code = """
import os
import sys
import time

wide = os.path.join(sys.argv[1], "wide")
assert os.stat(wide).st_nlink == 1  # Warm the directory before timing repeat lookups.
samples = []
for i in range(2_000):
    path = os.path.join(wide, f"n{i:05}")
    start = time.monotonic_ns()
    assert os.stat(path).st_size == 0
    samples.append(time.monotonic_ns() - start)
assert os.stat(os.path.join(wide, "n99999")).st_size == 0
p99_ns = sorted(samples)[1_979]
print(f"2,000 scoped path stats through a 100,000-entry directory, p99 {p99_ns / 1e6:.3f} ms")
assert p99_ns <= 4_000_000, "warm path stat p99 exceeds 4 ms"
"""
    subprocess.run(
        [sys.executable, '-I', '-B', '-c', code, mount],
        user=uid, group=uid, extra_groups=[], timeout=15, check=True)


def check_decodes(profdata, profile, lookups):
    counters = subprocess.check_output([profdata, 'show', '--text', '--counts',
                                        '--function=decode', profile], text=True)
    names = subprocess.run(['c++filt', '-s', 'rust', '--no-verbose'], input=counters,
                           text=True, capture_output=True, check=True).stdout
    # The first coverage counter is the function entry count. Require exactly
    # the Prolly decoder (not the file-index decoder or a closure within it).
    [record] = [r for r in names.split('\n\n')
                if r.startswith('<covalence_cas_prolly::node::Node>::decode\n')]
    calls = int(record.split('# Counter Values:\n')[1].splitlines()[0])
    print(f'{calls} Prolly node decodes / {lookups} distinct path lookups', flush=True)
    # Includes cold fills, fixture construction and teardown. The two groups
    # share a directory: allow at most one decode per eight distinct stats.
    if not 0 < calls <= lookups // 8:
        raise RuntimeError(f'expected 1..{lookups // 8} Prolly node decodes, got {calls}')


def main(binary, scan, profdata=None):
    uid = 65534
    fixture_size = 100_000
    count = 2_000 if profdata else fixture_size
    with tempfile.TemporaryDirectory(prefix='casfs-scale-') as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        mount = root / 'mount'
        mount.mkdir()
        socket = root / 'control.sock'
        profile = root / 'fixture.profraw'
        env = dict(os.environ, LLVM_PROFILE_FILE=str(profile)) if profdata else None
        with subprocess.Popen([binary, mount, socket, str(uid), str(fixture_size)], env=env) as daemon:
            try:
                deadline = time.monotonic() + 15
                while not socket.is_socket() or subprocess.run(
                        ['mountpoint', '-q', mount], check=False).returncode != 0:
                    if daemon.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError('source fixture did not mount')
                    time.sleep(0.05)
                if not profdata:
                    check_wide_lookup(mount, uid)
                started = time.monotonic()
                output = subprocess.check_output(
                    [sys.executable, '-I', '-B', scan, 'lookup-churn', mount, '--lookups', str(count)],
                    user=uid, group=uid, extra_groups=[], timeout=120 if profdata else 35, text=True)
                if json.loads(output) != {'lookups': count}:
                    raise RuntimeError(f'incomplete scan: {output}')
                print(f'{count:,} distinct positive stats, with first FD held: {time.monotonic()-started:.3f} s')
            finally:
                daemon.terminate()
                try:
                    daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    raise
            if daemon.returncode != 0:
                raise RuntimeError(f'daemon teardown failed: {daemon.returncode}')
        if profdata:
            check_decodes(profdata, profile, count)


if __name__ == '__main__':
    main(*sys.argv[1:])
