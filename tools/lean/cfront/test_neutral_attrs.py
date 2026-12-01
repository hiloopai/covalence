#!/usr/bin/env python3
"""Check neutral GNU annotations against GCC and retain fail-closed layout/asm checks."""
import argparse
import copy
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]


def nodes(n):
    yield n
    for child in n.get('inner', []):
        yield from nodes(child)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for flag in ('clang-json', 'ccomp', 'runtime', 'prelude', 'output'):
        p.add_argument('--' + flag, type=Path, required=True)
    a = p.parse_args()
    a.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str((a.output / 'runtime-cache').resolve()))
    cfront = ROOT / '.lake/build/bin/cfront'
    results = []

    def run(d, stage, args):
        r = subprocess.run(list(map(str, args)), capture_output=True, timeout=90, env=env)
        (d / (stage + '.stdout')).write_bytes(r.stdout)
        (d / (stage + '.stderr')).write_bytes(r.stderr)
        return r

    for case in ('neutral-attrs', 'neutral-packed', 'neutral-reject-packed', 'neutral-reject-aligned',
                 'neutral-reject-extern-inline', 'neutral-asm'):
        d = a.output / case
        d.mkdir(exist_ok=True)
        src = ROOT / 'examples/cfront' / (case + '.c')
        r = run(d, 'clang', [a.clang_json, src])
        r.check_returncode()
        original = json.loads(r.stdout)
        inp = d / 'input.json'
        inp.write_bytes(r.stdout)
        rt = run(d, 'decode', [cfront, 'decode', inp])
        assert rt.returncode == 0 and json.loads(rt.stdout) == original, case
        results.append({'case': case, 'roundtrip': True})
        if case == 'neutral-asm':
            for name in ('empty', 'input', 'trap', 'output', 'clobber'):
                bad = copy.deepcopy(original)
                bad['inner'] = [n for n in bad['inner'] if
                                n.get('kind') != 'FunctionDecl' or n.get('name') == name]
                inp.write_text(json.dumps(bad))
                ail = run(d, name, [cfront, 'ail', inp])
                assert ail.returncode == 1 and b'GCCAsmStmt' in ail.stderr, (name, ail.stderr)
                results.append({'case': name, 'rejected': True})
            continue
        ail = run(d, 'ail', [cfront, 'ail', inp])
        if case.startswith('neutral-reject'):
            assert ail.returncode == 1, (case, ail.stderr)
            results.append({'case': case, 'rejected': True})
            continue
        ail.check_returncode()
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        run(d, 'compile', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                           '-o', d / 'actual', tail]).check_returncode()
        run(d, 'gcc', ['gcc', '-x', 'c', '-std=gnu11', '-w', '-O0', '-include', a.prelude,
                       src, '-o', d / 'expected']).check_returncode()
        expected = run(d, 'expected', [d / 'expected'])
        actual = run(d, 'actual', [d / 'actual'])
        assert expected.returncode == 0, expected.stderr
        assert (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout)
        results.append({'case': case, 'matches_gcc': True})
        if case != 'neutral-attrs':
            continue
        for kind in ('MayAliasAttr', 'GNUInlineAttr', 'LeafAttr'):
            bad = copy.deepcopy(original)
            attr = next(n for n in nodes(bad) if n.get('kind') == kind)
            integer = next(n for n in nodes(bad) if n.get('kind') == 'IntegerLiteral')
            attr['inner'] = [copy.deepcopy(integer)]
            inp.write_text(json.dumps(bad))
            ail = run(d, kind, [cfront, 'ail', inp])
            assert ail.returncode == 1 and b'unexpected children' in ail.stderr, (kind, ail.stderr)
            results.append({'case': kind + '-children', 'rejected': True})
        bad = copy.deepcopy(original)
        function = next(n for n in nodes(bad) if n.get('kind') == 'FunctionDecl' and
                        any(c.get('kind') == 'GNUInlineAttr' for c in n.get('inner', [])))
        function.pop('inline')
        inp.write_text(json.dumps(bad))
        ail = run(d, 'non-inline', [cfront, 'ail', inp])
        assert ail.returncode == 1 and b'inline function expected' in ail.stderr, ail.stderr
        results.append({'case': 'gnu-non-inline', 'rejected': True})
        inp.write_text(json.dumps(original))
    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(f'PASS: {len(results)} roundtrip, execution and rejection checks')


if __name__ == '__main__':
    main()
