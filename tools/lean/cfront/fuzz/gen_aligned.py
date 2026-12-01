"""idea876 targeted generator: over-aligned objects (declaration alignment above the type's natural one), which cfront
stores as a wrapper struct whose one member carries the alignment.
usage: python3 -I gen_aligned.py SEED  -> C on stdout.
Objects of scalar, array, struct and union types, at file scope (external and static), block-scope static and
automatic (aligned at most 16: ccomp's frame base is only 16-aligned), aligned by `aligned(N)`, bare `aligned`,
`_Alignas(N)`, an aligned typedef, or several of them; naturally aligned objects are mixed in. Every object is checked
for its address modulo its alignment, sizeof and __alignof__, then read, written (directly, through pointers and
static address constants, by memcpy, struct copy, compound assignment, ++/--), passed to functions as a pointer or
decayed array, used from a recursive function whose automatic objects move with the frame, and printed at the end.
gcc -O0 is the oracle: every value is printed. UB avoidance: arithmetic is unsigned, indices are in bounds, no object
is read before it is written or initialised."""
import random
import sys

PRELUDE = r'''extern int printf(const char *, ...);
extern void *memcpy(void *, const void *, unsigned long);
typedef unsigned long uptr;
static void pu(unsigned long v) { printf("%lu\n", v); }
static int calls;
'''
# name, size (= natural alignment on x86-64)
SCALARS = [('char', 1), ('unsigned char', 1), ('short', 2), ('unsigned short', 2), ('int', 4), ('unsigned', 4),
           ('long', 8), ('unsigned long', 8), ('long long', 8)]


class G:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.n = 0
        self.decls = []
        self.objs = []  # (name, type, kind, align or None, scope) kind: scalar|array|record
        self.records = []  # (tag, members [(m, scalar, count or None)], size, align)

    def fresh(self, p):
        self.n += 1
        return f'{p}{self.n}'

    def p(self, k):
        return self.r.random() < k

    def record(self):
        r = self.r
        tag = self.fresh('R')
        kw = 'union' if self.p(0.25) else 'struct'
        mems = []
        for i in range(r.randint(1, 4)):
            t, _ = r.choice(SCALARS)
            mems.append((f'm{i}', t, r.randint(1, 5) if self.p(0.35) else None))
        body = ' '.join(f'{t} {m}{f"[{c}]" if c else ""};' for m, t, c in mems)
        self.decls.append(f'{kw} {tag} {{ {body} }};')
        self.records.append((f'{kw} {tag}', mems))
        return f'{kw} {tag}', mems

    def otype(self):
        """(C type before the declarator, array count or None, natural alignment, leaves) of a fresh object type."""
        r = self.r
        k = r.randrange(10)
        if k < 4:
            t, a = r.choice(SCALARS)
            return t, None, a, [('', t)]
        if k < 7:
            t, a = r.choice(SCALARS)
            c = r.randint(1, 24)
            return t, c, a, [(f'[{i}]', t) for i in range(c)]
        t, mems = self.record() if not self.records or self.p(0.6) else r.choice(self.records)
        a = max(dict(SCALARS)[mt] for _, mt, _ in mems)
        leaves = []
        for m, mt, c in mems:
            leaves += [(f'.{m}[{i}]', mt) for i in range(c)] if c else [(f'.{m}', mt)]
        if t.startswith('union'):
            leaves = leaves[:1]  # only the last-written member is read: write and read one
        if self.p(0.3):
            c = r.randint(1, 4)
            return t, c, a, [(f'[{i}]{x}', mt) for i in range(c) for x, mt in leaves]
        return t, None, a, leaves

    def alignment(self, natural, auto):
        r = self.r
        top = 16 if auto else r.choice([32, 64, 128, 256, 4096] if self.p(0.1) else [16, 32, 64])
        choices = [k for k in (1, 2, 4, 8, 16, 32, 64, 128, 256, 4096) if natural < k <= top]
        if not choices or self.p(0.1):
            return None  # natural alignment (or none requested)
        return r.choice(choices)

    def spell(self, name, t, c, k, natural):
        """A declaration of `name` with alignment k (None: plain)."""
        r = self.r
        arr = f'[{c}]' if c else ''
        if k is None:
            return f'{t} {name}{arr}'
        form = r.randrange(5)
        if form == 0 and k == 16:
            return f'{t} {name}{arr} __attribute__((aligned))'
        if form == 1:
            return f'_Alignas({k}) {t} {name}{arr}'
        if form == 2 and not c:
            td = self.fresh('A')
            self.decls.append(f'typedef {t} {td} __attribute__((aligned({k})));')
            return f'{td} {name}'
        if form == 3:
            lo = r.choice([x for x in (1, 2, 4, 8, 16) if x <= k])
            return f'{t} {name}{arr} __attribute__((aligned({lo}), aligned({k})))'
        return f'{t} {name}{arr} __attribute__((aligned({k})))'

    def init(self, c, leaves, const):
        r = self.r
        if const:
            vals = [str(r.randrange(100)) for _ in leaves]
        else:
            vals = [f'(calls + {r.randrange(100)})' for _ in leaves]
        if len(leaves) == 1 and leaves[0][0] == '':
            return vals[0]
        # leaves of records within arrays: brace elision covers both
        return '{ ' + ', '.join(vals) + ' }'

    def program(self):
        r = self.r
        body, rec, checks = [], [], []
        statics, autos = [], []
        for i in range(r.randint(3, 8)):
            t, c, nat, leaves = self.otype()
            where = r.choice(['global', 'static', 'blockstatic', 'auto', 'auto'])
            k = self.alignment(nat, where == 'auto')
            name = self.fresh({'global': 'g', 'static': 's', 'blockstatic': 'b', 'auto': 'l'}[where])
            d = self.spell(name, t, c, k, nat)
            has_init = self.p(0.6)
            full = d + (f' = {self.init(c, leaves, where != "auto")}' if has_init else '')
            o = (name, t, c, leaves, k or nat, where, has_init)
            if where == 'global':
                self.decls.append(f'{full};')
            elif where == 'static':
                self.decls.append(f'static {full};')
            elif where == 'blockstatic':
                body.append(f'  static {full};')
            else:
                body.append(f'  {full};')
                if not has_init:
                    body.append(f'  memcpy(&{name}, (char[sizeof {name}]){{0}}, sizeof {name});' if self.p(0.5)
                                else '  ' + ' '.join(f'{name}{x} = 0;' for x, _ in leaves))
            (autos if where == 'auto' else statics).append(o)
            # a recursive function: its automatic copy moves with the frame
            if where == 'auto' and self.p(0.4):
                f = self.fresh('rec')
                dd = self.spell(f'{name}r', t, c, k, nat).replace(name + 'r', 'v')
                self.decls.append(
                    f'static unsigned long {f}(int d) {{\n  char pad[{r.randint(1, 40)}]; pad[0] = d;\n  {dd};\n'
                    f'  unsigned long bad = ((uptr)&v % {k or nat}) + (uptr)pad[0] * 0;\n'
                    + ''.join(f'  v{x} = d + {j};\n' for j, (x, _) in enumerate(leaves[:4]))
                    + f'  if (d < 4) bad += {f}(d + 1);\n'
                    + ''.join(f'  bad += (unsigned long)v{x};\n' for x, _ in leaves[:4])
                    + '  return bad;\n}')
                rec.append(f'  pu({f}(0));')
        for name, t, c, leaves, a, where, _ in statics + autos:
            checks.append(f'  pu((uptr)&{name} % {a}); pu(sizeof {name}); pu(__alignof__({name}));')
            if c:
                checks.append(f'  pu((uptr){name} % {a}); pu(sizeof {name} / sizeof {name}[0]);')
        # static address constants of static-storage objects
        for name, t, c, leaves, a, where, _ in statics:
            if where in ('global', 'static') and self.p(0.5):
                pn = self.fresh('p')
                tgt = f'&{name}' if not c else f'{name} + {r.randrange(c)}'
                self.decls.append(f'static {t} *{pn} = {tgt};')
                checks.append(f'  pu({pn} == {tgt}); pu((uptr){pn} - (uptr)&{name});')
                if t in dict(SCALARS):
                    checks.append(f'  *{pn} = ({t})({r.randrange(50)} + calls); pu((unsigned long)*{pn});')
        objs = statics + autos
        helpers = {}
        ops = []
        for i in range(r.randint(8, 20)):
            name, t, c, leaves, a, where, _ = r.choice(objs)
            x, lt = r.choice(leaves)
            lv = f'{name}{x}'
            k = r.randrange(7)
            if k <= 1:
                other = r.choice(objs)
                ox, olt = r.choice(other[3])
                op = r.choice(['=', '+=', '^=', '|='] if lt.startswith('unsigned') else ['=', '^=', '|='])
                ops.append(f'  {lv} {op} ({lt})((unsigned long){other[0]}{ox} * {r.randint(1, 9)}u + {r.randrange(50)}u);')
            elif k == 2:
                ops.append(f'  {lv}++; --{lv}; {lv} += 3;' if lt.startswith('unsigned')
                           else f'  {lv} = ({lt})(((unsigned long){lv} & 15u) + 1u);')
            elif k == 3:
                # through a pointer to the whole object
                key = (t, c)
                if key not in helpers:
                    hn = self.fresh('h')
                    ptr = f'{t} (*q)[{c}]' if c else f'{t} *q'
                    deref = '(*q)' if c else '(*q)'
                    xs, xt = leaves[r.randrange(len(leaves))]
                    self.decls.append(f'static void {hn}({ptr}) {{ calls++; {deref}{xs} = ({xt})(((unsigned long){deref}{xs} & 255u) + 1u); }}')
                    helpers[key] = (hn, xs)
                hn, xs = helpers[key]
                ops.append(f'  {hn}(&{name}); pu((unsigned long){name}{xs});')
            elif k == 4 and c:
                # a decayed array argument and pointer arithmetic
                ops.append(f'  {{ {t} *e = {name}; e[{c - 1}] = e[0]; pu((uptr)(e + {c - 1}) - (uptr){name}); }}')
            elif k == 5:
                # copy between two objects of the same type
                same = [o for o in objs if o[1] == t and o[2] == c and o[0] != name]
                if same:
                    o2 = r.choice(same)
                    if c:
                        ops.append(f'  memcpy({o2[0]}, {name}, sizeof {name});')
                    else:
                        ops.append(f'  {o2[0]} = {name};')
            else:
                ops.append(f'  pu((unsigned long){lv}); pu((uptr)&{lv} - (uptr)&{name});')
        tail = []
        for name, t, c, leaves, a, where, _ in objs:
            tail += [f'  pu((unsigned long){name}{x});' for x, _ in leaves]
        out = [PRELUDE] + self.decls + ['int main(void) {'] + body + checks + rec + ops + tail + ['  return 0;', '}']
        return '\n'.join(out) + '\n'


if __name__ == '__main__':
    sys.stdout.write(G(int(sys.argv[1])).program())
