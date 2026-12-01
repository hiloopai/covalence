#!/usr/bin/env python3
"""GCC differentials and malformed-AST rejection checks for the small frontend tail."""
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
    a = p.parse_args()
    a.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str((a.output / 'runtime-cache').resolve()))
    results = []
    for case in ('choose-expr', 'wide-array-init', 'wide-literals', 'block-functions'):
        d = (a.output / case).resolve()
        d.mkdir(exist_ok=True)

        def run(stage, args):
            r = subprocess.run(list(map(str, args)), capture_output=True, timeout=90, env=env)
            (d / (stage + '.stdout')).write_bytes(r.stdout)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            return r

        src = ROOT / 'examples/cfront' / (case + '.c')
        ast = run('clang', [a.clang_json, src])
        ast.check_returncode()
        tree = json.loads(ast.stdout)
        inp = d / 'input.json'
        inp.write_bytes(ast.stdout)
        decoded = run('decode', [ROOT / '.lake/build/bin/cfront', 'decode', inp])
        decoded.check_returncode()
        assert json.loads(decoded.stdout) == tree, case
        ail = run('ail', [ROOT / '.lake/build/bin/cfront', 'ail', inp])
        assert ail.returncode == 0, (case, ail.stderr.decode())
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        run('ccomp', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                       '-o', d / 'actual', tail]).check_returncode()
        run('gcc', ['gcc', '-std=gnu11', '-w', '-O0', src, '-o', d / 'expected']).check_returncode()
        actual = run('actual', [d / 'actual'])
        expected = run('expected', [d / 'expected'])
        assert (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout) == (0, b''), case
        results.append({'case': case, 'roundtrip': True, 'matches_gcc': True})
        bad = copy.deepcopy(tree)
        if case == 'choose-expr':
            choose = next(n for n in nodes(bad) if n.get('kind') == 'ChooseExpr')
            del choose['inner'][0]['value']
        elif case == 'wide-array-init':
            literal = next(n for n in nodes(bad) if n.get('kind') == 'StringLiteral')
            literal['value'] = 'U"a"'
        elif case == 'wide-literals':
            # Wide constants beyond signed wchar_t that no plain constant spells.
            for literal in nodes(bad):
                if literal.get('kind') == 'CharacterLiteral' and literal.get('value') == 256:
                    literal['value'] = 2 ** 31
        else:
            # A conflicting block prototype must not replace the existing definition.
            decl = next(n for n in nodes(bad) if n.get('kind') == 'FunctionDecl'
                        and n.get('name') == 'earlier' and not any(
                            c.get('kind') == 'CompoundStmt' for c in n.get('inner', [])))
            decl['type']['qualType'] = 'void (int)'
        inp.write_text(json.dumps(bad))
        rejected = run('malformed', [ROOT / '.lake/build/bin/cfront', 'ail', inp])
        assert rejected.returncode == 1, (case, rejected.stderr.decode())
        results.append({'case': case + '-malformed', 'rejected': True})
        inp.write_bytes(ast.stdout)
    src = ROOT / 'examples/cfront/choose-constancy-reject.c'
    ast = subprocess.run([str(a.clang_json), str(src)], capture_output=True, check=True)
    inp = a.output / 'choose-constancy-reject.json'
    inp.write_bytes(ast.stdout)
    rejected = subprocess.run([str(ROOT / '.lake/build/bin/cfront'), 'ail', str(inp)],
                              capture_output=True, timeout=90)
    assert rejected.returncode == 1 and b'constant_p argument may differ' in rejected.stderr
    results.append({'case': 'choose-constancy-reject', 'rejected': True})
    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps(results), flush=True)


if __name__ == '__main__':
    main()
