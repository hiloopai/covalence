#!/usr/bin/env python3
"""GCC differential and fail-closed checks for variable-length arrays and alloca (idea#877).

Run after building cfront:
  python3 tools/cfront/test_stack.py --clang-json CLANG_JSON_SH --ccomp CCOMP --runtime RUNTIME --output DIR
Each positive fixture must round-trip through `cfront decode`, translate, compile with ccomp and
behave as gcc -O0 does; each function of vla-reject.c must be rejected (skipped by --partial).
"""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
POSITIVE = ('vla-arena', 'alloca-arena', 'vla-aligned')
REJECTED = {
    'two_dimensions': 'a variable-length array is not supported here',
    'global_bound': 'g is not an object of the function',
    'enum_bound': 'K is not an object of the function',
    'cast_bound': 'variable-length array bound: an unsupported form',
    'hidden_type': 'sizeof(T) of a hidden type name',
    'address': 'a variable-length array is not supported here',
    'type_operand': 'a variable-length array is not supported here',
    'mixed': 'variable-length arrays and alloca in one function',
    'extern_bound': 'm is not an object of the function',
    'static_bound': 's is not an object of the function',
    'call_bound': "expected Silmaril.Clang.Type.Tok.punct ']'",
    # idea#901: an over-aligned object is a wrapper record in the Ail, not an integer object
    'wrapped_bound': 'k is not an object of the function',
    'aligned_element': 'element of size 32 and alignment 32',
    'aligned_typedef': 'element of size 32 and alignment 32',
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
        expected = run(d, 'expected', [d / 'expected'], timeout=10)
        actual = run(d, 'actual', [d / 'actual'], timeout=10)
        assert expected.returncode == 0, (case, expected.stderr)
        assert (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout), case
        results.append({'case': case, 'roundtrip': True, 'matches_gcc': True})

    d, _, inp = ast('vla-reject')
    strict = run(d, 'ail', [cfront, 'ail', inp])
    assert strict.returncode != 0, 'vla-reject.c must be rejected'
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
    results.append({'case': 'vla-reject', 'rejected': sorted(skipped)})

    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps(results))


if __name__ == '__main__':
    main()
