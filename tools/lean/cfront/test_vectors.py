#!/usr/bin/env python3
"""GCC differential and fail-closed checks for GNU vector types (idea#752).

Run after building cfront:
  python3 tools/cfront/test_vectors.py --clang-json CLANG_JSON_SH --ccomp CCOMP --runtime RUNTIME --output DIR
Each positive fixture must round-trip through `cfront decode`, translate, compile with ccomp and
behave as gcc -O0 does; each function of vector-reject.c must be rejected (skipped by --partial).
"""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
POSITIVE = ('vector-arith', 'vector-compare', 'vector-bitcast', 'vector-stmt-expr', 'vector-attributes',
            'vector-unary-binary', 'vector-shift-scalar')
REJECTED = {
    'float_bits': 'a bit cast of a vector of float lanes',
    'variable_lane': 'constant expression',
}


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
        d = a.output / case
        d.mkdir(exist_ok=True)
        src = ROOT / 'examples/cfront' / (case + '.c')
        tree = run(d, 'clang', [a.clang_json, src])
        tree.check_returncode()
        inp = d / 'input.json'
        inp.write_bytes(tree.stdout)
        rt = run(d, 'decode', [cfront, 'decode', inp])
        assert rt.returncode == 0 and json.loads(rt.stdout) == json.loads(tree.stdout), case
        return d, src, inp

    for case in POSITIVE:
        d, src, inp = ast(case)
        ail = run(d, 'ail', [cfront, 'ail', inp])
        assert ail.returncode == 0, (case, ail.stderr.decode())
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        run(d, 'compile', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                           '-o', d / 'actual', tail]).check_returncode()
        run(d, 'gcc', ['gcc', '-std=gnu11', '-w', '-O0', src, '-o', d / 'expected']).check_returncode()
        expected = run(d, 'expected', [d / 'expected'], timeout=5)
        actual = run(d, 'actual', [d / 'actual'], timeout=5)
        assert expected.returncode == 0, (case, expected.stderr)
        assert (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout), case
        results.append({'case': case, 'roundtrip': True, 'matches_gcc': True})

    d, _, inp = ast('vector-reject')
    strict = run(d, 'ail', [cfront, 'ail', inp])
    assert strict.returncode != 0, 'vector-reject.c must be rejected'
    partial = run(d, 'partial', [cfront, 'ail', '--partial', inp])
    assert partial.returncode == 0, partial.stderr.decode()
    skipped = {}
    for line in partial.stderr.decode().splitlines():
        parts = line.split(' ', 3)
        if parts[:2] == ['cfront:', 'skipped']:
            skipped[parts[2].rstrip(':')] = parts[3]
    assert skipped.keys() == REJECTED.keys(), skipped
    for name, reason in REJECTED.items():
        assert reason in skipped[name], (name, skipped[name])
    results.append({'case': 'vector-reject', 'rejected': sorted(skipped)})

    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps(results))


if __name__ == '__main__':
    main()
