#!/usr/bin/env python3
"""Check statement-expression lowering and refusals against gcc; retain artifacts under --output."""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang', default='clang')
    p.add_argument('--cfront', type=Path, default=ROOT / '.lake/build/bin/cfront')
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--runtime-cache', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    args = p.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str(args.runtime_cache.resolve()))
    rows = []
    for source in sorted((ROOT / 'examples/cfront').glob('stmt-expr-*.c')):
        d = args.output / source.stem
        d.mkdir(exist_ok=True)
        row = {'case': source.stem}

        def run(stage, command):
            r = subprocess.run(['nice', '-n', '19', *map(str, command)], capture_output=True,
                               timeout=120, env=env)
            (d / (stage + '.stdout')).write_bytes(r.stdout)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            row[stage] = r.returncode
            return r

        run('gcc-build', ['gcc', '-std=gnu11', '-O0', source, '-o', d / 'gcc']).check_returncode()
        ref = run('gcc-run', [d / 'gcc'])
        assert (ref.returncode, ref.stdout) == (0, b''), row
        ast = run('clang', [args.clang, '-x', 'c', '-std=gnu11', '-nostdinc',
                           '-Xclang', '-ast-dump=json', '-fsyntax-only', source])
        ast.check_returncode()
        inp = d / 'input.json'
        inp.write_bytes(ast.stdout)
        decoded = run('decode', [args.cfront, 'decode', inp])
        row['roundtrip'] = decoded.returncode == 0 and json.loads(decoded.stdout) == json.loads(ast.stdout)
        ail = run('ail', [args.cfront, 'ail', inp])
        if '-reject-' in source.stem:
            row['expected_rejection'] = ail.returncode == 1 and b'StmtExpr' in ail.stderr
        elif ail.returncode == 0:
            # Clang's pointer-valued ids may be renamed consistently without changing Ail.
            tree = json.loads(ast.stdout)
            ids = {}

            def collect(n):
                if isinstance(n, dict):
                    if 'id' in n:
                        ids.setdefault(n['id'], 'renamed-' + str(len(ids)))
                    for value in n.values():
                        collect(value)
                elif isinstance(n, list):
                    for value in n:
                        collect(value)

            def rename(n):
                if isinstance(n, dict):
                    return {key: rename(value) for key, value in n.items()}
                if isinstance(n, list):
                    return [rename(value) for value in n]
                return ids.get(n, n) if isinstance(n, str) else n

            collect(tree)
            renamed = d / 'renamed.json'
            renamed.write_text(json.dumps(rename(tree)))
            repeated = run('renamed-ail', [args.cfront, 'ail', renamed])
            row['id_independent'] = repeated.returncode == 0 and repeated.stdout == ail.stdout
            tail = d / 'output.sexp'
            tail.write_bytes(ail.stdout)
            cc = run('ccomp', [args.ccomp, '--ail-from-oracle', '--runtime', args.runtime,
                              '-o', d / 'clang-route', tail])
            if cc.returncode == 0:
                actual = run('clang-run', [d / 'clang-route'])
                row['matches_gcc'] = (actual.returncode, actual.stdout) == (ref.returncode, ref.stdout)
        print(json.dumps(row), flush=True)
        rows.append(row)
    (args.output / 'results.json').write_text(json.dumps(rows, indent=2) + '\n')
    return 0 if all(r['roundtrip'] and ((r.get('matches_gcc') and r.get('id_independent')) or r.get('expected_rejection')) for r in rows) else 1


if __name__ == '__main__':
    raise SystemExit(main())
