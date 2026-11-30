"""Run the V2 distinct-name scan against one real FUSE mount as an ordinary UID."""

import argparse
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
    decoder = ('covalence_cas_prolly::node::decode'
               '::<covalence_cas_prolly::layout::LexiconLayout>')
    [record] = [r for r in names.split('\n\n') if r.startswith(decoder + '\n')]
    calls = int(record.split('# Counter Values:\n')[1].splitlines()[0])
    print(f'{calls} Prolly node decodes / {lookups} distinct path lookups', flush=True)
    # Includes cold fills, fixture construction and teardown. The two groups
    # share a directory: allow at most one decode per eight distinct stats.
    if not 0 < calls <= lookups // 8:
        raise RuntimeError(f'expected 1..{lookups // 8} Prolly node decodes, got {calls}')


def scan_names(cmd, uid, timeout, trim):
    deadline = time.monotonic() + timeout
    with subprocess.Popen(cmd, user=uid, group=uid, extra_groups=[], stdout=subprocess.PIPE,
                          text=True) as worker:
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(cmd, timeout)
                try:
                    worker.wait(timeout=min(remaining, 5) if trim else remaining)
                    break
                except subprocess.TimeoutExpired:
                    if not trim or time.monotonic() >= deadline:
                        raise subprocess.TimeoutExpired(cmd, timeout) from None
                    # The full V2 run uses a disposable VM and drops reclaimable slab.
                    Path('/proc/sys/vm/drop_caches').write_text('2\n')
            output = worker.stdout.read()
            if worker.returncode:
                raise subprocess.CalledProcessError(worker.returncode, cmd, output)
            return json.loads(output)
        finally:
            if worker.poll() is None:
                worker.kill()


def main(binary, scan, profdata, lookups, timeout, trim):
    uid = 65534
    fixture_size = max(100_000, lookups)
    count = 2_000 if profdata else lookups
    with tempfile.TemporaryDirectory(prefix='casfs-scale-') as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        mount = root / 'mount'
        mount.mkdir()
        socket = root / 'control.sock'
        profile = root / 'fixture.profraw'
        env = dict(os.environ, CASFS_FORGET_STATS='1')
        if profdata:
            env['LLVM_PROFILE_FILE'] = str(profile)
        log = root / 'daemon.log'
        peak_rss = None
        with log.open('w') as stderr, subprocess.Popen(
                [binary, mount, socket, str(uid), str(fixture_size)], env=env, stderr=stderr) as daemon:
            try:
                deadline = time.monotonic() + 15
                while not socket.is_socket() or subprocess.run(
                        ['mountpoint', '-q', mount], check=False).returncode != 0:
                    if daemon.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError('source fixture did not mount')
                    time.sleep(0.05)
                if not profdata:
                    check_wide_lookup(mount, uid)
                    for case, client in [('source-cookies', uid), ('source-read', uid),
                                         ('source-readonly', uid), ('source-permissions', uid),
                                         ('source-foreign', uid - 1)]:
                        subprocess.run([sys.executable, '-I', '-B', scan, case, mount],
                                       user=client, group=client, extra_groups=[], timeout=15, check=True)
                started = time.monotonic()
                output = scan_names(
                    [sys.executable, '-I', '-B', scan, 'lookup-churn', mount, '--lookups', str(count)],
                    uid, timeout, trim)
                if output != {'lookups': count}:
                    raise RuntimeError(f'incomplete scan: {output}')
                print(f'{count:,} distinct positive stats, with first FD held: {time.monotonic()-started:.3f} s')
            finally:
                if daemon.poll() is None:
                    status = Path(f'/proc/{daemon.pid}/status').read_text()
                    for line in status.splitlines():
                        if line.startswith(('VmRSS:', 'VmHWM:')):
                            print(line, flush=True)
                        if line.startswith('VmHWM:'):
                            peak_rss = int(line.split()[1])
                daemon.terminate()
                try:
                    daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    raise
                print(log.read_text(), end='', flush=True)
            if daemon.returncode != 0:
                raise RuntimeError(f'daemon teardown failed: {daemon.returncode}')
        if trim:
            assert peak_rss is not None and peak_rss <= 128 * 1024, peak_rss
            opcodes, = (line for line in log.read_text().splitlines() if line.startswith('casfs lookup_calls='))
            requests = {key: int(value) for key, value in (word.split('=') for word in opcodes.split()[1:])}
            # The stat itself may request attributes. Directory search should
            # avoid refreshing the root and group modes on every path.
            assert requests['getattr_calls'] <= count + 10_000, requests
            assert requests['root_getattr_calls'] < 100, requests
            summary, = (line for line in log.read_text().splitlines() if line.startswith('casfs forget_calls='))
            stats = {key: int(value) for key, value in (word.split('=') for word in summary.split()[1:])}
            assert stats['batch_forget_calls'] > 0, stats
            assert stats['forgotten_nlookup'] >= stats['released_nlookup'] >= stats['reclaimed_by_forget'] > 0, stats
            assert 1 <= stats['live_inodes'] <= stats['peak_live_inodes'] <= stats['highest_inode'] < count // 2, stats
        if profdata:
            check_decodes(profdata, profile, count)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('scan')
    parser.add_argument('profdata', nargs='?')
    parser.add_argument('--lookups', type=int, default=100_000)
    parser.add_argument('--timeout', type=int)
    parser.add_argument('--trim', action='store_true', help='drop reclaimable slab on a disposable VM')
    args = parser.parse_args()
    main(args.binary, args.scan, args.profdata, args.lookups,
         args.timeout or (120 if args.profdata else 35), args.trim)
