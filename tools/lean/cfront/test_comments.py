#!/usr/bin/env python3
"""Check real Clang comments, opaque descendants, and fail-closed semantic decoding.

Run after building cfront: python3 tools/cfront/test_comments.py --clang /path/to/clang
"""

import argparse
import copy
import json
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def without_comments(value):
    if isinstance(value, dict):
        return {key: without_comments(child) for key, child in value.items()}
    if isinstance(value, list):
        return [without_comments(child) for child in value
                if not isinstance(child, dict) or child.get('kind') != 'FullComment']
    return value


def walk(value):
    if isinstance(value, dict):
        yield value
        for child in value.values():
            yield from walk(child)
    elif isinstance(value, list):
        for child in value:
            yield from walk(child)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--clang', default='clang')
    args = parser.parse_args()
    result = subprocess.run([args.clang, '-x', 'c', '-std=gnu11', '-nostdinc',
                             '-Xclang', '-ast-dump=json', '-fsyntax-only',
                             str(ROOT / 'examples/cfront/comments.c')],
                            check=True, capture_output=True, text=True)
    original = json.loads(result.stdout)
    comments = [node for node in walk(original) if node.get('kind') == 'FullComment']
    assert len(comments) >= 8, f'fixture has only {len(comments)} attached comments'
    kinds = {node.get('kind') for node in walk(original)}
    assert {'HTMLStartTagComment', 'ParamCommandComment', 'BlockCommandComment'} <= kinds
    # Future comment schemas and descendants must stay opaque, including arbitrary JSON values.
    augmented = copy.deepcopy(original)
    for node in walk(augmented):
        if node.get('kind') == 'FullComment':
            node['futureMetadata'] = {'text': 'λ and \\ escapes', 'null': None, 'flag': False}
            node.setdefault('inner', []).append({'kind': 'FutureComment', 'value': [1, True, None]})
    with tempfile.TemporaryDirectory(prefix='cfront-comments.') as tmp:
        path = Path(tmp) / 'input.json'

        def run(command, tree):
            path.write_text(json.dumps(tree))
            return subprocess.run([str(ROOT / '.lake/build/bin/cfront'), command, str(path)],
                                  capture_output=True, text=True, timeout=60)

        baseline = run('ail', without_comments(original))
        assert baseline.returncode == 0, baseline.stderr
        for tree in (original, augmented):
            decoded = run('decode', tree)
            assert decoded.returncode == 0, decoded.stderr
            assert json.loads(decoded.stdout) == tree, 'comment roundtrip changed JSON'
            translated = run('ail', tree)
            assert translated.returncode == 0, translated.stderr
            assert translated.stdout == baseline.stdout, 'comments changed typed Ail'
        # An unknown semantic kind outside FullComment still rejects.
        bad = copy.deepcopy(original)
        bad['inner'].append({'id': 'unknown', 'kind': 'FutureExpression'})
        for command in ('decode', 'ail'):
            rejected = run(command, bad)
            assert rejected.returncode == 3, rejected.stderr
            assert 'unknown node kind FutureExpression' in rejected.stderr
        # Comment descendants are opaque only inside a FullComment subtree.
        bad['inner'][-1]['kind'] = 'TextComment'
        rejected = run('decode', bad)
        assert rejected.returncode == 3 and 'unknown node kind TextComment' in rejected.stderr
        # Semantic keys and the translation-unit boundary remain checked.
        bad = copy.deepcopy(original)
        bad['futureSemanticKey'] = True
        rejected = run('decode', bad)
        assert rejected.returncode == 3 and 'unknown key futureSemanticKey' in rejected.stderr
        rejected = run('decode', comments[0])
        assert rejected.returncode == 3 and 'not a TranslationUnitDecl' in rejected.stderr
    print(f'PASS: {len(comments)} real FullComment subtrees; exact JSON and identical typed Ail; '
          'opaque future comment data; semantic failures remain closed')


if __name__ == '__main__':
    main()
