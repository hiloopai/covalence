#!/usr/bin/env python3
"""GCC differential and fail-closed checks for the GNU semantic builtins (floating comparisons and
classification, inf/nan/copysign, prefetch, *_overflow) lowered to synthesized functions."""
import argparse
import copy
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
EXECUTE = ('semantic-float', 'semantic-overflow')
REJECT = ('semantic-reject-static-nan', 'semantic-reject-nan-payload', 'semantic-reject-long-double',
          'semantic-reject-bool-result', 'semantic-reject-classify-bool', 'semantic-reject-classify-enum',
          'semantic-reject-classify-vector')


def nodes(n):
    yield n
    for child in n.get('inner', []):
        yield from nodes(child)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang-json', type=Path, required=True, help='the evaluator clang-json.sh')
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--prelude', type=Path, required=True, help='the evaluator lib/cerb-prelude.h')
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

    for case in EXECUTE + REJECT:
        d = a.output / case
        d.mkdir(exist_ok=True)
        src = ROOT / 'examples/cfront' / (case + '.c')
        ast = run(d, 'clang', [a.clang_json, src])
        ast.check_returncode()
        original = json.loads(ast.stdout)
        inp = d / 'input.json'
        inp.write_bytes(ast.stdout)
        rt = run(d, 'decode', [cfront, 'decode', inp])
        assert rt.returncode == 0 and json.loads(rt.stdout) == original, case
        ail = run(d, 'ail', [cfront, 'ail', inp])
        if case in REJECT:
            assert ail.returncode == 1, (case, ail.stderr)
            results.append({'case': case, 'rejected': True})
            continue
        ail.check_returncode()
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        run(d, 'compile', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                           '-o', d / 'actual', tail]).check_returncode()
        run(d, 'gcc', ['gcc', '-x', 'c', '-std=gnu11', '-w', '-O0', '-include', a.prelude, src,
                       '-o', d / 'expected']).check_returncode()
        expected = run(d, 'expected', [d / 'expected'], timeout=10)
        actual = run(d, 'actual', [d / 'actual'], timeout=10)
        assert expected.returncode == 0, (case, expected.stderr)
        assert (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout), case
        results.append({'case': case, 'roundtrip': True, 'matches_gcc': True})

        # every semantic builtin call of the case, mutated, must reject
        for variant in ('prototype', 'result-type', 'arity', 'castcall'):
            bad = copy.deepcopy(original)
            calls = [n for n in nodes(bad) if n.get('kind') == 'CallExpr' and any(
                m.get('kind') == 'DeclRefExpr' and
                m.get('referencedDecl', {}).get('name', '').startswith('__builtin_')
                for m in nodes(n['inner'][0]))]
            call = calls[0]
            ref = next(n for n in nodes(call['inner'][0]) if n.get('kind') == 'DeclRefExpr')
            if variant == 'prototype':
                ref['referencedDecl']['type']['qualType'] = 'int (int)'
            elif variant == 'result-type':
                call['type']['qualType'] = 'long'
            elif variant == 'arity':
                call['inner'].pop()
            elif variant == 'castcall':
                call['inner'][0]['kind'] = 'CStyleCastExpr'
            inp.write_text(json.dumps(bad))
            rejected = run(d, variant, [cfront, 'ail', inp])
            assert rejected.returncode == 1, (case, variant, rejected.stderr)
            results.append({'case': case + '-' + variant, 'rejected': True})
        inp.write_bytes(ast.stdout)
    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(f'PASS: {len(results)} execution and rejection checks; {len(EXECUTE + REJECT)} JSON roundtrips')


if __name__ == '__main__':
    main()
