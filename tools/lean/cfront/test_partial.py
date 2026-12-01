#!/usr/bin/env python3
"""Exercise partial Ail translation with real Clang ASTs, including rollback.

Run after building cfront: python3 tools/cfront/test_partial.py --clang /path/to/clang
"""

import argparse
import copy
import json
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def read_sexp(text):
    """Read the printed Ail structure without depending on an external evaluator."""
    stack = [[]]
    for token in re.findall(r'\(|\)|"(?:\\.|[^"\\])*"|[^\s()]+', text):
        if token == '(':
            stack.append([])
        elif token == ')':
            stack[-2].append(stack.pop())
        else:
            stack[-1].append(token)
    assert len(stack) == 1 and len(stack[0]) == 1, 'unbalanced Ail document'
    return stack[0][0]


def walk(node):
    if isinstance(node, list):
        yield node
        for child in node:
            yield from walk(child)


def symbol_name(sym):
    assert sym[0] == 'Symbol', sym
    return next(json.loads(n[1]) for n in walk(sym[3]) if n[0] == '$str')


def json_walk(node):
    yield node
    for child in node.get('inner', []):
        yield from json_walk(child)


def entries(xs):
    return {symbol_name(entry[1]): entry for entry in xs[1:]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--clang', default='clang')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='cfront-partial.') as tmp:
        source, path = Path(tmp) / 'input.c', Path(tmp) / 'input.json'

        def clang(text):
            source.write_text(text)
            result = subprocess.run([args.clang, '-x', 'c', '-std=gnu11', '-nostdinc',
                                     '-Xclang', '-ast-dump=json', '-fsyntax-only', str(source)],
                                    check=True, capture_output=True, text=True, timeout=60)
            return json.loads(result.stdout)

        def run(tree, partial=False):
            path.write_text(json.dumps(tree))
            cmd = [str(ROOT / '.lake/build/bin/cfront'), 'ail']
            if partial:
                cmd.append('--partial')
            return subprocess.run([*cmd, str(path)], capture_output=True, text=True, timeout=60)

        tree = clang((ROOT / 'examples/cfront/partial.c').read_text())
        strict, partial = run(tree), run(tree, True)
        assert strict.returncode == 1 and strict.stdout.startswith('($reject'), strict.stderr
        assert partial.returncode == 0, partial.stderr
        assert partial.stderr.splitlines() == [
            'cfront: skipped skipped: statement GCCAsmStmt is not supported yet',
            'cfront: skipped skipped_static: statement GCCAsmStmt is not supported yet',
            'cfront: skipped skipped_first: statement GCCAsmStmt is not supported yet',
        ], partial.stderr
        # The failed prefix must leave no state, including the counter used by later functions.
        minimal = copy.deepcopy(tree)
        skipped = next(n for n in minimal['inner'] if n.get('name') == 'skipped'
                       and any(c['kind'] == 'CompoundStmt' for c in n.get('inner', [])))
        body = next(n for n in skipped['inner'] if n['kind'] == 'CompoundStmt')
        asm = next(n for n in json_walk(body) if n['kind'] == 'GCCAsmStmt')
        body['inner'] = [asm]
        rolled_back = run(minimal, True)
        assert rolled_back.returncode == 0 and rolled_back.stdout == partial.stdout
        doc = read_sexp(partial.stdout)
        assert doc[0] == '$document_tail'
        startup, sigma = doc[4][1:]
        decls, objs, funcs, tags = map(entries, (sigma[1], sigma[2], sigma[3], sigma[5]))
        assert set(decls) == {'before', 'skipped', 'after', 'skipped_static',
                              'skipped_first', 'kept', 'main'}, set(decls)
        assert not objs, 'a failed body leaked its static object'
        assert set(tags) == {'discarded_tag'}, tags
        assert set(funcs) == {'before', 'after', 'kept', 'main'}, set(funcs)
        assert symbol_name(startup[1]) == 'main'
        externs = {symbol_name(e[2][1]): e[2][2][0] for e in sigma[6][1:]}
        assert externs['skipped'] == externs['skipped_first'] == 'IK_declaration', externs
        assert 'skipped_static' not in externs
        assert all(externs[f] == 'IK_definition' for f in funcs), externs
        for name in ('before', 'after'):
            calls = [n for n in walk(funcs[name]) if n[0] == 'AilEcall']
            returns = [n for n in walk(funcs[name]) if n[0] == 'AilSreturn']
            assert len(calls) == len(returns) == 1, name
            assert any(n[0] == 'AilEident' and n[1] == decls['skipped'][1]
                       for n in walk(calls[0])), f'{name}: reference to skipped function changed'

        # A skipped main is a declaration, with no startup symbol or placeholder body.
        skipped_main = run(clang('int main(void) { __asm__(""); return 0; }'), True)
        assert skipped_main.returncode == 0, skipped_main.stderr
        prog = read_sexp(skipped_main.stdout)[4]
        assert prog[1] == ['$none'] and prog[2][3] == ['$list'], prog

        # On supported inputs, both routes print exactly the same document.
        good = clang('int chosen = __builtin_choose_expr(1, 2, 3); '
                     'int twice(int x) { return x + x; } int main(void) { return twice(21)-42; }')
        strict, partial = run(good), run(good, True)
        assert strict.returncode == partial.returncode == 0
        assert strict.stdout == partial.stdout and partial.stderr == ''

        # Bad signatures, tags, typedefs and global initializers remain fatal.
        def assert_fatal(tree):
            strict, partial = run(tree), run(tree, True)
            assert strict.returncode == partial.returncode == 1, partial.stderr
            assert strict.stdout == partial.stdout and 'cfront: skipped' not in partial.stderr

        for text in (
            '_Atomic(int) bad(void); int main(void) { return 0; }',
            'typedef _Atomic(int) Bad; int main(void) { return 0; }',
            'double bad = __builtin_nan(""); int main(void) { return 0; }',
        ):
            assert_fatal(clang(text))
        bad_tag = clang('struct bad { int field; }; int main(void) { return 0; }')
        next(n for n in bad_tag['inner'] if n['kind'] == 'RecordDecl')['tagUsed'] = 'invalid'
        assert_fatal(bad_tag)

        # Partial mode never bypasses JSON schema checks, even inside a body.
        bad = copy.deepcopy(good)
        bad['inner'][-1]['inner'][-1]['inner'].append({'id': 'bad', 'kind': 'FutureStmt'})
        rejected = run(bad, True)
        assert rejected.returncode == 3 and 'unknown node kind FutureStmt' in rejected.stderr
        result = subprocess.run([str(ROOT / '.lake/build/bin/cfront'), 'decode', '--partial', str(path)],
                                capture_output=True, text=True, timeout=60)
        assert result.returncode == 2 and 'usage:' in result.stderr
    print('PASS: partial bodies, preserved declarations/calls, rollback, skipped main, '
          'strict parity, fatal declarations/initializers, schema and usage errors')


if __name__ == '__main__':
    main()
