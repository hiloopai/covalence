#!/usr/bin/env python3
"""Execute packed-record fixtures against GCC using explicit compiler paths."""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
REJECT = {
    'bitfield': 'struct __attribute__((packed)) S { int b:3; };',
    'long-double': 'struct __attribute__((packed)) S { char c; long double d; };',
    'float-sizeof': 'struct __attribute__((packed)) S { char c; float f; }; int main(void){return sizeof(struct S);}',
    'complex-alignof': 'struct S { char c; _Complex float z __attribute__((packed)); int n; }; int main(void){return _Alignof(struct S);}',
    'float-nested-sizeof': 'struct __attribute__((packed)) S { char c; float f; }; struct O { int a; struct S s; } o; int main(void){return sizeof o;}',
    'float-constant': 'struct __attribute__((packed)) S { char c; double d; }; int main(void){struct S s={1,1.5};return s.c;}',
    'negative-zero': 'struct __attribute__((packed)) S { char c; double d; }; int main(void){struct S s={1,-0.0};return s.c;}',
    'float-runtime': 'double g; struct __attribute__((packed)) S { char c; double d; }; int main(void){struct S s={1,g};return s.c;}',
    'runtime-increment': 'struct __attribute__((packed)) S { char c; int n; }; int main(void){int i=0;struct S s={1,i++};return s.n;}',
    'runtime-volatile': 'typedef volatile int vi; vi v; struct __attribute__((packed)) S { char c; int n; }; int main(void){struct S s={1,v};return s.n;}',
    'runtime-literal': 'typedef struct { short v; } __attribute__((packed)) J; struct __attribute__((packed)) N { J m; int t; }; int main(void){int i=0;struct N n={(J){i++},1};return n.m.v;}',
    'struct-value': 'typedef struct { short v; } __attribute__((packed)) J; struct __attribute__((packed)) N { J m; int t; }; int main(void){J j={5};struct N n={j,1};return n.m.v;}',
    'complex-scalar': 'struct __attribute__((packed)) S { _Complex double z; char c; }; int main(void){struct S s={1};return s.c;}',
    'complex-negative-zero': 'struct __attribute__((packed)) S { _Complex float z; char c; }; int main(void){struct S s={-0.0};return s.c;}',
    'flexible': 'struct __attribute__((packed)) S { char c; int a[]; };',
    'union': 'union __attribute__((packed)) U { int n; char c; };',
    'rvalue': 'struct __attribute__((packed)) S { char c; int n; }; struct S f(void); int main(void){return f().n;}',
    'runtime-init': 'struct __attribute__((packed)) S { char c; int n; }; int f(void); int main(void){struct S s={1,f()};return s.n;}',
    'relocation': 'int n; struct __attribute__((packed)) S { char c; int *p; }; struct S s={1,&n};',
    'pragma': '#pragma pack(2)\nstruct S { char c; int n; };',
}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang-json', type=Path, required=True)
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    a = p.parse_args()
    a.output = a.output.resolve()
    a.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str(a.output / 'compiler-cache'))
    cfront = ROOT / '.lake/build/bin/cfront'
    rows = []
    sources = {p.stem: p.read_text() for p in sorted((ROOT / 'examples/cfront').glob('packed-*.c'))}
    sources.update(REJECT)
    for name, source in sources.items():
        d = a.output / name
        d.mkdir(exist_ok=True)
        src = d / 'input.c'
        src.write_text(source + '\n')

        def run(stage, args):
            r = subprocess.run(list(map(str, args)), capture_output=True, timeout=120, env=env)
            (d / (stage + '.stdout')).write_bytes(r.stdout)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            return r

        ast = run('clang', [a.clang_json, src])
        ast.check_returncode()
        inp = d / 'input.json'
        inp.write_bytes(ast.stdout)
        rt = run('decode', [cfront, 'decode', inp])
        assert rt.returncode == 0 and json.loads(rt.stdout) == json.loads(ast.stdout), name
        ail = run('ail', [cfront, 'ail', inp])
        if name in REJECT:
            assert ail.returncode == 1, (name, ail.stderr)
            rows.append({'case': name, 'rejected': True, 'diagnostic': ail.stderr.decode()})
        else:
            assert ail.returncode == 0, (name, ail.stderr)
            if name == 'packed-layout':
                ids = {}

                def remap(value):
                    if isinstance(value, dict):
                        return {k: remap(v) for k, v in value.items()}
                    if isinstance(value, list):
                        return [remap(v) for v in value]
                    if isinstance(value, str) and value.startswith('0x'):
                        return ids.setdefault(value, hex(0x1000 + 16 * len(ids)))
                    return value

                changed = d / 'remapped.json'
                changed.write_text(json.dumps(remap(json.loads(ast.stdout))))
                repeated = run('remapped', [cfront, 'ail', changed])
                assert (repeated.returncode, repeated.stdout) == (ail.returncode, ail.stdout), name
            tail = d / 'output.sexp'
            tail.write_bytes(ail.stdout)
            run('compile', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                            '-o', d / 'actual', tail]).check_returncode()
            run('gcc', ['gcc', '-std=gnu11', '-O0', '-w', src, '-o', d / 'expected']).check_returncode()
            x, y = run('actual', [d / 'actual']), run('expected', [d / 'expected'])
            assert y.returncode == 0, (name, 'invalid GCC fixture', y.returncode)
            assert (x.returncode, x.stdout) == (y.returncode, y.stdout), (name, x.returncode, y.returncode)
            rows.append({'case': name, 'matches_gcc': True})
        print(rows[-1], flush=True)
    (a.output / 'results.json').write_text(json.dumps(rows, indent=2) + '\n')
    print(f'PASS: {len(rows)} packed execution/rejection fixtures and JSON roundtrips')


if __name__ == '__main__':
    main()
