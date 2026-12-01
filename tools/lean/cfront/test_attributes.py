#!/usr/bin/env python3
"""GNU attribute execution and fail-closed checks, using explicit tools.

Retain generated C, Clang JSON, Ail and diagnostics under --output. Accepted
programs must roundtrip their JSON and match GCC's exit status and stdout.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]

# Over-aligned objects that stay rejected, with the reason: ccomp's frame base is only
# 16-aligned, and an object referenced before its alignment is raised (or declared
# elsewhere) cannot become a wrapper struct.
OVERALIGNED = {
    'aligned-objects': (r'''
int preceding = 1;
int global __attribute__((aligned(32), aligned(16))) = 7;
int main(void) {
  int local __attribute__((aligned(32))) = 9;
  static int saved __attribute__((aligned(64))) = 11;
  char defaulted __attribute__((aligned));
  if (__alignof__(global) != 32 || __alignof__(local) != 32 ||
      __alignof__(saved) != 64 || __alignof__(defaulted) != 16) return 1;
  if (((unsigned long)&global & 31) || ((unsigned long)&local & 31) ||
      ((unsigned long)&saved & 63) || ((unsigned long)&defaulted & 15)) return 2;
  return global + local + saved != 27;
}''', 'automatic storage aligned to 32 bytes'),
    'aligned-extern': (r'''
int x;
int main(void) {
  extern int x __attribute__((aligned(32)));
  x = 7;
  return __alignof__(x) != 32 || ((unsigned long)&x & 31) || x != 7;
}''', 'alignment raised above natural by a redeclaration'),
    'aligned-automatic': ('int main(void){int x __attribute__((aligned(32))); return __alignof__(x) != 32;}',
                          'automatic storage aligned to 32 bytes'),
    'aligned-extern-definition': ('extern char e[8] __attribute__((aligned(16))); char e[8] __attribute__((aligned(16))); '
                                  'int main(void){return e[0];}', 'over-aligned extern declaration'),
    'aligned-register': ('int main(void){register int r __attribute__((aligned(16))) = 0; return r;}',
                         'over-aligned register object'),
    'aligned-flexible': ('struct F { int n; int a[]; } f __attribute__((aligned(16))); int main(void){return f.n;}',
                         'flexible array member'),
    'aligned-packed-record': ('struct __attribute__((packed)) P { char a; int b; } p __attribute__((aligned(16))); '
                              'int main(void){return p.b;}', 'packed record'),
}
# Over-aligned objects become a struct whose one member carries the alignment.
WRAPPED = {
    'aligned-static': 'int main(void){static int x __attribute__((aligned(32))); return __alignof__(x) != 32;}',
    'aligned-c11': '_Alignas(32) int x; int main(void){return 0;}',
    'aligned-typedef-object': 'typedef int I __attribute__((aligned(16))); I x; int main(void){return 0;}',
    'aligned-typedef-local': 'typedef int I __attribute__((aligned(16))); int main(void){I x; return 0;}',
    'aligned-wrapped-addr': r'''
int printf(const char *, ...);
typedef unsigned long uintptr_t;
struct P { char c; short s; };
char pad0;
char g1 __attribute__((aligned(64)));
char pad1;
int g2[3] __attribute__((aligned(32))) = { 1, 2, 3 };
char pad2;
struct P g3 __attribute__((aligned(16))) = { 'x', 7 };
_Alignas(4096) static char page[100];
int *gp = g2;
int *gp1 = &g2[1];
struct P *pp = &g3;
static int rec(int d) {
  char c0 = 1;
  char l4[3] __attribute__((aligned(16))) = { 'a', 'b', 'c' };
  char c1 = 2;
  short l5 __attribute__((aligned(8)));
  static char s6 __attribute__((aligned(128)));
  static const char s7[5] __attribute__((aligned(32))) = "hey!";
  l5 = d;
  s6 += d;
  int bad = 0;
  bad |= ((uintptr_t)&l4 % 16) != 0;
  bad |= ((uintptr_t)l4 % 16) != 0;
  bad |= ((uintptr_t)&l5 % 8) != 0;
  bad |= ((uintptr_t)&s6 % 128) != 0;
  bad |= ((uintptr_t)s7 % 32) != 0;
  printf("d=%d bad=%d %c%c%c %d %d %d %s %zu %zu %zu %zu %zu\n", d, bad, l4[0], l4[1], l4[2], l5, s6, c0 + c1, s7,
         sizeof l4, sizeof l5, _Alignof(l4), __alignof__(l5), sizeof s7);
  if (d < 5) bad |= rec(d + 1);
  return bad;
}
int main(void) {
  int bad = 0;
  bad |= ((uintptr_t)&g1 % 64) != 0;
  bad |= ((uintptr_t)&g2 % 32) != 0;
  bad |= ((uintptr_t)g2 % 32) != 0;
  bad |= ((uintptr_t)&g3 % 16) != 0;
  bad |= ((uintptr_t)page % 4096) != 0;
  bad |= gp != g2 || gp1 != g2 + 1 || pp != &g3 || *gp1 != 2;
  g1 = 'q';
  g3.s += 1;
  g2[2] *= 5;
  page[99] = 3;
  printf("%c %d %d %d %c %d %d %zu %zu %zu %zu %zu\n", g1, g2[0], g2[1], g2[2], g3.c, g3.s, page[99], sizeof g1, sizeof g2, sizeof g3,
         _Alignof(g2), sizeof page);
  bad |= rec(0);
  printf("bad=%d %d %d %d\n", bad, pad0, pad1, pad2);
  return bad;
}''',
    'aligned-wrapped-types': r'''
int printf(const char *, ...);
typedef int A16 __attribute__((aligned(16)));
struct B { unsigned a : 3, b : 5; int c; };
union U { int i; char c[3]; };
A16 ta = 5;
struct B gb __attribute__((aligned(32))) = { 1, 2, 3 };
union U gu __attribute__((aligned(16))) = { 7 };
double _Complex gz __attribute__((aligned(32)));
typedef int v4 __attribute__((vector_size(16)));
v4 gv __attribute__((aligned(64))) = { 1, 2, 3, 4 };
int main(void) {
  A16 la = 6;
  struct B lb __attribute__((aligned(16))) = gb;
  union U lu __attribute__((aligned(16)));
  lu = gu;
  lb.b += 3;
  gz = 1.5;
  gv = gv + gv;
  int bad = ((unsigned long)&ta % 16) || ((unsigned long)&la % 16) || ((unsigned long)&gb % 32) ||
            ((unsigned long)&lb % 16) || ((unsigned long)&gz % 32) || ((unsigned long)&gv % 64);
  printf("%d %d %d %d %d %d %d %d %d %zu %zu\n", ta, la, lb.a, lb.b, lb.c, lu.i, (int)__real__ gz, gv[1], bad,
         sizeof lb, sizeof la);
  return bad;
}''',
    'aligned-wrapped-redecl': r'''
int printf(const char *, ...);
extern char ext[16];
char t1[8] __attribute__((aligned(16)));
char t1[8] __attribute__((aligned(16)));
int main(void) {
  extern char t1[8];
  t1[3] = 4;
  printf("%d %d\n", t1[3], (int)((unsigned long)t1 % 16));
  return 0;
}''',
    'aligned-wrapped-redecl2': r'''
int printf(const char *, ...);
char t1[8] __attribute__((aligned(16)));
int f(void) { return t1[2]; }
char t1[8] = { 1, 2, 3 };
int main(void) { printf("%d %d\n", f(), (int)((unsigned long)t1 % 16)); return 0; }''',
    'aligned-wrapped-constv': r'''
int printf(const char *, ...);
const int c __attribute__((aligned(16))) = 5;
volatile short v[3] __attribute__((aligned(32)));
static const char msg[] __attribute__((aligned(64))) = "hello";
int main(void) {
  const long lc __attribute__((aligned(16))) = 9;
  v[1] = c + lc;
  const int *pc = &c;
  printf("%d %d %s %zu %d\n", *pc, v[1], msg, sizeof msg, (int)(((unsigned long)msg % 64) + ((unsigned long)&lc % 16) + ((unsigned long)v % 32)));
  return 0;
}''',
    'aligned-record-object': r'''
struct S { char c; } __attribute__((aligned(32)));
struct S x __attribute__((aligned(64)));
int main(void) { return ((unsigned long)&x & 63) != 0; }''',
    # a wrapper's member of a record type with its own aligned attribute (#1387 with #1402)
    'aligned-record-wrapped': r'''
int printf(const char *, ...);
struct A { char c; } __attribute__((aligned(8)));
struct B { int x; struct A a; } __attribute__((aligned(4)));
typedef struct { short s; } __attribute__((aligned(16))) C;
struct A ga __attribute__((aligned(64))) = { 'g' };
C gc[2] __attribute__((aligned(32))) = { { 1 }, { 2 } };
int main(void) {
  struct A la __attribute__((aligned(16))) = { 'l' };
  struct B lb __attribute__((aligned(16))) = { 3, { 'b' } };
  static struct B sb __attribute__((aligned(64)));
  sb = lb;
  gc[1].s += la.c;
  int bad = ((unsigned long)&ga % 64) || ((unsigned long)gc % 32) || ((unsigned long)&la % 16) ||
            ((unsigned long)&lb % 16) || ((unsigned long)&sb % 64) || ((unsigned long)&gc[1] % 16);
  printf("%c %d %d %c %d %c %zu %zu %zu %zu %zu %zu %zu %d\n", ga.c, gc[0].s, gc[1].s, la.c, lb.x, sb.a.c, sizeof ga,
         sizeof gc, sizeof lb, _Alignof(struct A), _Alignof(struct B), __alignof__(la), __alignof__(gc), bad);
  return bad;
}''',
}
ACCEPT = {
    **WRAPPED,
    'typeof-effects': r'''
static int calls;
static int next(void) { return ++calls; }
#define MAX(a,b) ({ __typeof__(a) x=(a); __typeof__(b) y=(b); x>y?x:y; })
int main(void) {
  int n=3;
  int a=MAX(n++, 7);
  int b=MAX(next(), next());
  return a!=7 || n!=4 || b!=2 || calls!=2;
}''',
    'natural-alignment': r'''
int x __attribute__((aligned(4)));
int weak __attribute__((aligned(1)));
_Alignas(8) void *pointer;
int main(void) {
  int local __attribute__((aligned(4))) = 3;
  static int saved __attribute__((aligned(4))) = 5;
  return __alignof__(x) != 4 || __alignof__(weak) != 1 ||
    __alignof__(pointer) != 8 || local + saved != 8;
}''',
    'aligned-typedef': r'''
typedef int I __attribute__((aligned(16)));
typedef I J;
struct S { char c; J i; };
int main(void) {
  struct S s = {1, 5};
  if (sizeof(I) != sizeof(int) || _Alignof(I) != 16 || _Alignof(J) != 16) return 1;
  if (__alignof__(s.i) != 16 || sizeof(struct S) != 32) return 2;
  if ((unsigned long)&s.i - (unsigned long)&s != 16) return 3;
  return s.i != 5;
}''',
    'aligned-shadow': r'''
typedef int I __attribute__((aligned(16)));
int main(void) {
  if (_Alignof(I) != 16) return 1;
  { typedef int I; I x; if (_Alignof(I) != 4 || __alignof__(x) != 4) return 2; }
  return _Alignof(I) != 16;
}''',
    'mode-and-neutral': r'''
typedef unsigned long U __attribute__((mode(SI)));
struct S { unsigned int small __attribute__((mode(QI))); U word; };
static int value __attribute__((used, unused, deprecated)) = 7;
__attribute__((noinline, deprecated)) int f(void) { return value; }
int main(void) {
  struct S s = {255, 123456};
  return sizeof(U) != 4 || sizeof(s.small) != 1 || s.small != 255 ||
         s.word != 123456 || f() != 7;
}''',
    'aligned-record': r'''
struct S { char c; } __attribute__((aligned(32)));
struct T { char a; struct S s; char b; };
union U { char c; short i; } __attribute__((aligned(16)));
typedef struct { int a; int b; } __attribute__((aligned(32))) X;
typedef struct { X x[2]; int c; } Y;
struct S g, ga[3];
static struct S saved;
union U gu[2];
Y y[2];
struct S x __attribute__((aligned(32)));
static int check(int depth) {
  char pad = 1;
  union U u, ua[2];
  struct S *p = &ga[depth % 3];
  if (((unsigned long)&u & 15) || ((unsigned long)&ua[1] & 15) || ((unsigned long)p & 31)) return 1;
  return pad != 1 || (depth && check(depth - 1));
}
int main(void) {
  if (sizeof(struct S) != 32 || sizeof(union U) != 16 || sizeof(X) != 32 ||
      sizeof(struct T) != 96 || sizeof(Y) != 96) return 1;
  if (_Alignof(struct S) != 32 || _Alignof(union U) != 16 || __alignof__(struct T) != 32 ||
      __alignof__(g) != 32 || __alignof__(g.c) != 1) return 2;
  if (((unsigned long)&g & 31) || ((unsigned long)&saved & 31) || ((unsigned long)&x & 31) ||
      (char *)&ga[1] - (char *)&ga[0] != 32 || ((unsigned long)&gu[1] & 15) ||
      (char *)&y[1] - (char *)&y[0] != 96) return 3;
  return check(3) ? 4 : 0;
}''',
    # C11 _Alignof of a type keeps a requested alignment above 16 (gcc's TYPE_USER_ALIGN):
    # record-level (even below natural), a member's at least natural, nested and in arrays
    'aligned-record-alignof': r'''
int printf(const char *, ...);
typedef int v8si __attribute__((vector_size(32)));
struct A { int x; } __attribute__((aligned(32)));
struct B { int x __attribute__((aligned(32))); };
struct C { char c; struct A a; };
struct D { char c; struct A a[2]; };
struct G { v8si v; int y __attribute__((aligned(4))); };
struct H { v8si v; } __attribute__((aligned(8)));
struct I { _Alignas(32) int x; };
union U { struct A a; int i; };
struct J { struct { struct A a; }; int y; };
static struct G g;
int main(void) {
  printf("%zu %zu %zu %zu %zu %zu %zu %zu %zu %zu\n", _Alignof(struct A), _Alignof(struct B), _Alignof(struct C),
         _Alignof(struct D), _Alignof(struct G), _Alignof(struct H), _Alignof(struct I), _Alignof(union U),
         _Alignof(struct J), _Alignof(struct A[3]));
  return ((unsigned long)&g & 31) != 0;
}''',
    'aligned-record-natural': r'''
struct __attribute__((aligned(4))) S { int e; };
struct T { int a; double d; } __attribute__((aligned(4)));
struct S s = { 3 };
int main(void) {
  return sizeof(struct S) != 4 || sizeof(struct T) != 16 || _Alignof(struct T) != 8 || s.e != 3;
}''',
    'aligned-record-packed': r'''
struct c { double a; } __attribute__((packed)) __attribute__((aligned));
struct __attribute__((packed, aligned(8))) P { int a; int b; };
struct Q { char c; struct P p; };
static int f(struct c y) { return y.a == 32.25; }
int main(void) {
  struct c d = { 32.25 };
  struct Q q = { 1, { 2, 3 } };
  if (sizeof(struct c) != 16 || _Alignof(struct c) != 16) return 1;
  if (sizeof(struct P) != 8 || sizeof(struct Q) != 16 || q.p.b != 3) return 2;
  return !f(d);
}''',
    'aligned-record-bitfield': r'''
struct c { unsigned int c:4, b:14, a:14; } __attribute__((aligned));
struct m { char p; unsigned q:5; short r; unsigned s:9; } __attribute__((aligned(32)));
struct c gc[3] = { {1, 2, 3}, {~1, 66, 9} };
struct m gm[2] = { {1, 2, 3, 4}, {5, 6, 7, 8} };
int main(void) {
  static struct c x = { ~1, 66, 9 };
  struct c l = { 5, 6, 7 };
  if (sizeof(struct c) != 16 || sizeof(struct m) != 32) return 1;
  if ((char *)&gc[1] - (char *)&gc[0] != 16 || ((unsigned long)&gm[1] & 31)) return 2;
  if (x.a != 9 || x.b != 66 || x.c != 14 || l.b != 6 || gc[1].b != 66) return 3;
  gm[1].s = 300;
  return gm[1].s != 300 || gm[1].r != 7 || gm[0].s != 4;
}''',
    'packed-neutral': r'''
struct __attribute__((packed)) S { char a; char b[3]; };
union __attribute__((packed)) U { char a; char b[3]; };
struct M { int a __attribute__((packed)); int b; };
struct __attribute__((packed)) A { int a __attribute__((aligned(4))); };
int main(void) {
  struct S s = {1, {2,3,4}}; union U u = {5}; struct M m = {6,7}; struct A a = {8};
  return sizeof(s) != 4 || _Alignof(struct S) != 1 || sizeof(u) != 3 ||
         sizeof(m) != 8 || _Alignof(struct M) != 4 || _Alignof(struct A) != 4 ||
         __alignof__(m.a) != 1 || __alignof__(m.b) != 4 ||
         s.b[2] + u.a + m.b + a.a != 24;
}''',
}
REJECT = {
    **{name: source for name, (source, _) in OVERALIGNED.items()},
    'packed-offset': 'struct __attribute__((packed)) S { char a; int b; }; int main(void){return 0;}',
    'packed-alignment': 'struct __attribute__((packed)) S { int a; }; int main(void){return 0;}',
    'packed-member': 'struct S { char a; int b __attribute__((packed)); int c; }; int main(void){return 0;}',
    'packed-union': 'union __attribute__((packed)) U { int a; char b; }; int main(void){return 0;}',
    'packed-bitfield': 'struct __attribute__((packed)) S { unsigned int a:3; }; int main(void){return 0;}',
    'packed-aligned-typedef': 'typedef int I __attribute__((aligned(16))); struct __attribute__((packed)) S { I i; }; int main(void){return 0;}',
    'weakened-typedef': 'typedef int I __attribute__((aligned(1))); int main(void){I i; return __alignof__(i);}',
    'aligned-function-type': 'typedef int I __attribute__((aligned(16))); typedef int F(I); F f; int main(void){return 0;}',
    'aligned-bitfield': 'typedef unsigned int I __attribute__((aligned(16))); struct S { I a:3; }; int main(void){return 0;}',
    'weak-object': 'int x __attribute__((weak)); int main(void){return 0;}',
    'aligned-record-local': r'''
struct S { char c; } __attribute__((aligned(32)));
int main(void) { struct S l; return ((unsigned long)&l & 31) != 0; }''',
    'aligned-member-local': r'''
struct S { char c __attribute__((aligned(32))); };
int main(void) { struct S l[2]; return ((unsigned long)&l[1] & 31) != 0; }''',
    'aligned-record-parameter': r'''
struct S { char c; } __attribute__((aligned(32)));
static int f(struct S s) { return ((unsigned long)&s & 31) != 0; }
int main(void) { struct S g = {0}; return f(g); }''',
    'aligned-record-compound': r'''
struct S { char c; } __attribute__((aligned(32)));
int main(void) { return ((unsigned long)&(struct S){1} & 31) != 0; }''',
    'aligned-record-value-member': r'''
struct S { char a[4]; } __attribute__((aligned(32)));
struct S g;
static struct S f(void) { return g; }
int main(void) { return ((unsigned long)f().a & 31) != 0; }''',
    'aligned-vector-local': r'''
typedef int V __attribute__((vector_size(32)));
int main(void) { V v = {1}; return ((unsigned long)&v & 31) != 0; }''',
    'aligned-vector-parameter': r'''
typedef int V __attribute__((vector_size(32)));
static int f(V v) { return ((unsigned long)&v & 31) != 0; }
int main(void) { V v = {1}; static V s; s = v; return f(s); }''',
    # gcc's _Alignof gives 16 for these (no requested alignment): not modelled
    'aligned-alignof-vector-record': 'typedef int V __attribute__((vector_size(32))); struct E { V v; }; int main(void){return _Alignof(struct E);}',
    'aligned-alignof-weak-member': 'typedef int V __attribute__((vector_size(32))); struct F { V v; int y __attribute__((aligned(1))); }; int main(void){return _Alignof(struct F);}',
    'aligned-record-packed-bytes': 'struct __attribute__((packed, aligned(4))) P { char a; short b; char c; }; int main(void){return 0;}',
    'aligned-record-declaration': 'struct __attribute__((aligned(16))) S; struct S { char a; }; int main(void){return sizeof(struct S);}',
}
# These formerly rejected layouts now have byte storage; the packed fixture
# suite exercises their loads, stores, offsets and initializers.
for name in ('packed-offset', 'packed-alignment', 'packed-member', 'packed-aligned-typedef'):
    ACCEPT[name] = REJECT.pop(name)



def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--clang-json', type=Path, required=True)
    p.add_argument('--ccomp', type=Path, required=True)
    p.add_argument('--runtime', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    p.add_argument('--cases', nargs='+', choices=list(ACCEPT) + list(REJECT))
    a = p.parse_args()
    a.output = a.output.resolve()
    a.output.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CCOMP_AIL_CACHE=str(a.output / 'compiler-cache'))
    results = []
    for name, source in {**ACCEPT, **REJECT}.items():
        if a.cases and name not in a.cases:
            continue
        d = a.output / name
        d.mkdir(exist_ok=True)
        src = d / 'input.c'
        src.write_text(source + '\n')

        def run(stage, args):
            r = subprocess.run(list(map(str, args)), capture_output=True, timeout=180, env=env)
            (d / (stage + '.stdout')).write_bytes(r.stdout)
            (d / (stage + '.stderr')).write_bytes(r.stderr)
            return r

        clang = run('clang', [a.clang_json, src])
        clang.check_returncode()
        inp = d / 'input.json'
        inp.write_bytes(clang.stdout)
        rt = run('decode', [ROOT / '.lake/build/bin/cfront', 'decode', inp])
        rt.check_returncode()
        assert json.loads(rt.stdout) == json.loads(clang.stdout), name
        ail = run('ail', [ROOT / '.lake/build/bin/cfront', 'ail', inp])
        if name in REJECT:
            assert ail.returncode == 1, (name, ail.stderr.decode())
            if name in OVERALIGNED:
                assert OVERALIGNED[name][1].encode() in ail.stderr, (name, ail.stderr.decode())
            results.append({'case': name, 'rejected': True, 'roundtrip': True})
            continue
        ail.check_returncode()
        tail = d / 'output.sexp'
        tail.write_bytes(ail.stdout)
        run('ccomp', [a.ccomp, '--ail-from-oracle', '--runtime', a.runtime,
                      '-o', d / 'actual', tail]).check_returncode()
        run('gcc', ['gcc', '-std=gnu11', '-w', '-O0', src, '-o', d / 'expected']).check_returncode()
        expected = run('expected', [d / 'expected'])
        actual = run('actual', [d / 'actual'])
        assert expected.returncode == 0, (name, expected.returncode)
        matches = (actual.returncode, actual.stdout) == (expected.returncode, expected.stdout)
        results.append({'case': name, 'matches_gcc': matches, 'roundtrip': True,
                        'actual_exit': actual.returncode, 'expected_exit': expected.returncode})
    (a.output / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps(results, indent=2))
    raise SystemExit(any(r.get('matches_gcc') is False for r in results))


if __name__ == '__main__':
    main()
