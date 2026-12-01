#!/usr/bin/env python3
"""Differential and rejection checks for direct library builtin calls.

Use the pinned clang-json wrapper and an explicit compiler/runtime. Artifacts
stay under --output, including the AST mutations that must fail closed.
"""
import argparse
import copy
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]


def nodes(n):
    yield n
    for c in n.get('inner', []):
        yield from nodes(c)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang-json', type=Path, required=True)
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    p.add_argument('--cases', nargs='+', default=['library-abort', 'library-builtins', 'library-builtins-late', 'library-exit',
                   'library-strings', 'library-format', 'library-math', 'library-streams',
                   'library-abs-int-min'])
    a = p.parse_args()
    a.output.mkdir(parents=True, exist_ok=True)
    cfront = ROOT / '.lake/build/bin/cfront'
    env = dict(os.environ, CCOMP_AIL_CACHE=str((a.output / 'runtime-cache').resolve()))
    results = []

    def run(d, stage, args):
        r = subprocess.run(list(map(str, args)), capture_output=True, timeout=120, env=env)
        (d / (stage + '.stdout')).write_bytes(r.stdout)
        (d / (stage + '.stderr')).write_bytes(r.stderr)
        return r

    for case in a.cases:
        d = a.output / case
        d.mkdir(exist_ok=True)
        src = ROOT / 'examples/cfront' / (case + '.c')
        ast = run(d, 'clang', [a.clang_json, src])
        ast.check_returncode()
        tree = json.loads(ast.stdout)
        inp = d / 'input.json'
        inp.write_bytes(ast.stdout)
        rt = run(d, 'decode', [cfront, 'decode', inp])
        assert rt.returncode == 0 and json.loads(rt.stdout) == tree, case
        ail = run(d, 'ail', [cfront, 'ail', inp])
        ail.check_returncode()
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        run(d, 'ccomp', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                         '-o', d / 'actual', tail]).check_returncode()
        run(d, 'gcc', ['gcc', '-std=gnu11', '-w', '-O0',
             *(['-D__stdout=stdout'] if case == 'library-streams' else []),
             src, '-o', d / 'expected']).check_returncode()
        expected = run(d, 'expected', [d / 'expected'])
        actual = run(d, 'actual', [d / 'actual'])
        assert (expected.returncode, expected.stdout) == (actual.returncode, actual.stdout), case
        results.append({'case': case, 'roundtrip': True, 'matches_gcc': True})
        if case in ('library-strings', 'library-format', 'library-math', 'library-streams'):
            names = sorted({n['referencedDecl']['name'] for n in nodes(tree)
                            if n.get('referencedDecl', {}).get('name', '').startswith('__builtin_')})
            for name in names:
                # Every exercised builtin must reject an incompatible reference type.
                bad = copy.deepcopy(tree)
                for n in nodes(bad):
                    if n.get('referencedDecl', {}).get('name') == name:
                        n['referencedDecl']['type']['qualType'] = 'void (void)'
                inp.write_text(json.dumps(bad))
                rejected = run(d, name + '-prototype', [cfront, 'ail', inp])
                assert rejected.returncode == 1, (case, name, rejected.stderr)
                results.append({'case': case + '-' + name + '-prototype', 'rejected': True})
            inp.write_bytes(ast.stdout)
        if case == 'library-format':
            for variant, spelling in (
                ('format-variadic', 'int (char *, __size_t, const char *)'),
                ('format-pointee', 'int (char *, __size_t, char *, ...)'),
                ('format-arity', 'int (char *, const char *, ...)')):
                bad = copy.deepcopy(tree)
                ref = next(n['referencedDecl'] for n in nodes(bad)
                           if n.get('referencedDecl', {}).get('name') == '__builtin_snprintf')
                ref['type']['qualType'] = spelling
                inp.write_text(json.dumps(bad))
                rejected = run(d, variant, [cfront, 'ail', inp])
                assert rejected.returncode == 1, (case, variant, rejected.stderr)
                results.append({'case': variant, 'rejected': True})
            inp.write_bytes(ast.stdout)
        if case in ('library-math', 'library-streams'):
            variants = (
                [('math-precision', '__builtin_fabs', 'float (float)')]
                if case == 'library-math' else
                [('stream-tag', '__builtin_fprintf', 'int (struct other_file *, const char *, ...)'),
                 ('stream-oldstyle', '__builtin_fputs', 'int ()')])
            for variant, name, spelling in variants:
                bad = copy.deepcopy(tree)
                ref = next(n['referencedDecl'] for n in nodes(bad)
                           if n.get('referencedDecl', {}).get('name') == name)
                ref['type']['qualType'] = spelling
                inp.write_text(json.dumps(bad))
                rejected = run(d, variant, [cfront, 'ail', inp])
                assert rejected.returncode == 1, (case, variant, rejected.stderr)
                results.append({'case': variant, 'rejected': True})
            inp.write_bytes(ast.stdout)
        if case in ('library-builtins', 'library-builtins-late'):
            for variant in ('libc-prototype', 'libc-static', 'libc-abi'):
                bad = copy.deepcopy(tree)
                decl = next(n for n in bad['inner'] if n.get('name') == 'memcpy'
                            and not n.get('isImplicit'))
                if variant == 'libc-prototype':
                    decl['type']['qualType'] = 'int (void *, const void *, __size_t)'
                elif variant == 'libc-abi':
                    decl['type']['qualType'] += ' __attribute__((ms_abi))'
                else:
                    decl['storageClass'] = 'static'
                inp.write_text(json.dumps(bad))
                rejected = run(d, variant, [cfront, 'ail', inp])
                assert rejected.returncode == 1, (case, variant, rejected.stderr)
                results.append({'case': case + '-' + variant, 'rejected': True})
            inp.write_bytes(ast.stdout)
        if case != 'library-abort':
            continue
        # Start from a real Clang AST: only change the referenced prototype,
        # name, or evaluation context; each is outside the lowering contract.
        for variant in ('prototype', 'oldstyle', 'unknown', 'noncall', 'castcall', 'abi',
                        'trap', 'clz', 'stpcpy', 'mempcpy', 'bcopy'):
            bad = copy.deepcopy(tree)
            ref = next(n for n in nodes(bad) if n.get('referencedDecl', {}).get('name') == '__builtin_abort')
            if variant == 'prototype':
                ref['referencedDecl']['type']['qualType'] = 'int (int)'
            elif variant == 'abi':
                ref['referencedDecl']['type']['qualType'] += ' __attribute__((ms_abi))'
            elif variant == 'oldstyle':
                ref['referencedDecl']['type']['qualType'] = 'void ()'
            elif variant == 'castcall':
                call = next(n for n in nodes(bad) if n.get('kind') == 'CallExpr')
                call['inner'][0]['kind'] = 'CStyleCastExpr'
            elif variant in ('trap', 'clz', 'stpcpy', 'mempcpy', 'bcopy'):
                ref['referencedDecl']['name'] = '__builtin_' + variant
            elif variant == 'unknown':
                ref['referencedDecl']['name'] = '__builtin_not_a_library_function'
            else:
                call = next(n for n in nodes(bad) if n.get('kind') == 'CallExpr')
                call.update(copy.deepcopy(call['inner'][0]))
            inp.write_text(json.dumps(bad))
            rejected = run(d, variant, [cfront, 'ail', inp])
            assert rejected.returncode == 1, (variant, rejected.stderr)
            results.append({'case': variant, 'rejected': True})
        inp.write_bytes(ast.stdout)
    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps(results, indent=2))


if __name__ == '__main__':
    main()
