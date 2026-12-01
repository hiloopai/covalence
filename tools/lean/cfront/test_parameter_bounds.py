#!/usr/bin/env python3
"""Check that omitted parameter bounds reject and ordinary pointers still run."""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang', required=True)
    p.add_argument('--cfront', type=Path, default=ROOT / '.lake/build/bin/cfront')
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--runtime-cache', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    a = p.parse_args()
    a.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str(a.runtime_cache.resolve()))
    cases = {
        'effect': (ROOT / 'examples/cfront/parameter-bound-reject.c').read_text(),
        'pointers': (ROOT / 'examples/cfront/parameter-pointers.c').read_text(),
        # a bound of at most two characters has no side effect: accepted
        'fixed': 'int f(int a[3]) { return a[0]; } int main(void) { int a[3] = {0}; return f(a); }',
        'fixed2': ('int f(int n, int a[16], int b[n]) { return a[1] + b[0] - n; } '
                   'int main(void) { int a[16] = {0, 2}; return f(2, a, a); }'),
        # three characters can be a side effect: rejected
        'fixed3': 'int f(int a[100]) { return a[0]; }',
        'rows': ('int f(int a[][3][3]) { return a[0][1][2]; } '
                 'int main(void) { int a[1][3][3] = {{{0,0,0},{0,0,7}}}; return f(a)!=7; }'),
        'rows_effect': 'int f(int n, int a[n++][3]) { return n; }',
        'rows_typedef_effect': 'typedef int A[3]; int f(int n, A a[n++]) { return n; }',
        'rows_macro_effect': '#define N 100000\nint f(int n, int a[n++][N]) { return n; }',
        'macro': '#define PARAM int a[n++]\nint f(int n, PARAM) { return n; }',
        'prototype': ('int f(int n, int a[n++]); '
                      'int f(int n, int *a) { return n; } '
                      'int main(void) { int a[2]; return f(2,a)!=2; }'),
    }
    rows = []
    for name, source in cases.items():
        d = (a.output / name).resolve()
        d.mkdir(exist_ok=True)
        c = d / 'input.c'
        c.write_text(source)

        def run(stage, cmd):
            r = subprocess.run(list(map(str, cmd)), capture_output=True, env=env, timeout=120)
            (d / (stage + '.stdout')).write_bytes(r.stdout)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            return r

        ast = run('clang', [a.clang, '-x', 'c', '-std=gnu11', '-nostdinc',
                            '-Xclang', '-ast-dump=json', '-fsyntax-only', c])
        ast.check_returncode()
        inp = d / 'input.json'
        inp.write_bytes(ast.stdout)
        decoded = run('decode', [a.cfront, 'decode', inp])
        decoded.check_returncode()
        assert json.loads(decoded.stdout) == json.loads(ast.stdout)
        ail = run('ail', [a.cfront, 'ail', inp])
        reject = name in ('effect', 'fixed3', 'macro', 'rows_effect', 'rows_typedef_effect', 'rows_macro_effect')
        if reject:
            assert ail.returncode == 1 and b'original array bound' in ail.stderr, name
        else:
            ail.check_returncode()
            tail = d / 'output.sexp'
            tail.write_bytes(ail.stdout)
            run('ccomp', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                           '-o', d / 'actual', tail]).check_returncode()
            run('gcc', ['gcc', '-std=gnu11', '-O0', '-o', d / 'reference', c]).check_returncode()
            actual = run('actual', [d / 'actual'])
            reference = run('reference', [d / 'reference'])
            assert (actual.returncode, actual.stdout) == (reference.returncode, reference.stdout) == (0, b''), name
        rows.append({'case': name, 'roundtrip': True, 'expected_rejection': reject, 'passed': True})
        print(json.dumps(rows[-1]), flush=True)
    (a.output / 'results.json').write_text(json.dumps(rows, indent=2) + '\n')


if __name__ == '__main__':
    main()
