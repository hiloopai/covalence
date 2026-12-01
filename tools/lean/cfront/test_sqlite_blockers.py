#!/usr/bin/env python3
"""Compare small SQLite declaration/initializer forms with gcc using a supplied ccomp.

Artifacts (including exact JSON roundtrips) are retained under --output. The
compiler and runtime are explicit so a test never silently selects a different
backend. Run after building cfront.
"""
import argparse
import copy
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
CASES = ('flexible-sizeof', 'string-members', 'static-addresses', 'fallthrough', 'plain-initializers',
         'folded-layout-reject', 'folded-bound', 'folded-bound-reject', 'folded-ptrdiff-bound',
         'folded-ptrdiff-bound-reject', 'macro-null-casts', 'bitfield-union', 'bitfield-volatile', 'bitfield-compound',
         'bitfield-shared-member', 'pack-reject', 'implicit-decls', 'realbench-attrs', 'thread-local-reject',
         'void-arm', 'enum-bitfield', 'empty-decl', 'compose-records')
# Cases that must reject, with the expected diagnostic.
REJECTS = {'folded-layout-reject': b'layout differs or is unsupported',
           'folded-bound-reject': b'layout differs or is unsupported',
           'folded-ptrdiff-bound-reject': b'layout differs or is unsupported',
           'pack-reject': b'#pragma pack (the packing is not in Clang',
           'thread-local-reject': b'thread-local failures is not supported'}
# Extra gcc options: Cerberus's `assert` is a keyword, gcc's is <assert.h>'s macro.
GCC_FLAGS = {'implicit-decls': ['-include', 'assert.h']}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang', default='clang')
    p.add_argument('--cfront', type=Path, default=ROOT / '.lake/build/bin/cfront')
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--runtime-cache', type=Path)
    p.add_argument('--oracle', type=Path)
    p.add_argument('--ailnorm', type=Path)
    p.add_argument('--output', type=Path, required=True)
    args = p.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ)
    env['CCOMP_AIL_CACHE'] = str((args.runtime_cache or args.output / 'runtime-cache').resolve())
    rows = []
    for name in CASES:
        d = args.output / name
        d.mkdir(exist_ok=True)
        source = ROOT / 'examples/cfront' / (name + '.c')
        row = {'case': name}

        def run(stage, command):
            r = subprocess.run(list(map(str, command)), capture_output=True, timeout=120, env=env)
            (d / (stage + '.stdout')).write_bytes(r.stdout)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            row[stage] = r.returncode
            return r

        gcc = d / 'gcc'
        run('gcc-build', ['gcc', '-std=gnu11', '-O0', *GCC_FLAGS.get(name, []), source, '-o', gcc]).check_returncode()
        ref = run('gcc-run', [gcc])
        assert (ref.returncode, ref.stdout) == (0, b''), (name, ref)
        # the evaluator's clang-json.sh options: C89-isms downgraded as gcc -std=gnu11 does
        ast = run('clang', [args.clang, '-x', 'c', '-std=gnu11', '-nostdinc', '-w',
                           '-Wno-error=implicit-int', '-Wno-error=implicit-function-declaration',
                           '-Wno-error=int-conversion', '-Wno-error=incompatible-pointer-types',
                           '-Wno-error=return-mismatch',
                           '-Xclang', '-ast-dump=json', '-fsyntax-only', source])
        ast.check_returncode()
        path = d / 'input.json'
        path.write_bytes(ast.stdout)
        decoded = run('decode', [args.cfront, 'decode', path])
        row['roundtrip'] = decoded.returncode == 0 and json.loads(decoded.stdout) == json.loads(ast.stdout)
        ail = run('ail', [args.cfront, 'ail', path])
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        if name in REJECTS:
            assert ail.returncode == 1 and REJECTS[name] in ail.stderr
            row['expected_rejection'] = True
            rows.append(row)
            print(json.dumps(row), flush=True)
            continue
        if ail.returncode == 0:
            binary = d / 'clang-route'
            compiled = run('ccomp', [args.ccomp, '--ail-from-oracle', '--runtime', args.runtime, '-o', binary, tail])
            if compiled.returncode == 0:
                actual = run('clang-run', [binary])
                row['matches_gcc'] = (actual.returncode, actual.stdout) == (ref.returncode, ref.stdout)
        if args.oracle:
            oracle = run('oracle', [args.oracle, '--level', 'tail', source])
            oracle_tail = d / 'oracle.sexp'
            oracle_tail.write_bytes(oracle.stdout)
            if oracle.returncode == 0 and b'($document_tail' in oracle.stdout:
                if args.ailnorm and ail.returncode == 0:
                    compared = run('ailnorm', ['python3', '-I', args.ailnorm, tail, oracle_tail])
                    row['ail_agree'] = compared.returncode == 0 and compared.stdout.startswith(b'(True,')
                binary = d / 'oracle-route'
                compiled = run('oracle-ccomp', [args.ccomp, '--ail-from-oracle', '--runtime', args.runtime,
                                              '-o', binary, oracle_tail])
                if compiled.returncode == 0:
                    actual = run('oracle-run', [binary])
                    row['oracle_matches_gcc'] = (actual.returncode, actual.stdout) == (ref.returncode, ref.stdout)
        if name == 'implicit-decls':
            assert ail.stdout.count(b'(AilEassert ') == 3, 'assert must stay AilEassert'
        if name == 'fallthrough' and ail.returncode == 0:
            def attributed(n):
                if isinstance(n, dict):
                    if n.get('kind') == 'AttributedStmt':
                        yield n
                    for c in n.get('inner', []):
                        yield from attributed(c)
            tree = json.loads(ast.stdout)
            attrs = list(attributed(tree))
            assert attrs, 'fixture must exercise AttributedStmt'
            # Only fallthrough on a null statement may be erased. Other known
            # attributes and execution-bearing children must still reject.
            for variant in ('attribute', 'body', 'missing_attribute'):
                bad = copy.deepcopy(tree)
                a = next(attributed(bad))
                if variant == 'attribute':
                    a['inner'][0]['kind'] = 'ColdAttr'
                elif variant == 'body':
                    a['inner'][-1] = {'id': 'bad', 'kind': 'ReturnStmt'}
                else:
                    a['inner'] = a['inner'][-1:]
                path.write_text(json.dumps(bad))
                rejected = run('reject-' + variant, [args.cfront, 'ail', path])
                assert rejected.returncode == 1 and b'only fallthrough' in rejected.stderr
            path.write_bytes(ast.stdout)
            row['attribute_rejections'] = 3
        if name == 'empty-decl' and ail.returncode == 0:
            tree = json.loads(ast.stdout)
            empties = [n for n in tree['inner'] if n['kind'] == 'EmptyDecl']
            assert len(empties) >= 4, 'fixture must exercise file-scope EmptyDecl'
            stripped = copy.deepcopy(tree)
            stripped['inner'] = [n for n in stripped['inner'] if n['kind'] != 'EmptyDecl']
            path.write_text(json.dumps(stripped))
            unchanged = run('without-empty-decls', [args.cfront, 'ail', path])
            assert unchanged.returncode == 0 and unchanged.stdout == ail.stdout, \
                'empty declarations changed typed Ail or symbol numbering'
            # Empty declarations cannot hide execution-bearing children.
            for key in ('inner', 'array_filler'):
                bad = copy.deepcopy(tree)
                empty = next(n for n in bad['inner'] if n['kind'] == 'EmptyDecl')
                empty[key] = [{'id': 'bad', 'kind': 'ReturnStmt'}]
                path.write_text(json.dumps(bad))
                rejected = run('reject-empty-' + key, [args.cfront, 'ail', path])
                assert rejected.returncode == 1 and b'EmptyDecl: unexpected children' in rejected.stderr
            path.write_bytes(ast.stdout)
            row['empty_declarations'] = len(empties)
            row['identical_ail_without_empty_decls'] = True
            row['empty_child_rejections'] = 2
        rows.append(row)
        print(json.dumps(row), flush=True)
    (args.output / 'results.json').write_text(json.dumps(rows, indent=2) + '\n')
    return 0 if all((r.get('matches_gcc') or r.get('expected_rejection')) and r['roundtrip']
                    for r in rows) else 1


if __name__ == '__main__':
    raise SystemExit(main())
