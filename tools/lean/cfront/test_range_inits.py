#!/usr/bin/env python3
"""GCC differential and fail-closed checks for GNU range designators (idea#870).

Run after building cfront:
  python3 tools/cfront/test_range_inits.py --clang-json CLANG_JSON_SH --ccomp CCOMP --runtime RUNTIME --output DIR
range-init.c must round-trip through `cfront decode`, translate, compile with ccomp and exit 0 as gcc -O0's build
does; each function of range-init-reject.c (a range initialiser with side effects, which gcc evaluates once and
Clang's JSON repeats per element) must be rejected (skipped by --partial).
"""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
REJECTED = ('call_range', 'nested_range', 'increment_range')
REASON = "a range designator's initialiser with side effects"


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang-json', type=Path, required=True)
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    a = p.parse_args()
    a.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str((a.output / 'runtime-cache').resolve()))
    cfront = ROOT / '.lake/build/bin/cfront'
    results = []

    def run(d, stage, args, timeout=90):
        r = subprocess.run(list(map(str, args)), capture_output=True, timeout=timeout, env=env)
        (d / (stage + '.stdout')).write_bytes(r.stdout)
        (d / (stage + '.stderr')).write_bytes(r.stderr)
        return r

    def ast(case):
        d = (a.output / case).resolve()
        d.mkdir(exist_ok=True)
        src = ROOT / 'examples/cfront' / (case + '.c')
        tree = run(d, 'clang', [a.clang_json, src])
        tree.check_returncode()
        inp = d / 'input.json'
        inp.write_bytes(tree.stdout)
        rt = run(d, 'decode', [cfront, 'decode', inp])
        assert rt.returncode == 0 and json.loads(rt.stdout) == json.loads(tree.stdout), case
        return d, src, inp

    d, src, inp = ast('range-init')
    ail = run(d, 'ail', [cfront, 'ail', inp])
    assert ail.returncode == 0, ail.stderr.decode()
    (d / 'output.sexp').write_bytes(ail.stdout)
    run(d, 'compile', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime, '-o', d / 'actual',
                       d / 'output.sexp']).check_returncode()
    run(d, 'gcc', ['gcc', '-std=gnu11', '-w', '-O0', src, '-o', d / 'expected']).check_returncode()
    expected = run(d, 'expected', [d / 'expected'], timeout=5)
    actual = run(d, 'actual', [d / 'actual'], timeout=5)
    assert (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout) == (0, b'')
    results.append({'case': 'range-init', 'roundtrip': True, 'matches_gcc': True})

    d, _, inp = ast('range-init-reject')
    strict = run(d, 'ail', [cfront, 'ail', inp])
    assert strict.returncode != 0, 'range-init-reject.c must be rejected'
    partial = run(d, 'partial', [cfront, 'ail', '--partial', inp])
    assert partial.returncode == 0, partial.stderr.decode()
    skipped = {}
    for line in partial.stderr.decode().splitlines():
        parts = line.split(' ', 3)
        if parts[:2] == ['cfront:', 'skipped']:
            skipped[parts[2].rstrip(':')] = parts[3]
    assert sorted(skipped) == sorted(REJECTED), skipped
    assert all(REASON in r for r in skipped.values()), skipped
    results.append({'case': 'range-init-reject', 'rejected': sorted(skipped)})

    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps(results))


if __name__ == '__main__':
    main()
