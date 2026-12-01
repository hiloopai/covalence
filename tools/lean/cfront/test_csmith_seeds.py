#!/usr/bin/env python3
"""Regenerate the csmith seeds of examples/cfront/csmith-seeds.json and compare the Clang route with gcc -O0.

Each seed is a csmith program with bit-fields (volatile ones included), unions with bit-fields and floats, which once
translated and matched gcc (idea#739). csmith is deterministic per version, seed and options, so the program is
regenerated, and gcc -O0's output must still be the recorded one (otherwise the generator, not cfront, changed). The
program is preprocessed with Cerberus's cpp as the corpus is, dumped by the supplied clang-json.sh (the pinned Clang
with Cerberus's prelude), translated by `cfront ail`, compiled by the supplied ccomp and run; stdout and the exit
status must be gcc's. Artifacts are kept under --output. Run after building cfront.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
CPP = ['cc', '-std=c11', '-E', '-CC', '-Werror', '-Wno-builtin-macro-redefined', '-nostdinc', '-undef', '-D__cerb__',
       '-Icerberus-runtime/libc/include', '-Icerberus-runtime/libc/include/posix', '-include',
       'cerberus-runtime/libc/include/builtins.h', '-DCSMITH_MINIMAL', '-Icsmith-runtime']


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--csmith', type=Path, required=True)
    p.add_argument('--csmith-runtime', type=Path, required=True, help='directory with csmith.h (CSMITH_MINIMAL)')
    p.add_argument('--cerberus-runtime', type=Path, required=True, help="Cerberus's runtime (libc/include)")
    p.add_argument('--clang-json', type=Path, required=True, help='the evaluator\'s clang-json.sh')
    p.add_argument('--cfront', type=Path, default=ROOT / '.lake/build/bin/cfront')
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--runtime-cache', type=Path)
    p.add_argument('--output', type=Path, required=True)
    args = p.parse_args()
    spec = json.loads((ROOT / 'examples/cfront/csmith-seeds.json').read_text())
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    croot = out / 'root'
    croot.mkdir(exist_ok=True)
    for name, target in (('cerberus-runtime', args.cerberus_runtime), ('csmith-runtime', args.csmith_runtime)):
        if not (croot / name).exists():
            os.symlink(target.resolve(), croot / name)
    env = dict(os.environ)
    env['CCOMP_AIL_CACHE'] = str((args.runtime_cache or out / 'runtime-cache').resolve())
    rows = []
    cases = [(p['options'], seed, want) for p in spec['profiles'] for seed, want in p['seeds'].items()]
    for options, seed, want in cases:
        d = croot / seed
        d.mkdir(exist_ok=True)
        row = {'seed': int(seed)}

        def run(stage, command, stdout=None, cwd=None):
            r = subprocess.run(list(map(str, command)), stdout=stdout or subprocess.PIPE, stderr=subprocess.PIPE,
                               timeout=600, env=env, cwd=cwd)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            row[stage] = r.returncode
            return r

        run('csmith', [args.csmith, '--seed', seed, *options, '-o', d / 's.c'], cwd=d).check_returncode()
        run('gcc-build', ['gcc', '-O0', '-w', '-std=gnu11', '-DCSMITH_MINIMAL', f'-I{args.csmith_runtime}',
                          '-o', d / 'gcc', d / 's.c', '-lm']).check_returncode()
        ref = run('gcc-run', [d / 'gcc'])
        row['reference_unchanged'] = (ref.returncode, hashlib.sha256(ref.stdout).hexdigest()) == (0, want)
        with open(d / 's.i', 'wb') as f:
            run('cpp', CPP + [f'{seed}/s.c'], stdout=f, cwd=croot).check_returncode()
        with open(d / 'x.json', 'wb') as f:
            run('clang', [args.clang_json, d / 's.i'], stdout=f).check_returncode()
        with open(d / 'x.sexp', 'wb') as f:
            ail = run('ail', [args.cfront, 'ail', d / 'x.json'], stdout=f)
        if ail.returncode == 0:
            compiled = run('ccomp', [args.ccomp, '--ail-from-oracle', '--runtime', args.runtime, '-o', d / 'clang-route',
                                     d / 'x.sexp'])
            if compiled.returncode == 0:
                actual = run('clang-run', [d / 'clang-route'])
                row['matches_gcc'] = (actual.returncode, actual.stdout) == (ref.returncode, ref.stdout)
        rows.append(row)
        print(json.dumps(row), flush=True)
    (out / 'results.json').write_text(json.dumps(rows, indent=2) + '\n')
    return 0 if all(r.get('matches_gcc') and r['reference_unchanged'] for r in rows) else 1


if __name__ == '__main__':
    raise SystemExit(main())
