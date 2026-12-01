#!/usr/bin/env python3
"""Check record translation against GCC, rejection boundaries, and AST-id independence.

Build cfront first. Uses the executables supplied on the command line; compiler
runtime caching is configured by the caller (CCOMP_AIL_CACHE).
"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def run(args, *, ok=True):
    p = subprocess.run([str(a) for a in args], capture_output=True, timeout=120)
    if ok and p.returncode:
        raise AssertionError(f'{args[0]} exited {p.returncode}: {p.stderr.decode()[-1200:]}')
    return p


def nodes(n):
    yield n
    for key in ('inner', 'array_filler'):
        for child in n.get(key, []):
            yield from nodes(child)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--clang', required=True, type=Path)
    ap.add_argument('--cfront', default='.lake/build/bin/cfront', type=Path)
    ap.add_argument('--ccomp', required=True, type=Path)
    ap.add_argument('--runtime', required=True, type=Path)
    ap.add_argument('--cc', default='gcc')
    ap.add_argument('--keep', type=Path)
    args = ap.parse_args()
    for name in ('clang', 'cfront', 'ccomp', 'runtime'):
        setattr(args, name, getattr(args, name).resolve())
    root = Path(__file__).resolve().parents[2]
    rejects = {
        'reject-flex-init': 'flexible array member',
    }
    with tempfile.TemporaryDirectory() as tmp:
        work = args.keep.resolve() if args.keep else Path(tmp)
        work.mkdir(parents=True, exist_ok=True)
        for src in sorted((root / 'examples/cfront/records').glob('*.c')):
            name = src.stem
            ast = work / (name + '.json')
            ast.write_bytes(run([args.clang, '-std=gnu11', '-Xclang', '-ast-dump=json',
                                 '-fsyntax-only', src]).stdout)
            translated = run([args.cfront, 'ail', ast], ok=False)
            if name in rejects:
                assert translated.returncode == 1, (name, translated.returncode)
                assert rejects[name] in translated.stderr.decode(), (name, translated.stderr)
                print('PASS reject', name, flush=True)
                continue
            assert translated.returncode == 0, (name, translated.stderr)
            ail = work / (name + '.sexp')
            ail.write_bytes(translated.stdout)
            ref, binary = work / (name + '.gcc'), work / (name + '.cfront')
            run([args.cc, '-std=gnu11', '-O0', src, '-o', ref])
            run([args.ccomp, '--ail-from-oracle', '--runtime', args.runtime, '-o', binary, ail])
            a, b = run([ref], ok=False), run([binary], ok=False)
            assert a.returncode == 0 and b.returncode == a.returncode and b.stdout == a.stdout, (
                name, a.returncode, b.returncode, a.stdout, b.stdout)
            # Pointer-shaped Clang node ids only match references; output is deterministic.
            second = run([args.clang, '-std=gnu11', '-Xclang', '-ast-dump=json',
                          '-fsyntax-only', src]).stdout
            ast.write_bytes(second)
            assert run([args.cfront, 'ail', ast]).stdout == translated.stdout, name
            roundtrip = run([args.cfront, 'decode', ast]).stdout
            assert json.loads(roundtrip) == json.loads(second), name
            print('PASS execution, determinism, JSON roundtrip', name, flush=True)
        # Malformed references must reject even if the member spelling is valid.
        good = json.loads((work / 'aggregates.json').read_bytes())
        fields = [n for n in nodes(good) if n.get('kind') == 'FieldDecl']
        member = next(n for n in nodes(good) if n.get('kind') == 'MemberExpr')
        member['referencedMemberDecl'] = 'missing'
        bad = work / 'bad-member.json'
        bad.write_text(json.dumps(good))
        p = run([args.cfront, 'ail', bad], ok=False)
        assert p.returncode == 1 and b'unknown field' in p.stderr, p.stderr
        member['referencedMemberDecl'] = next(f['id'] for f in fields if f.get('name') == 'x')
        member['name'] = 'x'
        bad.write_text(json.dumps(good))
        p = run([args.cfront, 'ail', bad], ok=False)
        assert p.returncode == 1 and b'another tag' in p.stderr, p.stderr
        good = json.loads((work / 'aggregates.json').read_bytes())
        union = next(n for n in nodes(good) if n.get('kind') == 'InitListExpr' and 'field' in n)
        union['field']['id'] = next(f['id'] for f in fields if f.get('name') == 'x')
        bad.write_text(json.dumps(good))
        p = run([args.cfront, 'ail', bad], ok=False)
        assert p.returncode == 1 and b'another tag' in p.stderr, p.stderr
        print('PASS invalid field and union initializer references', flush=True)
        good = json.loads((work / 'bitfield-scopes.json').read_bytes())
        member = next(n for n in nodes(good)
                      if n.get('kind') == 'MemberExpr' and n.get('name') == 'a')
        other = next(n for n in nodes(good)
                     if n.get('kind') == 'FieldDecl' and n.get('name') == 'a'
                     and n['id'] != member['referencedMemberDecl'])
        member['referencedMemberDecl'] = other['id']
        bad.write_text(json.dumps(good))
        p = run([args.cfront, 'ail', bad], ok=False)
        assert p.returncode == 1 and b'another tag' in p.stderr, p.stderr
        print('PASS invalid bit-field owner reference', flush=True)


if __name__ == '__main__':
    main()
