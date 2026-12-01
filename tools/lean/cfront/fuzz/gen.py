"""idea870 targeted generator: small random C programs over the features csmith never emits and the head lowers by
hand (_Complex pairs, GNU vectors, packed records, wide/narrow bit-fields, GNU expression extensions).
usage: python3 -I gen.py SEED [FAMILY]  -> C on stdout.  FAMILY in complex|vector|packed|bitfield|gnu (default: by seed),
or one of idea#881's audit families builtin|widebf|cplx|pack|stmtexpr|vec (semantic and library builtins, wide
bit-fields, _Complex conversions, packed records, statement-expression positions, every vector operator), which keep
the forms the head rejects (known fail-closed classes) to the 15% of `rare` programs, or one of idea#888's packfloat|aligned
(floating and _Complex members of packed records; record- and member-level aligned(N)), with the same convention.
idea#889's families vla|alloca generate variable-length arrays and __builtin_alloca on cfront's arena (class Stack).
Every value is printed (doubles as their bit pattern), so gcc -O0 is the oracle and the first differing line names the
statement. UB avoidance: signed integer values carry a magnitude bound; an operation that could overflow is wrapped in
an unsigned cast instead; divisors are `| 1`; shift counts are masked; signed left shifts are not generated."""
import random
import sys

FAMILIES = ['complex', 'vector', 'packed', 'bitfield', 'gnu']
AUDIT = ['builtin', 'widebf', 'cplx', 'pack', 'stmtexpr', 'vec']  # idea#881: select with FAMILY
AUDIT2 = ['packfloat', 'aligned']  # idea#888
# name, bits, signed
INTS = [('signed char', 8, True), ('unsigned char', 8, False), ('short', 16, True), ('unsigned short', 16, False),
        ('int', 32, True), ('unsigned', 32, False), ('long', 64, True), ('unsigned long', 64, False),
        ('long long', 64, True), ('unsigned long long', 64, False)]
T = {n: (b, s) for n, b, s in INTS}
PRELUDE = r'''extern int printf(const char *, ...);
static void pd(double d) { union { double d; unsigned long u; } x; x.d = d; printf("%lx\n", x.u); }
static void pi(long v) { printf("%ld\n", v); }
static void pu(unsigned long v) { printf("%lu\n", v); }
static int calls;
'''


class G:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.n = 0
        self.decls = []
        self.body = []
        self.rare = self.p(0.15)  # forms the head rejects (known classes): only in some programs
        self.scalar_shift = self.p(0.15)

    def fresh(self, p='t'):
        self.n += 1
        return f'{p}{self.n}'

    def ch(self, xs):
        return self.r.choice(xs)

    def p(self, k):
        return self.r.random() < k

    # ---------- integer expressions with a magnitude bound ----------
    def lim(self, t):
        b, s = T[t]
        return (1 << (b - 1)) - 1 if s else (1 << b) - 1

    def prom(self, t):
        b, s = T[t]
        return 'int' if b < 32 else t

    def iconst(self, t):
        b, s = T[t]
        v = self.ch([0, 1, 2, 3, 7, 100, -1, -5, 1000, 123456, 1 << 20, (1 << b - 1) - 1 if s else (1 << b) - 1])
        v = self.r.randint(-60, 60) if self.p(0.5) else v
        if not s:
            v %= 1 << b
        elif not -(1 << b - 1) < v < (1 << b - 1):
            v = v % 100
        suf = {'long': 'L', 'unsigned long': 'UL', 'long long': 'LL', 'unsigned long long': 'ULL', 'unsigned': 'U'}.get(t, '')
        return (f'({t}){v}{suf}' if v >= 0 else f'({t})({v}{suf})'), t, abs(v)

    def iexpr(self, leaves, t, d):
        """An expression of type t (after an explicit cast); leaves: list of (text, type, bound)."""
        if d <= 0 or self.p(0.3):
            if leaves and self.p(0.75):
                e, lt, bd = self.ch(leaves)
                return self.cast(e, lt, bd, t)
            return self.iconst(t)
        b, s = T[t]
        op = self.ch(['+', '-', '*', '/', '%', '&', '|', '^', '<<', '>>', 'u-', '~', '?:', 'cmp', '!'])
        x = self.iexpr(leaves, t, d - 1)
        if op in ('u-', '~', '!'):
            if op == '!':
                return f'(({t})!{x[0]})', t, 1
            if s and op == '~':
                return f'(({t})~{x[0]})', t, x[2] + 1
            if s and x[2] <= self.lim(self.prom(t)):
                return f'(({t})- {x[0]})', t, min(x[2], self.lim(t) + 1)
            if s:
                return self.cast(f'(-(unsigned long long){x[0]})', 'unsigned long long', None, t)
            return f'(({t}){"-" if op == "u-" else "~"}{x[0]})', t, self.lim(t)
        if op == '?:':
            c = self.iexpr(leaves, t, d - 1)
            y = self.iexpr(leaves, t, d - 1)
            return f'({c[0]} ? {x[0]} : {y[0]})', t, max(x[2], y[2])
        y = self.iexpr(leaves, t, d - 1)
        if op == 'cmp':
            return f'(({t})({x[0]} {self.ch(["<", "<=", ">", ">=", "==", "!="])} {y[0]}))', t, 1
        pt = self.prom(t)
        L = self.lim(pt) if T[pt][1] else None
        if op in ('<<', '>>'):
            sh = self.r.randint(0, T[pt][0] - 1)
            if T[pt][1] and op == '<<':
                return self.cast(f'((unsigned long long){x[0]} << {sh % 32})', 'unsigned long long', None, t)
            nb = x[2] >> sh if op == '>>' else x[2] << sh
            return f'(({t})({x[0]} {op} {sh}))', t, (min(nb, self.lim(t) + 1) if s else self.lim(t))
        if op in ('/', '%'):
            if s and x[2] > self.lim(pt):
                return self.cast(f'((unsigned long long){x[0]} {op} ((unsigned long long){y[0]} | 1))', 'unsigned long long', None, t)
            return f'(({t})({x[0]} {op} ({y[0]} | 1)))', t, x[2]
        if op in ('&', '|', '^'):
            if s:
                nb = max(x[2], y[2])
                return f'(({t})({x[0]} {op} {y[0]}))', t, (1 << nb.bit_length()) if nb else 1
            return f'(({t})({x[0]} {op} {y[0]}))', t, self.lim(t)
        nb = x[2] * y[2] if op == '*' else x[2] + y[2]
        if L is not None and nb > L:
            u = 'unsigned long long'
            return self.cast(f'((({u}){x[0]}) {op} (({u}){y[0]}))', u, None, t)
        return f'(({t})({x[0]} {op} {y[0]}))', t, (min(nb, self.lim(t) + 1) if s else self.lim(t))

    def cast(self, e, ft, bd, t):
        b, s = T[t]
        if ft == t and bd is not None:
            return e, t, bd
        if bd is not None and (bd <= self.lim(t)):
            return f'(({t}){e})', t, bd
        return f'(({t}){e})', t, (self.lim(t) + 1 if s else self.lim(t))

    def pr(self, e, t):
        b, s = T[t] if t in T else (64, True)
        self.body.append(f'  {"pi" if s else "pu"}({e});')

    def program(self, fam):
        getattr(self, 'f_' + fam)()
        return PRELUDE + '\n'.join(self.decls) + '\nint main(void) {\n' + '\n'.join(self.body) + \
            '\n  printf("calls %d\\n", calls);\n  return 0;\n}\n'

    # ---------- _Complex ----------
    def f_complex(self):
        r = self.r
        self.decls.append('typedef _Complex double cd;\ntypedef _Complex float cf;')
        self.decls.append('static cd mk(double a, double b) { cd z; calls++; __real__ z = a; __imag__ z = b; return z; }')
        self.decls.append('static cf mkf(float a, float b) { cf z; calls++; __real__ z = a; __imag__ z = b; return z; }')
        self.decls.append('static cd id(cd z) { calls++; return z; }')
        self.decls.append('static double dv(double x) { calls++; return x; }')
        self.decls.append('struct CS { int tag; cd z; cf w; };')
        vals = ['0.0', '-0.0', '1.0', '-2.5', '3.25', '1e10', '0.1', '-7.0', '65536.5', '1e-3']
        cdv, cfv, rv = [], [], []
        for i in range(3):
            v = f'g{i}'
            self.decls.append(f'static cd {v};')
            self.body.append(f'  __real__ {v} = {r.choice(vals)}; __imag__ {v} = {r.choice(vals)};')
            cdv.append(v)
        for i in range(2):
            v = f'f{i}'
            self.decls.append(f'static cf {v};')
            self.body.append(f'  {v} = mkf({r.choice(vals)}f, {r.choice(vals)}f);')
            cfv.append(v)
        self.decls.append('static struct CS gs; static cd arr[3];')
        self.body.append(f'  gs.z = {cdv[0]}; gs.w = {cfv[0]}; arr[0] = {cdv[1]}; arr[1] = mk(2, 3); arr[2] = arr[1];')
        cdv += ['gs.z', 'arr[0]', 'arr[2]']
        cfv += ['gs.w']
        mul = self.p(0.1)

        def rexp(d):
            k = r.randrange(9)
            if d <= 0 or k == 0:
                return r.choice(vals + ['dv(1.5)'])
            if k == 1: return f'__real__ {cexp(d - 1)}'
            if k == 2: return f'__imag__ {cexp(d - 1)}'
            if k == 3: return f'(double){cexp(d - 1)}'
            if k == 4: return f'(double)({cexp(d - 1)} {r.choice(["==", "!="])} {cexp(d - 1)})'
            if k == 5: return f'(double)!{cexp(d - 1)}'
            if k == 6: return f'({cexp(d - 1)} ? {rexp(d - 1)} : {rexp(d - 1)})'
            if k == 7: return f'({rexp(d - 1)} {r.choice(["+", "-", "*"])} {rexp(d - 1)})'
            return f'(double)__real__ {fexp(d - 1)}'

        def fexp(d):
            k = r.randrange(6)
            if d <= 0 or k == 0: return r.choice(cfv)
            if k == 1: return f'({fexp(d - 1)} {r.choice(["+", "-"])} {fexp(d - 1)})'
            if k == 2: return f'(cf){cexp(d - 1)}'
            if k == 3: return f'- {fexp(d - 1)}'
            if k == 4: return f'({fexp(d - 1)} + {r.choice(vals)}f)'
            return f'mkf((float){rexp(d - 1)}, 1.5f)'

        def cexp(d):
            k = r.randrange(14)
            if d <= 0 or k == 0: return r.choice(cdv)
            if k == 1: return f'mk({rexp(d - 1)}, {rexp(d - 1)})'
            if k == 2: return f'({cexp(d - 1)} {r.choice(["+", "-"])} {cexp(d - 1)})'
            if k == 3: return f'- {cexp(d - 1)}'
            if k == 4: return f'~{cexp(d - 1)}'
            if k == 5: return f'({cexp(d - 1)} {r.choice(["+", "-"])} {rexp(d - 1)})'
            if k == 6: return f'({rexp(d - 1)} {r.choice(["+", "-"])} {cexp(d - 1)})'
            if k == 7: return f'(cd){fexp(d - 1)}'
            if k == 8: return f'(cd){rexp(d - 1)}'
            if k == 9: return f'({rexp(d - 1)} ? {cexp(d - 1)} : {cexp(d - 1)})'
            if k == 10 and self.rare: return f'id({cexp(d - 1)})'
            if k == 11 and d == 3: return f'({r.choice(cdv)} {r.choice(["=", "+=", "-="] if self.rare else ["="])} {cexp(d - 1)})'
            if k == 12 and mul: return f'({cexp(d - 1)} * {cexp(d - 1)})'
            return f'({cexp(d - 1)} + {r.choice(cfv)})'

        for i in range(r.randint(6, 12)):
            k = r.randrange(5)
            if k <= 1:
                v = self.fresh('z')
                self.body.append(f'  {{ cd {v} = {cexp(3)}; pd(__real__ {v}); pd(__imag__ {v}); }}')
            elif k == 2:
                self.body.append(f'  pd({rexp(3)});')
            elif k == 3:
                v = self.fresh('w')
                self.body.append(f'  {{ cf {v} = {fexp(3)}; pd(__real__ {v}); pd(__imag__ {v}); }}')
            else:
                self.body.append(f'  if ({cexp(2)}) pi(1); else pi(0);')
        for v in cdv + cfv:
            self.body.append(f'  pd(__real__ {v}); pd(__imag__ {v});')

    # ---------- GNU vectors ----------
    def f_vector(self):
        r = self.r
        lanes = ['signed char', 'unsigned char', 'short', 'unsigned short', 'int', 'unsigned', 'long', 'unsigned long']
        ty = {}
        for size in r.sample([8, 16, 32], 2):
            for lt in r.sample(lanes, 2):
                if T[lt][0] // 8 > size:
                    continue
                name = f'v{size // (T[lt][0] // 8)}_{lt.replace(" ", "_")}'
                if name in ty:
                    continue
                ty[name] = (lt, size // (T[lt][0] // 8))
                self.decls.append(f'typedef {lt} {name} __attribute__((vector_size({size})));')
        fl = self.p(0.3)
        if fl:
            ty['v2df'] = ('double', 2)
            self.decls.append('typedef double v2df __attribute__((vector_size(16)));')
        vars_ = {t: [] for t in ty}
        for t, (lt, n) in ty.items():
            for i in range(2):
                v = self.fresh('gv')
                if lt == 'double':
                    init = ', '.join(r.choice(['1.5', '-2.25', '0.0', '3.0', '1e3']) for _ in range(n))
                    bd = None
                else:
                    cs = [self.iconst(lt) for _ in range(n)]
                    init = ', '.join(c[0] for c in cs)
                    bd = max(c[2] for c in cs) if T[lt][1] else None
                self.decls.append(f'static {t} {v} = {{{init}}};')
                vars_[t].append((v, bd))
            self.decls.append(f'static {t} vf_{t}({t} a, {t} b) {{ calls++; return a {"^" if T.get(lt, (0, False))[1] else r.choice(["+", "-", "^" if lt != "double" else "*"])} b; }}')
        self.decls.append('struct VS { int k; ' + ' '.join(f'{t} m_{t};' for t in ty) + ' };\nstatic struct VS vs;')
        for t in ty:
            self.body.append(f'  vs.m_{t} = {vars_[t][0][0]};')
            vars_[t].append((f'vs.m_{t}', vars_[t][0][1]))

        def vexp(t, d):
            lt, n = ty[t]
            fl_ = lt == 'double'
            s = not fl_ and T[lt][1]
            L = None if fl_ or not s else (1 << T[lt][0] - 1) - 1
            k = r.randrange(11)
            if d <= 0 or k == 0:
                return r.choice(vars_[t])
            if k == 1:
                cs = [r.choice(['1.0', '-0.5', '2.0']) if fl_ else self.iconst(lt)[0] for _ in range(r.randint(1, n))]
                return f'(({t}){{{", ".join(cs)}}})', (None if not s else L + 1)
            x = vexp(t, d - 1)
            if k == 2 and not (s and x[1] > L):
                return f'(- {x[0]})', x[1]
            if k in (2, 3) and not fl_:
                return f'(~{x[0]})', (min(x[1] + 1, L + 1) if s else None)
            if k == 4 and not fl_:
                y = vexp(t, d - 1)
                if s and x[1] > L:
                    return f'({x[0]} & ({y[0]} | 1))', L + 1
                return f'({x[0]} {r.choice(["/", "%"])} ({y[0]} | 1))', x[1]
            if k == 5 and not fl_:
                y = vexp(t, d - 1)
                op = r.choice(['&', '|', '^'])
                return f'({x[0]} {op} {y[0]})', (1 << max(x[1], y[1]).bit_length() if s else None)
            if k == 6 and not fl_:
                sh = r.randrange(T[lt][0])
                cnt = str(sh) if self.scalar_shift else f'(({t}){{{", ".join([str(sh)] * n)}}})'
                if s:
                    return f'({x[0]} >> {cnt})', x[1]
                return f'({x[0]} {r.choice(["<<", ">>"])} {cnt})', None
            if k == 7:
                c = r.choice(['3', '1', '-2']) if not fl_ else '0.5'
                op = r.choice(['+', '-', '*'])
                if s and x[1] * 3 + 3 > L:
                    op = '&'
                return (f'({x[0]} {op} {c})' if self.p(0.5) else f'({c} {op} {x[0]})'), (x[1] * 3 + 3 if s else None)
            if k == 8:
                return f'vf_{t}({x[0]}, {vexp(t, d - 1)[0]})', (None if not s else L + 1)
            if k == 9 and not fl_:
                return f'(({t})({x[0]} {r.choice(["<", "==", ">=", "!="])} {vexp(t, d - 1)[0]}))', (1 if s else None)
            y = vexp(t, d - 1)
            op = r.choice(['+', '-', '*'] + (['/'] if fl_ else []))
            if s:
                nb = x[1] * y[1] if op == '*' else x[1] + y[1]
                if nb > L:
                    op = '^'
                    nb = 1 << max(x[1], y[1]).bit_length()
                return f'({x[0]} {op} {y[0]})', nb
            return f'({x[0]} {op} {y[0]})', None

        def show(t, v):
            lt, n = ty[t]
            f = 'pd' if lt == 'double' else ('pi' if T[lt][1] else 'pu')
            self.body.append('  ' + ' '.join(f'{f}({v}[{i}]);' for i in range(n)))

        for i in range(r.randint(6, 12)):
            t = r.choice(list(ty))
            lt, n = ty[t]
            k = r.randrange(5)
            e, bd = vexp(t, 3)
            if k <= 2:
                v = self.fresh('lv')
                self.body.append(f'  {{ {t} {v} = {e};')
                show(t, v)
                self.body.append('  }')
            elif k == 3 and lt != 'double':
                v, vb = vars_[t][0]
                ix = r.randrange(n)
                op = '^=' if vb is not None and vb + 12 > (1 << T[lt][0] - 1) - 1 else '+='
                self.body.append(f'  {v}[{ix}] = ({lt}){r.randint(-9, 9)}; {v}[{(ix + 1) % n}] {op} ({lt})3;')
                vars_[t][0] = (v, None if vb is None else max(vb, 9) + 3)
                show(t, v)
            else:
                v, vb = vars_[t][1]
                op = r.choice(['+=', '-=', '&=', '|=']) if lt != 'double' else r.choice(['+=', '*='])
                if vb is not None and bd is not None and op in ('+=', '-=') and vb + bd > (1 << T[lt][0] - 1) - 1:
                    op = '&='
                self.body.append(f'  {v} {op} {e};')
                nb = None if vb is None or bd is None else (vb + bd if op in ('+=', '-=') else 1 << max(vb, bd).bit_length())
                vars_[t][1] = (v, nb)
                show(t, v)
        for t in ty:
            for v, _ in vars_[t]:
                show(t, v)

    # ---------- records: packed and bit-fields ----------
    def record(self, packed, bitfields):
        r = self.r
        mem = []
        for i in range(r.randint(3, 7)):
            if bitfields and self.p(0.6):
                bt = r.choice(['int', 'unsigned', 'long', 'unsigned long', 'unsigned long long', 'long long',
                               'unsigned char', 'short', 'unsigned short', 'signed char', '_Bool'])
                bits = 1 if bt == '_Bool' else T[bt][0]
                w = r.randint(1, bits) if not self.p(0.3) else r.choice([bits, max(1, bits - 1), 33 if bits == 64 else 1])
                if self.p(0.1):
                    mem.append((None, bt, 0 if self.p(0.5) else r.randint(1, min(bits, 7)), False))
                vol = self.p(0.1)
                mem.append((f'b{i}', bt, w, vol))
            else:
                mt = r.choice([n for n, _, _ in INTS])
                mem.append((f'm{i}', mt, None, self.p(0.05)))
        name = self.fresh('R')
        attr = ' __attribute__((packed))' if packed and not self.p(0.2) else ''
        lines = []
        for m, t, w, vol in mem:
            q = 'volatile ' if vol else ''
            ma = ' __attribute__((packed))' if packed and not attr and m and w is None else ''
            if m is None:
                lines.append(f'{t} : {w};')
            elif w is None:
                lines.append(f'{q}{t} {m}{ma};')
            else:
                lines.append(f'{q}{t} {m} : {w};')
        self.decls.append(f'struct{attr} {name} {{ ' + ' '.join(lines) + ' };')
        return name, [(m, t, w) for m, t, w, _ in mem if m]

    def fieldinfo(self, t, w):
        """(the promoted arithmetic type of the member's value, bound) for leaves."""
        if t == '_Bool':
            return 'int', 1
        b, s = T[t]
        if w is None:
            return t, self.lim(t)
        return t, ((1 << (w - 1)) - 1 if s else (1 << w) - 1)

    def f_records(self, packed, bitfields):
        r = self.r
        recs = [self.record(packed, bitfields) for _ in range(r.randint(1, 2))]
        objs = []
        for name, mems in recs:
            g = self.fresh('gr')
            inits = []
            for m, t, w in mems[: r.randint(0, len(mems))]:
                if t == '_Bool':
                    inits.append(f'.{m} = {r.randint(0, 1)}')
                else:
                    tb, bd = self.fieldinfo(t, w)
                    v = r.randint(0, min(bd, 1000)) if self.p(0.7) else bd
                    if T[t][1] and self.p(0.3):
                        v = -min(v, bd)
                    inits.append(f'.{m} = {v}')
            self.decls.append(f'static struct {name} {g} = {{ {", ".join(inits)} }};')
            self.decls.append(f'static struct {name} cp_{name}(struct {name} x) {{ calls++; return x; }}')
            arr = self.fresh('ga')
            self.decls.append(f'static struct {name} {arr}[3];')
            objs.append((name, mems, [g, f'{arr}[1]', f'(*p_{arr})']))
            self.body.append(f'  struct {name} *p_{arr} = &{arr}[2];')
            self.body.append(f'  pu(sizeof(struct {name})); pu(_Alignof(struct {name}));')
            for m, t, w in mems:
                if all(w_ is None for _, _, w_ in mems):
                    self.body.append(f'  pi((char *)&{g}.{m} - (char *)&{g});')

        def leaves(o):
            name, mems, objs_ = o
            out = []
            for ob in objs_:
                for m, t, w in mems:
                    tb, bd = self.fieldinfo(t, w)
                    out.append((f'{ob}.{m}', tb if t != '_Bool' else 'int', bd))
            return out

        for i in range(r.randint(8, 16)):
            o = r.choice(objs)
            name, mems, obs = o
            k = r.randrange(8)
            ob = r.choice(obs)
            m, t, w = r.choice(mems)
            lv = f'{ob}.{m}'
            if k <= 3:
                at = 'int' if t == '_Bool' else t
                e = self.iexpr(leaves(o), at, 2)[0]
                op = r.choice(['=', '=', '+=', '-=', '|=', '^=', '&=']) if t != '_Bool' else '='
                if op in ('+=', '-=') and T[at][1]:
                    op = '^='
                self.body.append(f'  {lv} {op} {e};')
            elif k == 4:
                if not T.get(t, (1, True))[1] and t != '_Bool':
                    self.body.append(f'  {lv}{r.choice(["++", "--"])}; ++{lv};')
                else:
                    self.body.append(f'  {lv} = !{lv};' if t == '_Bool' else f'  {lv} = ({t})({lv} & 3);')
            elif k == 5:
                o2 = r.choice(obs)
                self.body.append(f'  {o2} = {r.choice(["cp_" + name + "(" + ob + ")", ob])};')
            elif k == 6:
                # bare arithmetic on members, no casts: the promotions and gcc's wide bit-field types decide
                m2, t2, w2 = r.choice(mems)
                if not T.get(t, (1, True))[1] and not T.get(t2, (1, True))[1] and t != '_Bool' and t2 != '_Bool':
                    op = r.choice(['+', '-', '*', '<<', '>>', '&', '|', '^'])
                    rhs = f'{ob}.{m2}' if op not in ('<<', '>>') else str(r.randrange(8))
                    self.body.append(f'  pu((unsigned long long)({lv} {op} {rhs})); pu((unsigned long long)({lv} {op} {rhs} > 5));')
                else:
                    self.body.append(f'  pi((long)({lv} {r.choice(["<", "==", ">"])} 0));')
            else:
                tb, bd = self.fieldinfo(t, w)
                self.body.append(f'  pi((long){lv});' if t == '_Bool' or T[t][1] else f'  pu((unsigned long){lv});')
        for name, mems, obs in objs:
            for ob in obs:
                for m, t, w in mems:
                    self.body.append(f'  pi((long){ob}.{m});' if t == '_Bool' or T[t][1] else f'  pu((unsigned long){ob}.{m});')

    def f_packed(self):
        self.f_records(True, self.rare)

    def f_bitfield(self):
        self.f_records(False, True)

    # ---------- GNU expression extensions ----------
    def f_gnu(self):
        r = self.r
        self.decls.append('static int __attribute__((noinline)) h1(int x) { calls++; return x * 3 + 1; }')
        self.decls.append('static inline __attribute__((always_inline)) long h2(long x) { calls++; return x - 7; }')
        self.decls.append('static int __attribute__((const)) h3(int x) { return x ^ 0x55; }')
        self.decls.append('static unsigned __attribute__((pure, leaf)) h4(unsigned x) { return x >> 1; }')
        gv = []
        for t in ['int', 'unsigned', 'long', 'unsigned long', 'short', 'unsigned char']:
            v = self.fresh('g')
            c = self.iconst(t)
            self.decls.append(f'static {t} {v} = {c[0]};')
            gv.append((v, t, c[2] if T[t][1] else self.lim(t)))
        leaves = list(gv)

        def gexp(t, d):
            k = r.randrange(12)
            if d <= 0 or k < 3:
                return self.iexpr(leaves, t, 1)
            x = gexp(t, d - 1)
            s = T[t][1]
            if k == 3 and d == 3: return f'({{ {t} q_ = {x[0]}; q_; }})', t, x[2]
            if k == 4: return f'({x[0]} ?: {gexp(t, d - 1)[0]})', t, max(x[2], self.lim(t) if not s else x[2] * 2 + 1)
            if k == 5: return f'(({t})__builtin_expect({x[0]}, 1))', t, x[2]
            if k == 6 and d == 3: return f'({{ __typeof__({x[0]}) q_ = {x[0]}; ({t})(q_ + 0); }})', t, x[2]
            if k == 7:
                o = self.fresh('o')
                self.body.append(f'  {t} {o}; int {o}f = __builtin_{r.choice(["add", "sub", "mul"])}_overflow({x[0]}, {gexp(t, d - 1)[0]}, &{o}); pi({o}f);')
                return o, t, self.lim(t)
            if k == 8: return f'(({t})h1((int)({x[0]} & 0xffff)))', t, 0x30000
            if k == 9: return f'(({t})h2((long)({x[0]} & 0xffff)))', t, 0x10007
            if k == 10 and self.rare:
                fn = r.choice(['__builtin_popcount', '__builtin_parity', '__builtin_ffs'])
                return f'(({t}){fn}((unsigned)({x[0]})))', t, 33
            return f'(({t})__builtin_choose_expr(1, h3((int)({x[0]} & 0xff)), 0))', t, 0xff

        for i in range(r.randint(8, 14)):
            t = r.choice([g[1] for g in gv])
            k = r.randrange(5)
            e = gexp(t, 3)
            if k <= 2:
                v = self.fresh('r')
                self.body.append(f'  {{ {t} {v} = {e[0]}; ' + (f'pi((long){v}); }}' if T[t][1] else f'pu((unsigned long){v}); }}'))
            elif k == 3 and self.rare:
                v = self.fresh('sw')
                self.body.append(f'  {{ int {v} = (int)(({e[0]}) & 15); switch ({v}) {{ case 0 ... 3: pi(10); break; '
                                 f'case 4 ... 9: pi(20); /* fallthrough */ case 10: pi({v}); break; default: pi(30); }} }}')
            else:
                v = self.fresh('ar')
                n = r.randint(3, 6)
                y = self.fresh('y')
                self.body.append(f'  {{ int {y} = (int)(({e[0]}) & 0xff); int {v}[{n}] = {{ [0 ... {n - 2}] = {y} + 1, [{n - 1}] = 9 }}; '
                                 f'pi({v}[0] + {v}[{n - 1}]); }}')
        for v, t, _ in gv:
            self.pr(v, t)

    # =============== idea#881 audit families (one per construct family of the override keeps) ===============
    # builtin | widebf | cplx | pack | stmtexpr | vec. The five families above are unchanged, so their seeds reproduce.

    def fvals(self):
        return ['0.0', '-0.0', '1.5', '-2.25', '3.0', '1e300', '-1e-310', '0.1', '65536.0', '__builtin_inf()',
                '(-__builtin_inf())', '__builtin_nan("")', '__builtin_huge_val()', '(1e308 * 10.0)', '7.0', '-1.0']

    # ---------- semantic and library builtins ----------
    def f_builtin(self):
        r = self.r
        self.decls.append('extern void free(void *);')
        self.decls.append('static double dv(double x) { calls++; return x; }\nstatic float fv(float x) { calls++; return x; }\n'
                          'static long lv(long x) { calls++; return x; }\nstatic const char *sp(const char *s) { calls++; return s; }')
        self.decls.append('static const char s_abc[] = "abc", s_abd[] = "abd", s_e[] = "", s_ab[] = "ab", s_zz[] = "zzzz", '
                          's_a0b[] = "a\\0b";')
        fv_ = self.fvals()
        gd, gf = [], []
        for i in range(3):
            # __builtin_nan is not a constant expression for the head (a known reject): kept out of initialisers
            sv = [v for v in fv_ if 'nan' not in v]
            self.decls.append(f'static double gd{i} = {r.choice(sv)}; static float gf{i} = {r.choice(sv)};')
            gd.append(f'gd{i}'); gf.append(f'gf{i}')
        gi = []
        for t in r.sample([n for n, _, _ in INTS], 5):
            v = self.fresh('gi')
            b, s = T[t]
            c = r.choice([0, 1, -1, 2, 100, -100, self.lim(t), -self.lim(t) - 1 if s else self.lim(t) - 1,
                          (self.lim(t) >> 1) + 1, -(self.lim(t) >> 1) - 1 if s else 3, r.randint(-1000, 1000)])
            if not s:
                c %= 1 << b
            self.decls.append(f'static {t} {v} = {self.lit(c, t)};')
            gi.append((v, t))

        def dexp():
            k = r.randrange(6)
            if k == 0: return r.choice(fv_)
            if k == 1: return f'dv({r.choice(fv_)})'
            if k == 2: return r.choice(gf)
            if k == 3: return f'({r.choice(gd)} {r.choice(["+", "-", "*"])} {r.choice(fv_)})'
            if k == 4: return f'(double){r.choice(gi)[0]}'
            return r.choice(gd)

        def fexp():
            return r.choice([r.choice(gf), f'fv({r.choice(["2.5", "-0.0", "1e30", "0.1"])}f)',
                             f'(float){dexp()}', '__builtin_inff()', '__builtin_nanf("")', '__builtin_huge_valf()',
                             f'{r.choice(["1.0f", "-0.0f", "3.5f", "1e30f"])}'])

        def iexp():
            v, t = r.choice(gi)
            return r.choice([v, f'({t})lv((long){v})', self.lit(r.randint(-50, 50), 'int')]), t

        ints = [n for n, _, _ in INTS]
        for i in range(r.randint(10, 18)):
            k = r.randrange(11)
            if k == 0:
                fn = r.choice(['isgreater', 'isgreaterequal', 'isless', 'islessequal', 'islessgreater', 'isunordered'])
                a = r.choice([dexp, fexp])(); b = r.choice([dexp, fexp, lambda: iexp()[0]])()
                self.body.append(f'  pi(__builtin_{fn}({a}, {b}));')
            elif k == 1:
                fn = r.choice(['isnan', 'isinf', 'isfinite', 'signbit'] + (['isnormal', 'isinf_sign', 'signbitf', 'fpclassify']
                                                                            if self.rare else []))
                a = r.choice([dexp, fexp])()
                if fn == 'fpclassify':
                    self.body.append(f'  pi(__builtin_fpclassify(0, 1, 2, 3, 4, {a}));')
                else:
                    self.body.append(f'  pi(__builtin_{fn}({a}) != 0); pi(__builtin_{fn}({a}));')
            elif k == 2:
                if self.p(0.5):
                    self.body.append(f'  pd(__builtin_copysign({dexp()}, {dexp()}));')
                else:
                    self.body.append(f'  pd((double)__builtin_copysignf({fexp()}, {fexp()}));')
            elif k == 3:
                self.body.append(r.choice([f'  pd(__builtin_fabs({dexp()}));', f'  pd(__builtin_fabsf({fexp()}));',
                                           '  pd(__builtin_nan("")); pd((double)__builtin_nanf(""));',
                                           '  pd(__builtin_inf()); pd((double)__builtin_inff()); pd(-__builtin_huge_val());',
                                           f'  pi(__builtin_abs((int)({iexp()[0]} & 0xffff)));']))
            elif k in (4, 5, 6):
                op = r.choice(['add', 'sub', 'mul'])
                rt = r.choice([t for t in ints])
                o = self.fresh('o')
                if self.p(0.25):
                    sfx = r.choice(['', 'l', 'll'])
                    sg = r.choice(['s', 'u'])
                    at = {('s', ''): 'int', ('s', 'l'): 'long', ('s', 'll'): 'long long', ('u', ''): 'unsigned',
                          ('u', 'l'): 'unsigned long', ('u', 'll'): 'unsigned long long'}[(sg, sfx)]
                    a, b = f'({at}){iexp()[0]}', f'({at}){iexp()[0]}'
                    self.body.append(f'  {{ {at} {o}; pi(__builtin_{sg}{op}{sfx}_overflow({a}, {b}, &{o})); '
                                     f'{"pi" if T[at][1] else "pu"}({o}); }}')
                else:
                    a, b = iexp()[0], iexp()[0]
                    dst = r.choice(['plain', 'arr', 'struct'])
                    if dst == 'plain':
                        self.body.append(f'  {{ {rt} {o} = 5; int {o}f = __builtin_{op}_overflow({a}, {b}, &{o}); pi({o}f); '
                                         f'{"pi" if T[rt][1] else "pu"}({o}); }}')
                    elif dst == 'arr':
                        self.body.append(f'  {{ {rt} {o}[3] = {{1, 2, 3}}; pi(__builtin_{op}_overflow({a}, {b}, {o} + 1)); '
                                         f'{"pi" if T[rt][1] else "pu"}({o}[0]); {"pi" if T[rt][1] else "pu"}({o}[1]); }}')
                    else:
                        self.body.append(f'  {{ struct {{ char c; {rt} m; }} {o} = {{ 7, 9 }}; '
                                         f'pi(__builtin_{op}_overflow({a}, {b}, &{o}.m)); pi({o}.c); '
                                         f'{"pi" if T[rt][1] else "pu"}({o}.m); }}')
            elif k == 7:
                e, t = iexp()
                self.body.append(r.choice([f'  pi((long)__builtin_expect({e}, 1));',
                                           f'  pi((long)__builtin_expect_with_probability((long){e}, 0, 0.25));',
                                           f'  pi(__builtin_constant_p({r.choice(["3", "3 + 4", "gd0", e, "(int)2.5", "sizeof(int)", "-1.5f", "&gd0", "s_ab", "sizeof gd0", "(float)-1e300", "__builtin_inf()", "gd1", "(char)gd2", "lv(1)"])}));',
                                           f'  pi(__builtin_classify_type({r.choice([e, "gd0", "gf0", "&gd0", "(char)1", '"ab"'])}));',
                                           f'  pi((long)__builtin_choose_expr({r.randint(0, 1)}, {e}, 7));'] +
                                          ([f'  pi(__builtin_types_compatible_p({r.choice(ints)}, {r.choice(ints)}));'] if self.rare else [])))
            elif k == 8:
                # s1 is a named array: subtracting pointers into two equal literals depends on literal merging
                s1 = r.choice(['s_abc', 's_abd', 's_e', 's_ab', 's_zz', 's_a0b'])
                s2 = r.choice(['"abc"', '"abd"', '""', '"ab"', '"b"'])
                b = self.fresh('bf')
                self.body.append(r.choice([
                    f'  pu(__builtin_strlen(sp({s1})));',
                    f'  pi(__builtin_strcmp(sp({s1}), {s2}) > 0); pi(__builtin_strcmp({s1}, sp({s2})) < 0);',
                    f'  pi(__builtin_strncmp({s1}, {s2}, {r.randint(0, 4)}) == 0);',
                    f'  pi(__builtin_memcmp({s1}, {s2}, {r.randint(0, 1)}) > 0);',
                    f'  {{ const char *{b} = __builtin_strchr(sp({s1}), \'b\'); pi({b} ? {b} - {s1} : -1); }}',
                    f'  {{ char {b}[16]; __builtin_memset({b}, {r.randint(0, 255)}, sizeof {b}); __builtin_strcpy({b} + {r.randint(0, 3)}, {s2}); '
                    f'pu(__builtin_strlen({b})); pi({b}[0]); pi({b}[5]); }}',
                    f'  {{ char {b}[16] = "xy"; __builtin_strcat({b}, sp({s1})); __builtin_strncat({b}, {s2}, 1); printf("%s\\n", {b}); }}',
                    f'  {{ char {b}[32]; pi(__builtin_snprintf({b}, {r.randint(1, 10)}, "%d-%s", (int)lv(42), {s1})); printf("%s\\n", {b}); }}',
                    f'  {{ char {b}[32]; pi(__builtin_sprintf({b}, "%ld|%lu", (long){iexp()[0]}, 7UL)); printf("%s\\n", {b}); }}',
                    f'  {{ int {b}[6] = {{1, 2, 3, 4, 5, 6}}; __builtin_memmove({b} + 1, {b}, 4 * sizeof(int)); '
                    f'for (int k_ = 0; k_ < 6; k_++) pi({b}[k_]); }}',
                    f'  {{ long {b}[3] = {{5, 6, 7}}, d_[3]; __builtin_memcpy(d_, {b}, sizeof d_); pi(d_[2] + d_[0]); }}',
                    f'  {{ const char *{b} = __builtin_strstr({s1}, {s2}); pi({b} ? {b} - {s1} : -1); }}',
                    f'  {{ const char *{b} = __builtin_memchr({s1}, \'c\', 3); pi({b} != 0); }}',
                    f'  {{ int *{b} = __builtin_malloc(3 * sizeof(int)); {b}[0] = 1; {b}[2] = 3; {b} = __builtin_realloc({b}, 8 * sizeof(int)); '
                    f'pi({b}[0] + {b}[2]); __builtin_free({b}); }}',
                    f'  {{ long *{b} = __builtin_calloc(4, sizeof(long)); pi({b}[3]); free({b}); }}',
                ]))
            elif k == 9:
                self.body.append(r.choice([f'  {{ double a_[3] = {{1, 2, 3}}; __builtin_prefetch(&a_[(int)lv(1)]); pd(a_[1]); }}',
                                           f'  if (__builtin_expect(gd0 != gd0, 0)) pi(77); else pi(78);',
                                           f'  __builtin_printf("%d\\n", (int)lv(5)); __builtin_printf("%s|%d\\n", sp("q"), 3);'] +
                                          ([f'  __builtin_puts(sp("w")); __builtin_putchar(\'k\'); __builtin_putchar(10);'] if self.rare else [])))
            else:
                if self.rare:
                    fn = r.choice(['popcount', 'clz', 'ctz', 'ffs', 'parity', 'bswap32', 'popcountl'])
                    self.body.append(f'  pi(__builtin_{fn}((unsigned)({iexp()[0]}) | 1));')
                else:
                    self.body.append(f'  pi(__builtin_isless({dexp()}, {dexp()}) + __builtin_isnan({fexp()}));')
        for v in gd + gf:
            self.body.append(f'  pd({v});')
        for v, t in gi:
            self.pr(v, t)

    def lit(self, v, t):
        b, s = T[t]
        suf = {'long': 'L', 'unsigned long': 'UL', 'long long': 'LL', 'unsigned long long': 'ULL', 'unsigned': 'U'}.get(t, '')
        if s and v == -(1 << (b - 1)):
            return f'(({t})({v + 1}{suf} - 1))'
        return f'({t}){v}{suf}' if v >= 0 else f'({t})({v}{suf})'

    # ---------- wide bit-fields (33..63 bits in a 64-bit type) ----------
    def f_widebf(self):
        r = self.r
        mems = []
        lines = []
        for i in range(r.randint(3, 6)):
            k = r.randrange(10)
            if k < 7:
                t = r.choice(['unsigned long', 'long', 'unsigned long long', 'long long'])
                w = r.choice([33, 34, 40, 47, 48, 52, 63, r.randint(33, 63)])
                mems.append((f'w{i}', t, w))
                lines.append(f'{t} w{i} : {w};')
            elif k < 9:
                t = r.choice(['unsigned', 'int', 'unsigned char', 'unsigned long', 'long'])
                w = r.randint(1, T[t][0])
                mems.append((f'n{i}', t, w))
                lines.append(f'{t} n{i} : {w};')
            else:
                t = r.choice(['int', 'unsigned long', 'signed char'])
                mems.append((f'm{i}', t, None))
                lines.append(f'{t} m{i};')
        if not any(m[0].startswith('w') for m in mems):
            mems.append(('wz', 'unsigned long', 40)); lines.append('unsigned long wz : 40;')
        self.decls.append('struct W { ' + ' '.join(lines) + ' };')
        self.decls.append('static struct W gw, ga[2]; static struct W cpw(struct W x) { calls++; return x; }')
        self.decls.append('static unsigned long ku(unsigned long x) { calls++; return x; }')
        objs = ['gw', 'ga[1]', 'lw', '(*pw)']
        self.body.append('  struct W lw = { 0 }; struct W *pw = &ga[0];')
        wide = [m for m in mems if m[2] is not None and m[2] > 32]
        allbf = [m for m in mems]
        consts = ['0', '1', '5', '0xffffffffUL', '0x100000000UL', '0xffffffffffffffffUL', '0x123456789abcUL', '0x8000000000UL',
                  '(-1L)', '(-12345L)', '0x7fffffffffffffffL', '0x1ffffffffUL', '3000000000L']

        def mask(m):
            # an operand of signed arithmetic, bounded so that nothing overflows (any width >= 33)
            return f'({m} & 0xfffff)' if T[self.mt(m)][1] else m

        def operand():
            ob = r.choice(objs)
            nm, t, w = r.choice(wide if self.p(0.8) else allbf)
            return f'{ob}.{nm}', t, w

        for i in range(r.randint(10, 20)):
            lv_, t, w = operand()
            s = T[t][1]
            P = 'pi' if s else 'pu'
            k = r.randrange(12)
            if k <= 1:
                self.body.append(f'  {lv_} = {r.choice(consts)}; {P}({lv_});')
            elif k == 2:
                l2, t2, w2 = operand()
                self.body.append(f'  {lv_} = {l2}; {P}({lv_});')
            elif k in (3, 4):
                ops = ['+=', '-=', '*=', '&=', '|=', '^='] if not s else ['&=', '|=', '^=', '+=', '-=', '*=']
                if self.rare:
                    ops += ['>>=', '<<=', '/=', '%='] if not s else ['>>=', '/=']
                op = r.choice(ops)
                rhs = r.choice(['3', '1', '0x10001', '0xffffffffffUL', '(unsigned char)200', 'ku(7)', '(int)-3', '2U'])
                if op in ('<<=', '>>='):
                    rhs = str(r.randrange(32))
                if op in ('/=', '%='):
                    rhs = f'({rhs} | 1)'
                if s and op in ('+=', '-=', '*='):
                    rhs = r.choice(['3', '100', '(short)-7', '2'])
                    self.body.append(f'  {lv_} &= 0xffff; {lv_} {op} {rhs}; {P}({lv_});')
                else:
                    if s and op in ('/=',):
                        rhs = r.choice(['3', '7', '-5'])
                    self.body.append(f'  {lv_} {op} {rhs}; {P}({lv_});')
            elif k == 5:
                if s:
                    self.body.append(f'  {lv_} &= 0xffffff; {P}({lv_}++); {P}(--{lv_}); {P}(++{lv_}); {P}({lv_});')
                else:
                    self.body.append(f'  {P}({lv_}++); {P}({lv_}--); {P}(--{lv_}); {P}(++{lv_}); {P}({lv_});')
            elif k in (6, 7):
                # bare arithmetic: gcc computes in the field's own width
                l2, t2, w2 = operand()
                if (s or T[t2][1]) and not self.rare:
                    self.body.append(f'  pi({lv_} < {l2}); pi({lv_} == {l2});')
                elif s or T[t2][1]:
                    a, b = mask(lv_) if s else lv_, mask(l2) if T[t2][1] else l2
                    op = r.choice(['+', '-', '&', '|', '^', '<', '==', '>='])
                    self.body.append(f'  pi((long)({a} {op} {b})); pu((unsigned long)({a} {op} {b}));')
                else:
                    op = r.choice(['+', '-', '*', '&', '|', '^', '/', '%'])
                    b = f'({l2} | 1)' if op in ('/', '%') else l2
                    self.body.append(f'  pu({lv_} {op} {b}); pu((unsigned long long)({lv_} {op} {b})); pi({lv_} {op} {b} > 5);')
            elif k == 8:
                if s and not self.rare:
                    self.body.append(f'  pi({lv_} != 0); pi(!{lv_});')
                elif s:
                    e = r.choice([f'(~{lv_})', f'(-{mask(lv_)})', f'({lv_} >> {r.randrange(32)})', f'({mask(lv_)} * 3)',
                                  f'({lv_} ? 1 : 2)', f'(!{lv_})'])
                    self.body.append(f'  pi((long){e}); pu((unsigned long){e});')
                else:
                    e = r.choice([f'(~{lv_})', f'(-{lv_})', f'({lv_} << {r.randrange(32)})', f'({lv_} >> {r.randrange(32)})',
                                  f'({lv_} + 1)', f'({lv_} - 1)', f'({lv_} * {lv_})', f'({lv_} + 1UL)', f'({lv_} + 1U)',
                                  f'({lv_} + (unsigned long long)1)', f'({lv_} + ku(1))', f'({lv_} == 0 ? {lv_} : 7)'])
                    self.body.append(f'  pu({e}); pu((unsigned long)({e} >> 31)); pi({e} == 0);' + (f' pu(sizeof({e}));' if self.rare else ''))
            elif k == 9:
                o2 = r.choice(objs)
                ob = lv_.rsplit('.', 1)[0]
                self.body.append(f'  {o2} = {r.choice(["cpw(" + ob + ")", ob])};')
            elif k == 10:
                nm2, t2, w2 = r.choice(wide)
                l2 = f'{r.choice(objs)}.{nm2}'
                self.body.append(f'  {{ unsigned long u_ = {lv_}; long s_ = {lv_}; double d_ = {lv_}; pu(u_); pi(s_); pd(d_); '
                                 f'{l2} = (double){r.choice(["1e9", "12345.75", "3.0", "2147483647.5"])}; {"pi" if T[t2][1] else "pu"}({l2}); }}')
            else:
                c = r.choice(['1', '0x1ffffffffff', '-1', '7']) if not s else r.choice(['1', '-1', '7'])
                self.body.append(f'  pi({lv_} == {c}); pi({lv_} < {c}); pi({lv_} != 0 && {lv_} > {c});')
        for ob in objs:
            for nm, t, w in mems:
                self.body.append(f'  {"pi" if T[t][1] else "pu"}({ob}.{nm});')

    def mt(self, m):
        # the declared type of a member text `obj.name` in f_widebf: looked up by name in the struct line
        nm = m.rsplit('.', 1)[1]
        for d in self.decls:
            if d.startswith('struct W {'):
                for part in d[len('struct W {'):].split(';'):
                    ws = part.split(':')[0].split()
                    if ws and ws[-1] == nm:
                        return ' '.join(ws[:-1])
        raise KeyError(m)

    # ---------- _Complex arithmetic and conversions ----------
    def f_cplx(self):
        r = self.r
        self.decls.append('typedef _Complex double cd;\ntypedef _Complex float cf;')
        self.decls.append('static cd mk(double a, double b) { cd z; calls++; __real__ z = a; __imag__ z = b; return z; }\n'
                          'static cf mkf(float a, float b) { cf z; calls++; __real__ z = a; __imag__ z = b; return z; }\n'
                          'static cd idd(cd z) { calls++; return z; }\nstatic cf idf(cf z) { calls++; return z; }\n'
                          'static double dv(double x) { calls++; return x; }\nstatic cd *pz(cd *p) { calls++; return p; }\n'
                          'static double rre(cd z) { return __real__ z - __imag__ z; }')
        self.decls.append('struct CS { char tag; cd z; cf w; double d; }; static struct CS gs[2]; static cd ga[3]; static cf gb[2];')
        vals = ['0.0', '-0.0', '1.0', '-2.5', '3.25', '1e10', '0.5', '-7.0', '65536.5', '1e-3', '100.0', '-1.0']
        dvar = ['gd0', 'gd1']
        ivar = [('gi0', 'int'), ('gi1', 'long'), ('gi2', 'unsigned'), ('gi3', 'short')]
        self.decls.append(f'static double gd0 = {r.choice(vals)}, gd1 = {r.choice(vals)}; static float gf0 = {r.choice(vals)}f;')
        self.decls.append(f'static int gi0 = {r.randint(-100, 100)}; static long gi1 = {r.randint(-10**6, 10**6)}L; '
                          f'static unsigned gi2 = {r.randint(0, 1000)}U; static short gi3 = {r.randint(-300, 300)};')
        cdv = ['bz0', 'bz1', 'ga[0]', 'ga[2]', 'gs[0].z', 'gs[1].z', '(*pz(&ga[1]))']
        cfv = ['bw0', 'bw1', 'gb[0]', 'gs[1].w']
        self.body.append(f'  cd bz0 = mk({r.choice(vals)}, {r.choice(vals)}), bz1 = {r.choice(vals)}; cf bw0 = mkf({r.choice(vals)}f, '
                         f'{r.choice(vals)}f), bw1 = {r.choice(vals)}f;')
        self.body.append(f'  ga[0] = mk({r.choice(vals)}, {r.choice(vals)}); ga[1] = bz0; ga[2] = {r.choice(vals)} + {r.choice(vals)}i; '
                         f'gb[0] = {r.choice(vals)}f + {r.choice(vals)}if; gb[1] = bw0;')
        self.body.append(f'  gs[0].tag = 1; gs[0].z = bz1; gs[0].w = bw1; gs[1] = gs[0]; gs[1].z = {r.choice(vals)}i;')
        self.body.append(f'  {{ struct CS l_ = {{ 3, {r.choice(vals)} + {r.choice(vals)}i, {r.choice(vals)}f, {r.choice(vals)} }}; gs[1] = l_; }}')
        mul = self.p(0.15)

        def rexp(d):
            k = r.randrange(12)
            if d <= 0 or k == 0: return r.choice(vals + dvar + ['dv(1.5)', 'gf0'])
            if k == 1: return f'__real__ {cexp(d - 1)}'
            if k == 2: return f'__imag__ {cexp(d - 1)}'
            if k == 3: return f'(double){cexp(d - 1)}'
            if k == 4: return f'(double)({cexp(d - 1)} {r.choice(["==", "!="])} {r.choice([cexp, fexp, rexp])(d - 1)})'
            if k == 5: return f'(double)!{cexp(d - 1)}'
            if k == 6: return f'(double)(_Bool){r.choice([cexp, fexp])(d - 1)}'
            if k == 7: return f'__builtin_creal({cexp(d - 1)})'
            if k == 8: return f'(double)__builtin_cimagf({fexp(d - 1)})'
            if k == 9: return f'(double)({cexp(d - 1)} && {r.choice(["gd0", "0.0", "bz1"])})'
            if k == 10: return f'rre({r.choice([cexp, fexp, rexp])(d - 1)})'
            return f'(double)(float){fexp(d - 1)}'

        def iexp(d):
            v, t = r.choice(ivar)
            return r.choice([v, f'({t})({v} + 1)'])

        def fexp(d):
            k = r.randrange(10)
            if d <= 0 or k == 0: return r.choice(cfv)
            if k == 1: return f'({fexp(d - 1)} {r.choice(["+", "-"])} {fexp(d - 1)})'
            if k == 2: return f'(cf){cexp(d - 1)}'
            if k == 3: return f'(- {fexp(d - 1)})'
            if k == 4: return f'({fexp(d - 1)} {r.choice(["+", "-"])} {r.choice(vals)}f)'
            if k == 5: return f'({r.choice(vals)}f {r.choice(["+", "-"])} {fexp(d - 1)})'
            if k == 6: return f'idf({fexp(d - 1)})'
            if k == 7: return f'(cf){iexp(d)}'
            if k == 8: return f'__builtin_conjf({fexp(d - 1)})'
            return f'mkf((float){rexp(d - 1)}, {r.choice(vals)}f)'

        def cexp(d):
            k = r.randrange(20)
            if d <= 0 or k == 0: return r.choice(cdv)
            if k == 1: return f'mk({rexp(d - 1)}, {rexp(d - 1)})'
            if k == 2: return f'({cexp(d - 1)} {r.choice(["+", "-"])} {cexp(d - 1)})'
            if k == 3: return f'(- {cexp(d - 1)})'
            if k == 4: return f'(~{cexp(d - 1)})'
            if k == 5: return f'({cexp(d - 1)} {r.choice(["+", "-"])} {rexp(d - 1)})'
            if k == 6: return f'({rexp(d - 1)} {r.choice(["+", "-"])} {cexp(d - 1)})'
            if k == 7: return f'(cd){fexp(d - 1)}'
            if k == 8: return f'(cd){rexp(d - 1)}'
            if k == 9: return f'({rexp(d - 1)} ? {cexp(d - 1)} : {r.choice([cexp, fexp, rexp])(d - 1)})'
            if k == 10: return f'idd({r.choice([cexp, fexp, rexp])(d - 1)})'
            if k == 11: return f'({cexp(d - 1)} + {fexp(d - 1)})'
            if k == 12: return f'({fexp(d - 1)} - {cexp(d - 1)})'
            if k == 13: return f'({cexp(d - 1)} {r.choice(["+", "-"])} {iexp(d)})'
            if k == 14: return f'({iexp(d)} {r.choice(["+", "-"])} {cexp(d - 1)})'
            if k == 15: return f'({r.choice(vals)}i {r.choice(["+", "-"])} {cexp(d - 1)})'
            if k == 16: return f'__builtin_conj({cexp(d - 1)})'
            if k == 17 and mul: return f'({cexp(d - 1)} {r.choice(["*", "/"])} {r.choice([cexp, rexp])(d - 1)})'
            if k == 18: return f'(gd0, {cexp(d - 1)})'
            return f'(cd){iexp(d)}'

        for i in range(r.randint(8, 16)):
            k = r.randrange(9)
            if k <= 1:
                v = self.fresh('z')
                self.body.append(f'  {{ cd {v} = {cexp(3)}; pd(__real__ {v}); pd(__imag__ {v}); }}')
            elif k == 2:
                self.body.append(f'  pd({rexp(3)});')
            elif k == 3:
                v = self.fresh('w')
                self.body.append(f'  {{ cf {v} = {fexp(3)}; pd(__real__ {v}); pd(__imag__ {v}); }}')
            elif k == 4:
                # conversions out of complex values
                v = self.fresh('c')
                e = r.choice([cexp, fexp])(2)
                self.body.append(f'  {{ {r.choice(["cd", "cf"])} {v} = {e}; double d_ = {v}; float f_ = {v}; _Bool b_ = {v}; '
                                 f'pd(d_); pd(f_); pi(b_); if (__real__ {v} > -1e9 && __real__ {v} < 1e9) {{ long l_ = {v}; '
                                 f'int i_ = {v}; pi(l_); pi(i_); }} }}')
            elif k == 5:
                lhs = r.choice(cdv[:6] + cfv)
                op = r.choice(['='] + (['+=', '-='] if self.rare else []) + (['*=', '/='] if mul else []))
                self.body.append(f'  {lhs} {op} {r.choice([cexp, fexp, rexp])(2)}; pd(__real__ {lhs}); pd(__imag__ {lhs});')
            elif k == 6:
                lhs = r.choice(cdv[:6] + cfv)
                part = r.choice(['__real__', '__imag__'])
                op = r.choice(['=', '+=', '-=', '*='])
                self.body.append(f'  {part} {lhs} {op} {rexp(2)}; pd(__real__ {lhs}); pd(__imag__ {lhs}); '
                                 f'pd({r.choice(["++", "--"])}{part} {lhs});')
            elif k == 7:
                self.body.append(f'  if ({cexp(2)}) pi(1); else pi(0); pi(!{fexp(2)}); pi({cexp(1)} == {fexp(1)}); '
                                 f'pi({cexp(1)} != {rexp(1)});')
            else:
                self.body.append(f'  {{ cd *p_ = &{r.choice(["bz0", "ga[1]", "gs[0].z"])}; *p_ = {cexp(2)}; __imag__ *p_ = {rexp(1)}; '
                                 f'pd(__real__ p_[0]); pd(__imag__ *p_); }}')
        for v in cdv[:6] + cfv + ['gb[1]']:
            self.body.append(f'  pd(__real__ {v}); pd(__imag__ {v});')

    # ---------- packed records: offsets, copies, floating members, initializers ----------
    def f_pack(self):
        r = self.r
        self.decls.append('static double dv(double x) { calls++; return x; }\nstatic long kv(long x) { calls++; return x; }')
        recs = []  # (tag, members [(name, kind, type)]) kind: int | flt | arr | rec

        def mkrec(depth):
            name = self.fresh('P')
            packed = self.p(0.85)
            union = self.rare and self.p(0.3)
            mems = []
            lines = []
            for i in range(r.randint(2, 6)):
                k = r.randrange(10)
                if k in (5, 6) and not self.rare:
                    k = 0
                if k < 5:
                    t = r.choice([n for n, _, _ in INTS])
                    mems.append((f'i{i}', 'int', t))
                    ma = ' __attribute__((packed))' if not packed and self.p(0.3) else ''
                    lines.append(f'{t} i{i}{ma};')
                elif k < 7:
                    t = r.choice(['double', 'double', 'float'] if self.rare else ['double'])
                    mems.append((f'd{i}', 'flt', t))
                    lines.append(f'{t} d{i};')
                elif k < 8:
                    t = r.choice(['char', 'short', 'int', 'long'])
                    n = r.randint(1, 4)
                    mems.append((f'a{i}', 'arr', (t, n)))
                    lines.append(f'{t if t != "char" else "signed char"} a{i}[{n}];')
                elif k < 9 and depth < 1 and recs:
                    tag, sub = r.choice(recs)
                    mems.append((f's{i}', 'rec', (tag, sub)))
                    lines.append(f'struct {tag} s{i};')
                else:
                    t = r.choice(['char', 'unsigned char', 'signed char'])
                    mems.append((f'c{i}', 'int', 'signed char' if t == 'char' else t))
                    lines.append(f'{t} c{i};')
            if self.rare and self.p(0.3):
                lines.append('unsigned bf : 5;')
            kw = 'union' if union else 'struct'
            al = f' __attribute__((aligned({r.choice([2, 4, 8])})))' if self.rare and self.p(0.3) else ''
            pk = ' __attribute__((packed))' if packed else ''
            self.decls.append(f'{kw}{pk}{al} {name} {{ ' + ' '.join(lines) + ' };')
            if union:
                # a union's tag is spelled `union`; keep it out of the struct-tag lists
                self.decls.append(f'static union {name} u_{name};')
                self.body.append(f'  pu(sizeof(union {name})); pu(_Alignof(union {name}));')
                m = mems[0]
                if m[1] == 'int':
                    self.body.append(f'  u_{name}.{m[0]} = 5; {"pi" if T[m[2]][1] else "pu"}(u_{name}.{m[0]});')
                return None
            recs.append((name, mems))
            return name, mems

        for _ in range(r.randint(1, 3)):
            mkrec(0)
        if not recs:
            mkrec(1)
        if not recs:
            self.decls.append('struct __attribute__((packed)) P0 { char c; long i; double d; };')
            recs.append(('P0', [('c', 'int', 'signed char'), ('i', 'int', 'long'), ('d', 'flt', 'double')]))
        outer = self.fresh('O')
        tag0, mems0 = recs[-1]
        self.decls.append(f'struct {outer} {{ char k; struct {tag0} in; short t; }};')

        def init(mems, top=True):
            out = []
            for nm, kind, t in mems:
                if self.p(0.3):
                    continue
                if kind == 'int':
                    v = r.randint(-100, 100) if T[t][1] else r.randint(0, 200)
                    out.append(f'.{nm} = {v}')
                elif kind == 'flt':
                    out.append(f'.{nm} = {r.choice(["1.5", "-0.0", "1e100", "3.25", "-7.0"])}')
                elif kind == 'arr':
                    out.append(f'.{nm} = {{ ' + ', '.join(str(r.randint(-9, 9)) for _ in range(r.randint(1, t[1]))) + ' }')
                else:
                    out.append(f'.{nm} = {{ {init(t[1], False)} }}')
            if not top or self.p(0.6):
                return ', '.join(out)
            # positional, in member order
            pos = []
            for nm, kind, t in mems:
                if kind == 'int':
                    pos.append(str(r.randint(0, 100)))
                elif kind == 'flt':
                    pos.append(r.choice(['2.5', '-1.0']))
                elif kind == 'arr':
                    pos.append('{ ' + ', '.join(str(r.randint(-9, 9)) for _ in range(t[1])) + ' }')
                else:
                    pos.append('{ 0 }')
            return ', '.join(pos[: r.randint(1, len(pos))])

        def paths(mems, pre):
            out = []
            for nm, kind, t in mems:
                if kind == 'int':
                    out.append((f'{pre}.{nm}', t))
                elif kind == 'flt':
                    out.append((f'{pre}.{nm}', t))
                elif kind == 'arr':
                    for j in range(t[1]):
                        out.append((f'{pre}.{nm}[{j}]', {'char': 'signed char'}.get(t[0], t[0])))
                else:
                    out += paths(t[1], f'{pre}.{nm}')
            return out

        def show(p, t):
            if t in ('double', 'float'):
                self.body.append(f'  pd({p});')
            else:
                self.pr(p, t)

        objs = []
        for tag, mems in recs:
            g = self.fresh('g')
            self.decls.append(f'static struct {tag} {g} = {{ {init(mems)} }};')
            a = self.fresh('ga')
            self.decls.append(f'static struct {tag} {a}[3] = {{ [1] = {{ {init(mems)} }}, {{ {init(mems)} }} }};')
            self.decls.append(f'static struct {tag} cp_{tag}(struct {tag} x) {{ calls++; return x; }}')
            self.body.append(f'  struct {tag} l{g} = {{ {init(mems)} }}, *p{g} = &{a}[{r.randint(0, 2)}];')
            self.body.append(f'  pu(sizeof(struct {tag})); pu(_Alignof(struct {tag})); pu(sizeof {a});')
            for nm, kind, t in mems:
                self.body.append((f'  pu(__builtin_offsetof(struct {tag}, {nm}));' if self.rare else '') +
                                 f'  pi((char *)&{g}.{nm} - (char *)&{g}); pi((char *)&p{g}->{nm} - (char *)p{g});')
            objs.append((tag, mems, [g, f'{a}[1]', f'{a}[2]', f'l{g}', f'(*p{g})', f'p{g}[0]']))
        go = self.fresh('go')
        self.decls.append(f'static struct {outer} {go} = {{ 1, {{ {init(mems0, False)} }}, 3 }};')
        self.body.append(f'  pu(sizeof(struct {outer})); pi((char *)&{go}.in - (char *)&{go}); pi((char *)&{go}.t - (char *)&{go});')
        objs.append((outer, [('k', 'int', 'signed char'), ('in', 'rec', (tag0, mems0)), ('t', 'int', 'short')], [go]))

        for i in range(r.randint(8, 16)):
            tag, mems, obs = r.choice(objs)
            ob = r.choice(obs)
            ps = paths(mems, ob)
            p, t = r.choice(ps)
            k = r.randrange(8)
            if k <= 2:
                if t in ('double', 'float'):
                    op = r.choice(['=', '+=', '*=', '-='])
                    self.body.append(f'  {p} {op} {r.choice(["dv(1.25)", "0.5", "-3.0", "1e-5"])}; pd({p});')
                else:
                    b, s = T[t]
                    if s:
                        self.body.append(f'  {p} = ({t})kv({r.randint(-100, 100)}); {p} ^= ({t})3; {p} |= 8; {p}++; ')
                    else:
                        self.body.append(f'  {p} = ({t})kv({r.randint(0, 1 << 40)}L); {p} += 200; {p} <<= 1; --{p}; {p} *= 3;')
                    self.pr(p, t)
            elif k == 3:
                o2 = r.choice(obs)
                self.body.append(f'  {o2} = {r.choice(["cp_" + tag + "(" + ob + ")", ob])};' if tag != outer else f'  {o2} = {ob};')
            elif k == 4 and tag != outer:
                o2 = r.choice(obs)
                self.body.append(f'  __builtin_memcpy(&{o2}, &{ob}, sizeof(struct {tag}));')
            elif k == 5 and tag != outer:
                self.body.append(f'  {ob} = (struct {tag}){{ {init(mems, False)} }};')
            elif k == 6:
                q, u = r.choice(ps)
                if t in ('double', 'float') or u in ('double', 'float'):
                    self.body.append(f'  pd((double){p} + (double){q});')
                else:
                    self.body.append(f'  pi((long){p} - (long){q}); pi({p} == {q});')
            else:
                self.body.append(f'  {{ {"double" if t in ("double", "float") else t} v_ = {p}; ' +
                                 (f'pd(v_); }}' if t in ('double', 'float') else f'{"pi" if T[t][1] else "pu"}(v_); }}'))
        for tag, mems, obs in objs:
            for ob in obs[:4]:
                for p, t in paths(mems, ob):
                    show(p, t)

    # ---------- GNU statement expressions: positions, nesting, side effects ----------
    def f_stmtexpr(self):
        """The head lifts a statement expression out of a full expression only along its sequenced paths (a local's
        initialiser, a simple assignment, an expression statement, return, a for-init, sizeof; under ?:, &&, ||,
        comma, casts and ! at the top). Those positions are all sequenced, so their statement expressions may share
        state. Rare programs also use operand positions (idea#809: rejected); there each one touches its own state."""
        r = self.r
        self.decls.append('static int h(int x) { calls++; return x * 2 + 1; }\nstatic int arr[8] = { 1, 2, 3, 4, 5, 6, 7, 8 };\n'
                          'struct S { int a; long b; }; static struct S gs = { 3, 4 };')
        self.decls.append(f'static int g0 = {r.randint(-50, 50)}, g1 = {r.randint(-50, 50)}, g2 = {r.randint(0, 7)}, g3;')
        n = [0]

        def leaf(own):
            return r.choice(['g0', 'g1', '3', own, 'arr[2]', 'gs.a', f'h({own} & 7)', f'{own}++', f'(g3 += 2)'])

        def se(d, own):
            """An int statement expression; its side effects touch `own`, g3, arr, gs and calls."""
            n[0] += 1
            t = f'q{n[0]}'
            k = r.randrange(16)
            # a nested statement expression initialises a local first: operand positions are rejected (idea#809)
            nested = top(d - 1, own) if d > 0 and self.p(0.4) else None
            pre = f'int {t}i = {nested}; ' if nested else ''
            inner = f'{t}i' if nested else leaf(own)
            sec = top(d - 1, own) if d > 0 else leaf(own)
            if k == 0: return f'({{ {pre}int {t} = {inner}; {t} + 1; }})'
            if k == 1: return f'({{ {pre}{own} += 2; {own} * 3; }})'
            if k == 2: return f'({{ {pre}int {t} = h({inner} & 15); if ({t} > 10) {t} -= 10; else {t} += 100; {t}; }})'
            if k == 3: return f'({{ {pre}int {t} = 0; for (int j_ = 0; j_ < 3; j_++) {{ int u_ = {inner}; {t} += j_ * (u_ & 7); }} {t}; }})'
            if k == 4: return f'({{ {pre}struct S {t} = {{ {inner} & 255, 5 }}; {t}.b += {t}.a; {t}.a + (int){t}.b; }})'
            if k == 5: return f'({{ {pre}int {t} = {inner} & 7; arr[{t}] += 1; arr[{t}]; }})'
            if k == 6: return f'({{ {pre}int {t} = {inner}; while ({t} > 5) {t} /= 2; {own}++; {t}; }})'
            if k == 7: return (f'({{ {pre}int {t} = ({inner}) % 5; switch ({t} < 0 ? -{t} : {t}) {{ case 0: {t} = 9; break; case 1: {t} += 4; '
                               f'/* fallthrough */ case 2: {t}++; break; default: {t} = -{t}; }} {t}; }})')
            if k == 8: return f'({{ {pre}(void)0; {inner}; }})'
            if k == 9: return f'({{ {pre}static int {t} = 4; {t} += {inner} & 3; {t}; }})'
            if k == 10: return f'({{ {pre}int {t}[3] = {{ {inner}, 2, {own} }}; {t}[0] + {t}[2]; }})'
            if k == 11: return (f'({{ {pre}int {t} = {inner}; for (;;) {{ {t}++; if ({t} > 60) break; if ({t} & 1) continue; {t} += 3; }} '
                                f'{t}; }})')
            if k == 12: return f'({{ {pre}int {t} = {inner}; int w_ = {sec}; {t} - w_; }})'
            if k == 13: return f'({{ {pre}int {t}; {t} = {sec}; {t} ^ 5; }})'
            if k == 14: return f'({{ {pre}int {t} = {inner}; if ({t} < 0) {{ {own} -= 1; }} {own} + {t}; }})'
            return f'({{ {pre}g3++; {inner}; }})'

        def top(d, own):
            """A statement expression in a position the head lifts: the sequenced operators at the top only."""
            k = r.randrange(12)
            x = se(d, own)
            if k == 0: return f'(g2 ? {x} : {r.choice([leaf(own), se(d, own)])})'
            if k == 1: return f'({x} ? {se(d, own)} : {r.choice([leaf(own), se(d, own)])})'
            if k == 2: return f'(g0 > 0 && {x})'
            if k == 3: return f'(g1 > 0 || {x})'
            if k == 4: return f'(g3 = 5, {x})'
            if k == 5: return f'({r.choice(["char", "unsigned char", "long", "short"])}){x}'
            if k == 6: return f'!{x}'
            return x

        def rare_pos(e, v):
            return r.choice([f'  pi({e});', f'  pi(h({e}));', f'  pi(g0 + {e});', f'  if ({e} > 4) pi(1); else pi(2);',
                             f'  pi(arr[{e} & 7]);', f'  {{ int {v} = 1; {v} += {e}; pi({v}); }}', f'  pi(-{e});',
                             f'  gs.a = {e}; pi(gs.a);', f'  {{ int {v}[2] = {{ {e}, 4 }}; pi({v}[0] + {v}[1]); }}',
                             f'  switch ({e} & 3) {{ case 0: pi(10); break; default: pi(12); }}',
                             f'  pi(({{ struct S s_ = gs; s_.a += {e}; s_; }}).a);'])

        helpers = []
        for i in range(r.randint(10, 18)):
            own = self.fresh('o')
            self.decls.append(f'static int {own} = {r.randint(0, 9)};')
            e = top(2, own)
            v = self.fresh('v')
            if self.rare and self.p(0.3):
                self.body.append(rare_pos(se(1, own), v))
                continue
            k = r.randrange(10)
            if k <= 1: self.body.append(f'  {{ int {v} = {e}; pi({v}); pi({own}); }}')
            elif k == 2: self.body.append(f'  {{ int {v} = {e}, w_ = {top(1, own)}; pi({v}); pi(w_); }}')
            elif k == 3: self.body.append(f'  {{ int {v} = 7; {v} = {e}; pi({v}); }}')
            elif k == 4: self.body.append(f'  {e}; pi({own}); pi(g3);')
            elif k == 5:
                f = self.fresh('fr')
                helpers.append(f'static int {f}(int x) {{ {own} += x; int r_ = {e}; return ({{ r_ * 2 + {own}; }}); }}')
                self.body.append(f'  pi({f}({r.randint(0, 5)})); pi({own});')
            elif k == 6: self.body.append(f'  for (int {v} = {e}; {v} < 40 && {v} > -40; {v} += 9) pi({v});')
            elif k == 7: self.body.append(f'  pi(sizeof({e})); pi({own});')
            elif k == 8: self.body.append(f'  {{ long {v} = (long){se(2, own)}; double d_ = ({{ {v} * 0.5; }}); pi({v}); pi((long)(d_ * 2)); }}')
            else: self.body.append(f'  {{ unsigned char {v}; {v} = (unsigned char){se(2, own)}; pi({v}); }}')
        self.decls += helpers
        for v in ['g0', 'g1', 'g2', 'g3', 'gs.a', 'gs.b'] + [f'arr[{j}]' for j in range(8)] + \
                [f'o{j}' for j in range(1, self.n + 1) if f'static int o{j} ' in '\n'.join(self.decls)]:
            self.body.append(f'  pi({v});')

    # ---------- GNU vectors: every operator, mixed scalar/vector, casts ----------
    def f_vec(self):
        r = self.r
        lanes = ['signed char', 'unsigned char', 'short', 'unsigned short', 'int', 'unsigned', 'long', 'unsigned long']
        ty = {}
        for size in r.sample([8, 16, 32], 2):
            for lt in r.sample(lanes, 3):
                if T[lt][0] // 8 > size:
                    continue
                name = f'v{size // (T[lt][0] // 8)}_{lt.replace(" ", "_")}'
                if name in ty:
                    continue
                ty[name] = (lt, size // (T[lt][0] // 8), size)
                self.decls.append(f'typedef {lt} {name} __attribute__((vector_size({size})));')
        if self.p(0.3):
            ty['v2df'] = ('double', 2, 16)
            self.decls.append('typedef double v2df __attribute__((vector_size(16)));')
        self.decls.append('static long kv(long x) { calls++; return x; }')
        vars_ = {}
        for t, (lt, n, sz) in ty.items():
            vs = []
            for i in range(2):
                v = self.fresh('gv')
                if lt == 'double':
                    init = ', '.join(r.choice(['1.5', '-2.25', '0.0', '3.0', '1e3', '-0.0']) for _ in range(r.randint(1, n)))
                else:
                    init = ', '.join(self.iconst(lt)[0] for _ in range(r.randint(1, n)))
                self.decls.append(f'static {t} {v} = {{{init}}};')
                vs.append(v)
            self.decls.append(f'static {t} id_{t}({t} a) {{ calls++; return a; }}')
            self.decls.append(f'static {t} ga_{t}[2]; static struct {{ char c; {t} m; }} gs_{t};')
            vars_[t] = vs + [f'ga_{t}[1]', f'gs_{t}.m', f'(*pv_{t})']
            self.body.append(f'  {t} *pv_{t} = &ga_{t}[0]; ga_{t}[1] = {vs[0]}; gs_{t}.m = {vs[1]}; *pv_{t} = {vs[1]};')
        # wrapping lane arithmetic is done on unsigned lanes only; signed lanes see & | ^ ~ >> and comparisons
        # (gcc -O0 wraps signed lanes, but the lane-wise C lowering of int/long lanes would overflow)

        def vexp(t, d):
            lt, n, sz = ty[t]
            fl = lt == 'double'
            s = fl or T[lt][1]
            k = r.randrange(16)
            if d <= 0 or k == 0:
                return r.choice(vars_[t])
            x = vexp(t, d - 1)
            y = vexp(t, d - 1)
            sc = r.choice(['1', '3', '0', '2']) if not fl else r.choice(['0.5', '2.0', '-1.0'])
            scv = sc if self.p(0.6) else (f'({lt})kv({sc})' if not fl else f'(double)kv(2)')
            if k == 1:
                cs = [r.choice(['1.0', '-0.5', '2.0']) if fl else self.iconst(lt)[0] for _ in range(r.randint(1, n))]
                return f'(({t}){{{", ".join(cs)}}})'
            if k == 2: return f'(~{x})' if not fl else f'(-{x})'
            if k == 3: return f'(+{x})'
            if k == 4 and (not s or fl): return f'(-{x})'
            if k == 5 and not fl:
                op = r.choice(['&', '|', '^'])
                return r.choice([f'({x} {op} {y})', f'({x} {op} {scv})', f'({scv} {op} {x})'])
            if k == 6 and not fl:
                c = r.randrange(T[lt][0])
                cnt = r.choice([str(c), f'(({t}){{{", ".join([str(c)] * n)}}})', f'({lt})kv({c})'])
                if s: return f'({x} >> {cnt})'
                return f'({x} {r.choice(["<<", ">>"])} {cnt})'
            if k == 7 and (not s or fl):
                op = r.choice(['+', '-', '*'] + (['/'] if fl else []))
                return r.choice([f'({x} {op} {y})', f'({x} {op} {scv})', f'({scv} {op} {x})'])
            if k == 8 and not s:
                op = r.choice(['/', '%'])
                return r.choice([f'({x} {op} ({y} | 1))', f'({x} {op} {r.choice(["3", "7", "1"])})',
                                 f'({r.choice(["100", "7"])} {op} ({x} | 1))'])
            if k == 9:
                return f'id_{t}({x})'
            if k == 10 and not fl:
                # comparisons give the signed lane vector of the same lane width: bit-cast back to t
                cmp = r.choice(['<', '<=', '>', '>=', '==', '!='])
                rhs = r.choice([y, scv])
                return f'(({t})({x} {cmp} {rhs}))'
            if k == 11:
                # bit casts between same-size integer vector types
                same = [u for u, (l2, n2, z2) in ty.items() if z2 == sz and l2 != 'double' and u != t]
                if same and not fl:
                    u = r.choice(same)
                    return f'(({t})({u}){x})'
                return x
            if k == 12:
                return f'(g_c ? {x} : {y})'
            if k == 13:
                return f'(g_c, {x})'
            if k == 14 and sz == 8 and not fl:
                return f'(({t})(unsigned long)({x}))' if self.p(0.5) else f'(({t})kv({r.randint(-1000, 1000)}))'
            if k == 15 and s and not fl:
                return f'({x} & {r.choice(["3", "15", "(" + lt + ")-2"])})'
            return x

        self.decls.append(f'static int g_c = {r.randint(0, 1)};')

        def show(t, v):
            lt, n, sz = ty[t]
            f = 'pd' if lt == 'double' else ('pi' if T[lt][1] else 'pu')
            self.body.append('  ' + ' '.join(f'{f}({v}[{i}]);' for i in range(n)))

        for i in range(r.randint(8, 16)):
            t = r.choice(list(ty))
            lt, n, sz = ty[t]
            fl = lt == 'double'
            s = fl or T[lt][1]
            k = r.randrange(7)
            if k <= 2:
                v = self.fresh('lv')
                self.body.append(f'  {{ {t} {v} = {vexp(t, 3)};')
                show(t, v)
                self.body.append('  }')
            elif k == 3 and not fl:
                v = r.choice(vars_[t])
                ix = r.randrange(n)
                op = r.choice(['=', '^=', '|='] + (['+=', '-=', '*='] if not s else []))
                self.body.append(f'  {v}[{ix}] {op} ({lt}){r.randint(0, 9)}; {v}[{(ix + 1) % n}] = {v}[{ix}];')
                show(t, v)
            elif k == 4:
                v = r.choice(vars_[t])
                ops = (['+=', '-=', '*=', '/='] if fl else ['&=', '|=', '^=', '>>='] + ([] if s else ['+=', '-=', '*=', '<<=', '%=']))
                op = r.choice(ops)
                rhs = vexp(t, 2) if self.p(0.5) else r.choice(['1', '2', '3'] if not fl else ['0.5', '2.0'])
                if op in ('>>=', '<<='):
                    rhs = str(r.randrange(T[lt][0]))
                if op in ('%=',):
                    rhs = f'({rhs} | 1)'
                self.body.append(f'  {v} {op} {rhs};')
                show(t, v)
            elif k == 5:
                v = self.fresh('lv')
                self.body.append(f'  {{ {t} {v} = {vexp(t, 2)}; pu(sizeof {v}); pu(_Alignof({t})); {lt} e_ = {v}[{r.randrange(n)}]; '
                                 f'{"pd" if fl else ("pi" if T[lt][1] else "pu")}(e_);')
                show(t, v)
                self.body.append('  }')
            else:
                v = r.choice(vars_[t])
                self.body.append(f'  {v} = {vexp(t, 3)};')
                show(t, v)
        for t in ty:
            for v in vars_[t]:
                show(t, v)


    # ---------- idea#888: packed records with floating and _Complex members (candidate#1368) ----------
    def f_packfloat(self):
        """Packed records with float, double, _Complex float/double members next to integers, arrays and nested
        packed records: offsets, copies (assignment, by value, memcpy, through pointers, into an enclosing record),
        zero and partial initialisers, compound literals, runtime integer initialisers, compound assignments, byte
        images of double and _Complex double members, pointer differences between members and array elements.
        The frozen consumer stores float in eight bytes, on both routes and in unpacked records too (idea#675), so
        layout is observed only where it cannot depend on a float: sizeof/_Alignof and array strides of records
        without one, and offsets of members that no float-holding member precedes."""
        r = self.r
        self.decls.append('typedef _Complex double cd;\ntypedef _Complex float cf;')
        self.decls.append('static double dv(double x) { calls++; return x; }\nstatic long kv(long x) { calls++; return x; }\n'
                          'static cd mk(double a, double b) { cd z; calls++; __real__ z = a; __imag__ z = b; return z; }')
        self.decls.append(f'static double gd = {r.choice(["1.5", "-2.25", "1e100", "0.1"])}; static long gl = {r.randint(-1000, 1000)}L;')
        vals = ['1.5', '-2.25', '0.0', '1e100', '-7.0', '0.1', '65536.5', '3.0']
        recs = []

        def mkrec(depth):
            name = self.fresh('F')
            mems = []
            lines = []
            for i in range(r.randint(2, 6)):
                k = r.randrange(12)
                if k < 3:
                    t = r.choice(['double', 'double', 'float'])
                elif k < 5:
                    t = r.choice(['cd', 'cf'])
                elif k < 8:
                    t = r.choice(['signed char', 'unsigned char', 'short', 'int', 'unsigned', 'long', 'unsigned long'])
                elif k < 9:
                    t = ('arr', r.choice(['double', 'float', 'int', 'signed char']), r.randint(1, 3))
                elif k < 10 and depth == 0 and recs:
                    t = ('rec',) + r.choice(recs)
                else:
                    t = 'signed char'
                if isinstance(t, tuple) and t[0] == 'arr':
                    lines.append(f'{t[1]} m{i}[{t[2]}];')
                elif isinstance(t, tuple):
                    lines.append(f'struct {t[1]} m{i};')
                else:
                    lines.append(f'{t} m{i};')
                mems.append((f'm{i}', t))
            if not any(t in ('double', 'float', 'cd', 'cf') or isinstance(t, tuple) and t[0] == 'arr' and t[1] in ('double', 'float')
                       for _, t in mems):
                mems.append(('mz', 'double')); lines.append('double mz;')
            whole = '' if self.p(0.2) else ' __attribute__((packed))'
            if not whole:
                lines = [l[:-1] + ' __attribute__((packed));' if not l.startswith('signed char') else l for l in lines]
            self.decls.append(f'struct{whole} {name} {{ ' + ' '.join(lines) + ' };')
            recs.append((name, mems))

        for _ in range(r.randint(1, 3)):
            mkrec(0 if recs else 1)

        def hasfloat(mems):
            for _, t in mems:
                if t in ('float', 'cf') or isinstance(t, tuple) and (t[0] == 'arr' and t[1] == 'float' or t[0] == 'rec' and hasfloat(t[2])):
                    return True
            return False

        def zero(t):
            return '{ 0 }' if isinstance(t, tuple) or t in ('cd', 'cf') else r.choice(['0', '0.0', '0.0f']) if t in ('double', 'float') else '0'

        def init(mems, rt):
            """An initialiser list: zero literals, integer constants, nested lists; `rt` allows runtime integer values."""
            out = []
            for nm, t in mems:
                if self.p(0.35):
                    continue
                if isinstance(t, tuple) and t[0] == 'rec':
                    v = r.choice([f'{{ {init(t[2], rt)} }}', '{ 0 }'] + ([f'(struct {t[1]}){{ {init(t[2], False)} }}'] if self.rare else []))
                elif isinstance(t, tuple):
                    v = '{ ' + ', '.join('0' if t[1] in ('double', 'float') else str(r.randint(-9, 9)) for _ in range(r.randint(1, t[2]))) + ' }'
                elif t in ('double', 'float', 'cd', 'cf'):
                    v = zero(t) if not self.rare else r.choice([zero(t), '1.5', '-0.0'])
                else:
                    v = str(r.randint(-100, 100) if T[t][1] else r.randint(0, 200))
                    if rt and self.p(0.4):
                        v = r.choice([f'({t})(gl + {r.randint(0, 9)})', f'({t})(gl * 3)', f'({t})~gl'] + ([f'({t})kv(4)'] if self.rare else []))
                out.append(f'.{nm} = {v}' if self.p(0.7) else None)
            if None in out or not out:
                return ', '.join(x for x in out if x) if all(out) else '0'
            return ', '.join(out)

        def paths(mems, pre, safe=None):
            """(path, type), or with `safe` given (path, type, whether its offset is the same with an 8-byte float)."""
            out = []
            ok = safe
            for nm, t in mems:
                if isinstance(t, tuple) and t[0] == 'rec':
                    out += paths(t[2], f'{pre}.{nm}', ok)
                elif isinstance(t, tuple):
                    out += [(f'{pre}.{nm}[{j}]', t[1]) + (() if safe is None else (ok and (t[1] != 'float' or j == 0),))
                            for j in range(t[2])]
                else:
                    out.append((f'{pre}.{nm}', t) + (() if safe is None else (ok,)))
                ok = ok and not hasfloat([(nm, t)])
            return out

        def show(p, t):
            if t in ('double', 'float'):
                self.body.append(f'  pd({p});')
            elif t in ('cd', 'cf'):
                self.body.append(f'  pd(__real__ {p}); pd(__imag__ {p});')
            else:
                self.pr(p, t)

        objs = []
        for tag, mems in recs:
            g, a = self.fresh('g'), self.fresh('ga')
            self.decls.append(f'static struct {tag} {g}' + (f' = {{ {init(mems, False)} }};' if self.p(0.7) else ';'))
            self.decls.append(f'static struct {tag} {a}[3] = {{ [1] = {{ {init(mems, False)} }} }};')
            self.decls.append(f'static struct {tag} cp_{tag}(struct {tag} x) {{ calls++; return x; }}')
            self.body.append(f'  struct {tag} l{g} = {{ {init(mems, True)} }}, *p{g} = &{a}[{r.randint(0, 2)}];')
            if not hasfloat(mems):
                self.body.append(f'  pu(sizeof(struct {tag})); pu(_Alignof(struct {tag})); pu(sizeof {a});')
                self.body.append(f'  pi((char *)&{a}[2] - (char *)&{a}[0]); pi((char *)&{a}[kv(1)] - (char *){a});')
            sp = [(p, t) for p, t, ok in paths(mems, g, True) if ok]
            for p, t in sp:
                self.body.append(f'  pi((char *)&{p} - (char *)&{g});')
            if len(sp) > 1:
                (p1, _), (p2, _) = r.sample(sp, 2)
                self.body.append(f'  pi((char *)&{p1} - (char *)&{p2});')
            pp = [(p, t) for p, t, ok in paths(mems, f'p{g}->', True) if ok]
            for p, t in r.sample(pp, min(2, len(pp))):
                self.body.append(f'  pi((char *)&{p.replace("->.", "->")} - (char *)p{g});')
            objs.append((tag, mems, [g, f'{a}[1]', f'{a}[2]', f'l{g}', f'(*p{g})']))

        for i in range(r.randint(10, 18)):
            tag, mems, obs = r.choice(objs)
            ob = r.choice(obs)
            p, t = r.choice(paths(mems, ob))
            k = r.randrange(9)
            if k <= 2:
                if t in ('double', 'float'):
                    op = r.choice(['=', '+=', '*=', '-=', '/='])
                    self.body.append(f'  {p} {op} {r.choice(["dv(1.25)", "0.5", "-3.0", "gd", "(float)gd", "(double)gl"])}; pd({p});')
                elif t in ('cd', 'cf'):
                    self.body.append(r.choice([f'  {p} = mk({r.choice(vals)}, {r.choice(vals)});', f'  {p} = {p} + {r.choice(vals)};',
                                               f'  __real__ {p} = gd; __imag__ {p} -= 1.5;', f'  {p} = -{p};', f'  {p} = ~{p};']))
                    show(p, t)
                else:
                    self.body.append(f'  {p} = ({t})kv({r.randint(-100, 100)}); {p} ^= 3; {p}++;')
                    self.pr(p, t)
            elif k == 3:
                self.body.append(f'  {r.choice(obs)} = {r.choice(["cp_" + tag + "(" + ob + ")", ob])};')
            elif k == 4 and (self.rare or not hasfloat(mems)):
                # sizeof of a float-holding packed record rejects (checkFoldedType): rare only
                self.body.append(f'  __builtin_memcpy(&{r.choice(obs)}, &{ob}, sizeof(struct {tag}));')
            elif k == 5:
                self.body.append(f'  {ob} = (struct {tag}){{ {init(mems, False)} }};')
            elif k == 6:
                q, u = r.choice(paths(mems, ob))
                if t in ('cd', 'cf') or u in ('cd', 'cf'):
                    self.body.append(f'  pi({p} == {q}); pd(__real__ ({p} + {q}));')
                else:
                    self.body.append(f'  pd((double){p} - (double){q}); pi({p} < {q});')
            elif k == 7 and t in ('double', 'cd') and self.p(0.5):
                # the member's object representation, read through unsigned char (no misaligned access)
                self.body.append(f'  {{ unsigned char *b_ = (unsigned char *)&{p}; unsigned long h_ = 0; '
                                 f'for (int j_ = 0; j_ < {8 if t == "double" else 16}; j_++) h_ = h_ * 131 + b_[j_]; pu(h_); }}')
            elif k == 7 and t in ('double', 'float', 'cd', 'cf'):
                # a member's value through a copy (a pointer to a packed member is misaligned: UB to dereference)
                ct = {'cd': '_Complex double', 'cf': '_Complex float'}.get(t, t)
                self.body.append(f'  {{ {ct} v_ = {p}; v_ = {"v_ * 2" if self.rare else "v_ + v_"}; {p} = v_; ' +
                                 ('pd(__real__ v_); pd(__imag__ v_); }' if t in ('cd', 'cf') else 'pd(v_); }'))
            elif self.rare:
                # a packed member initialised from a struct value rejects (a list is expected): rare only
                self.body.append(f'  {{ struct {{ char c; struct {tag} s; }} w_ = {{ 1, {ob} }}; w_.s = {ob}; {ob} = w_.s; }}')
            else:
                self.body.append(f'  {{ struct {{ char c; struct {tag} s; }} w_ = {{ 1 }}; w_.s = {ob}; {ob} = w_.s; '
                                 f'w_.s = cp_{tag}(w_.s); {ob} = w_.s; }}')
        for tag, mems, obs in objs:
            for ob in obs[:4]:
                for p, t in paths(mems, ob):
                    show(p, t)


    # ---------- idea#888: aligned(N) on records and members (candidate#1387) ----------
    def f_aligned(self):
        """Record-level aligned(N) (all three spellings: before the tag, after the brace, through a typedef), member-level
        aligned(N) and _Alignas, unions, bit-fields, nesting in records and arrays: sizeof, _Alignof, __alignof__,
        member offsets and array strides as pointer differences, `address % N` of statics, locals, array elements and
        members, copies (assignment, by value, memcpy, compound literals, through pointers), designated and positional
        initialisers. Records aligned above 16 (frozen ccomp's frame alignment) have static objects only, except in
        `rare` programs, which also hold the other forms the head rejects: packed with aligned, aligned without an
        argument on a member, offsetof, an aligned record with a float member. No float elsewhere (idea#675)."""
        r = self.r
        self.decls.append('static long kv(long x) { calls++; return x; }\nstatic double dv(double x) { calls++; return x; }')
        recs = []  # (type spelling, members [(name, kind, type)], big, is_union); kind: int | dbl | arr | rec | bit

        def mkrec():
            name = self.fresh('A')
            union = self.p(0.2)
            kw = 'union' if union else 'struct'
            big = False
            mems, lines = [], []
            for i in range(r.randint(2, 5)):
                k = r.randrange(12)
                al = ''
                if self.p(0.25):
                    n = r.choice([1, 2, 4, 8, 8, 16, 16] + ([32] if self.p(0.3) else []))
                    big = big or n > 16
                    al = r.choice([f' __attribute__((aligned({n})))', f' __attribute__((__aligned__({n})))'])
                    if n == 16 and k < 8 and self.p(0.3):  # _Alignas may not weaken: 16 is above every natural one
                        al = ''
                        lines.append('_Alignas(16)')
                    if self.rare and self.p(0.1):
                        al = ' __attribute__((aligned))'
                if k < 5:
                    t = r.choice([n for n, _, _ in INTS])
                    mems.append((f'i{i}', 'int', t))
                    lines.append(f'{t} i{i}{al};')
                elif k < 7:
                    mems.append((f'd{i}', 'dbl', 'double'))
                    lines.append(f'double d{i}{al};')
                elif k < 8:
                    t = r.choice(['signed char', 'short', 'int', 'long'])
                    n = r.randint(1, 4)
                    mems.append((f'a{i}', 'arr', (t, n)))
                    lines.append(f'{t} a{i}[{n}]{al};')
                elif k < 10 and recs:
                    sub = r.choice(recs)
                    big = big or sub[2]
                    mems.append((f's{i}', 'rec', sub))
                    lines.append(f'{sub[0]} s{i}{al};')
                elif not union and not al and not lines[-1:] == ['_Alignas(16)']:
                    t, w = r.choice([('unsigned', r.randint(1, 15)), ('int', r.randint(2, 15)), ('unsigned char', r.randint(1, 7))])
                    mems.append((f'b{i}', 'bit', (t, w)))
                    lines.append(f'{t} b{i} : {w};')
                else:
                    mems.append((f'c{i}', 'int', 'signed char'))
                    lines.append(f'signed char c{i}{al};')
            if self.rare and self.p(0.15):
                lines.append('float f9;')
                mems.append(('f9', 'flt', 'float'))
            n = r.choice([1, 2, 4, 8, 8, 16, 16, 16] + ([32, 64] if self.p(0.4) else []))
            big = big or n > 16
            at = r.choice([f'__attribute__((aligned({n})))', f'__attribute__((__aligned__({n})))'])
            pk = ' __attribute__((packed))' if self.rare and self.p(0.25) else ''
            body = '{ ' + ' '.join(lines) + ' }'
            sp = r.randrange(3) if self.p(0.9) else 3
            if sp == 0:
                self.decls.append(f'{kw} {at}{pk} {name} {body};')
                ty = f'{kw} {name}'
            elif sp == 1:
                self.decls.append(f'{kw}{pk} {name} {body} {at};')
                ty = f'{kw} {name}'
            elif sp == 2:
                self.decls.append(f'typedef {kw}{pk} {body} {at} {name}_t;')
                ty = f'{name}_t'
            else:  # no record-level alignment: member-level only
                self.decls.append(f'{kw}{pk} {name} {body};')
                ty = f'{kw} {name}'
            recs.append((ty, mems, big, union))

        for _ in range(r.randint(2, 4)):
            mkrec()

        def init(mems, union, top=True):
            out = []
            for nm, kind, t in (mems[:1] if union else mems):
                if self.p(0.25) and not union:
                    continue
                if kind == 'int':
                    out.append(f'.{nm} = {r.randint(-100, 100) if T[t][1] else r.randint(0, 200)}')
                elif kind == 'dbl' or kind == 'flt':
                    out.append(f'.{nm} = {r.choice(["1.5", "-0.0", "1e100", "3.25", "-7.0"])}')
                elif kind == 'arr':
                    out.append(f'.{nm} = {{ ' + ', '.join(str(r.randint(-9, 9)) for _ in range(r.randint(1, t[1]))) + ' }')
                elif kind == 'bit':
                    out.append(f'.{nm} = {r.randint(0, (1 << (t[1] - (t[0] == "int"))) - 1)}')
                else:
                    out.append(f'.{nm} = {{ {init(t[1], t[3], False)} }}')
            if union or not top or self.p(0.6):
                return ', '.join(out) or '0'
            pos = []
            for nm, kind, t in mems:
                if kind == 'int':
                    pos.append(str(r.randint(0, 100)))
                elif kind in ('dbl', 'flt'):
                    pos.append(r.choice(['2.5', '-1.0']))
                elif kind == 'arr':
                    pos.append('{ ' + ', '.join(str(r.randint(-9, 9)) for _ in range(t[1])) + ' }')
                elif kind == 'bit':
                    pos.append(str(r.randint(0, 1)))
                else:
                    pos.append('{ 0 }')
            return ', '.join(pos[: r.randint(1, len(pos))])

        def paths(mems, union, pre):
            """Readable scalar paths: (path, type); a union's first member only (the one last written)."""
            out = []
            for nm, kind, t in (mems[:1] if union else mems):
                if kind in ('int', 'dbl', 'flt'):
                    out.append((f'{pre}.{nm}', t))
                elif kind == 'bit':
                    out.append((f'{pre}.{nm}', 'unsigned' if t[0] != 'int' else 'int'))
                elif kind == 'arr':
                    out += [(f'{pre}.{nm}[{j}]', t[0]) for j in range(t[1])]
                else:
                    out += paths(t[1], t[3], f'{pre}.{nm}')
            return out

        def addrs(mems, union, pre):
            """Addressable members (no bit-fields): their paths."""
            out = []
            for nm, kind, t in mems:
                if kind == 'bit':
                    continue
                out.append(f'{pre}.{nm}')
                if kind == 'rec' and self.p(0.5):
                    out += addrs(t[1], t[3], f'{pre}.{nm}')
            return out

        def show(p, t):
            if t in ('double', 'float'):
                self.body.append(f'  pd({p});')
            else:
                self.pr(p, t)

        outer = self.fresh('O')
        ty0, mems0, big0, u0 = recs[-1]
        self.decls.append(f'struct {outer} {{ char k; {ty0} in; short t; }};')
        objs = []
        for ty, mems, big, union in recs:
            g, a = self.fresh('g'), self.fresh('ga')
            self.decls.append(f'static {ty} {g} = {{ {init(mems, union)} }};')
            self.decls.append(f'{ty} {a}[3] = {{ [1] = {{ {init(mems, union)} }}, {{ {init(mems, union)} }} }};')
            obs = [g, f'{a}[1]', f'{a}[2]']
            auto = not big or (self.rare and self.p(0.5))
            A = r.choice(['_Alignof', '__alignof__'])  # C11 _Alignof(T) above 16: only for a requested alignment
            if auto:
                self.decls.append(f'static {ty} cp_{g}({ty} x) {{ calls++; return x; }}')
                self.body.append(f'  {ty} l{g} = {{ {init(mems, union)} }}, *p{g} = &{a}[{r.randint(0, 2)}];')
                obs += [f'l{g}', f'(*p{g})', f'p{g}[0]']
                self.body.append(f'  pu((unsigned long)&l{g} % {A}({ty})); pu(__alignof__(l{g}));')
            else:
                self.body.append(f'  {ty} *p{g} = &{a}[{r.randint(0, 2)}];')
                obs += [f'(*p{g})', f'p{g}[0]']
            self.body.append(f'  pu(sizeof({ty})); pu({A}({ty})); pu(__alignof__({g})); pu(sizeof {a});')
            self.body.append(f'  pi((char *)&{a}[1] - (char *)&{a}[0]); pi((char *)&{a}[kv(2)] - (char *){a});')
            self.body.append(f'  pu((unsigned long)&{g} % {A}({ty})); pu((unsigned long)&{a}[kv(1)] % {A}({ty}));')
            for m in addrs(mems, union, g):
                self.body.append((f'  pu(__builtin_offsetof({ty}, {m[len(g) + 1:]}));' if self.rare and self.p(0.3) else '') +
                                 f'  pi((char *)&{m} - (char *)&{g}); pu((unsigned long)&{m} % __alignof__({m}));')
            for m in addrs(mems, union, f'p{g}->')[:2]:
                m = m.replace('->.', '->')
                self.body.append(f'  pi((char *)&{m} - (char *)p{g});')
            objs.append((ty, mems, union, obs, auto))
        go = self.fresh('go')
        self.decls.append(f'static struct {outer} {go} = {{ 1, {{ {init(mems0, u0, False)} }}, 3 }};')
        A = r.choice(['_Alignof', '__alignof__'])
        self.body.append(f'  pu(sizeof(struct {outer})); pu({A}(struct {outer})); '
                         f'pi((char *)&{go}.in - (char *)&{go}); pi((char *)&{go}.t - (char *)&{go});')
        if not big0:
            self.body.append(f'  {{ struct {outer} lo_ = {{ 2, {{ {init(mems0, u0, False)} }}, 4 }}; '
                             f'pu((unsigned long)&lo_.in % {A}({ty0})); lo_.in = {go}.in; {go} = lo_; }}')
        objs.append((f'struct {outer}', [('k', 'int', 'signed char'), ('in', 'rec', recs[-1]), ('t', 'int', 'short')], False, [go], False))

        for i in range(r.randint(8, 16)):
            ty, mems, union, obs, auto = r.choice(objs)
            ob = r.choice(obs)
            ps = paths(mems, union, ob)
            p, t = r.choice(ps)
            k = r.randrange(8)
            if k <= 2:
                if t in ('double', 'float'):
                    self.body.append(f'  {p} {r.choice(["=", "+=", "*="])} {r.choice(["dv(1.25)", "0.5", "-3.0"])}; pd({p});')
                elif '.b' in p.rsplit('.', 1)[-1][:2]:
                    self.body.append(f'  {p} = kv({r.randint(0, 40)}); {p} += 3; {p}++;')
                    self.pr(p, t)
                else:
                    b, s = T[t]
                    if s:
                        self.body.append(f'  {p} = ({t})kv({r.randint(-100, 100)}); {p} ^= ({t})3; {p} |= 8;')
                    else:
                        self.body.append(f'  {p} = ({t})kv({r.randint(0, 1 << 40)}L); {p} += 200; --{p};')
                    self.pr(p, t)
            elif k == 3:
                o2 = r.choice(obs)
                self.body.append(f'  {o2} = {ob};' if not auto or ty.startswith('struct O') else
                                 f'  {o2} = {r.choice(["cp_" + objs[[x[0] for x in objs].index(ty)][3][0] + "(" + ob + ")", ob])};')
            elif k == 4:
                self.body.append(f'  __builtin_memcpy(&{r.choice(obs)}, &{ob}, sizeof({ty}));')
            elif k == 5 and auto and not ty.startswith('struct O'):
                self.body.append(f'  {ob} = ({ty}){{ {init(mems, union, False)} }};')
            elif k == 6:
                q, u = r.choice(ps)
                if t in ('double', 'float') or u in ('double', 'float'):
                    self.body.append(f'  pd((double){p} + (double){q});')
                else:
                    self.body.append(f'  pi((long){p} - (long){q}); pi({p} == {q});')
            else:
                self.body.append(f'  {{ {"double" if t in ("double", "float") else t} v_ = {p}; ' +
                                 (f'pd(v_); }}' if t in ('double', 'float') else f'{"pi" if T[t][1] else "pu"}(v_); }}'))
        for ty, mems, union, obs, auto in objs:
            for ob in obs[:4]:
                for p, t in paths(mems, union, ob):
                    show(p, t)

    # ---------- variable-length arrays and __builtin_alloca (idea#889) ----------
    def f_vla(self):
        Stack(self, alloca=False).program()

    def f_alloca(self):
        Stack(self, alloca=True).program()


# ---------- idea#889: variable-length arrays and alloca on cfront's arena ----------
# A bound is an integer expression over the forms cfront accepts (literals with suffixes, automatic integer objects,
# sizeof(type), unary -, + - * / %). Each subexpression carries its C type (bits, signed) and an interval that holds for
# every execution, so signed overflow, division by zero and a non-positive or huge length are never generated.
SIZEOF = {'int': 4, 'char': 1, 'long': 8, 'double': 8, 'short': 2, 'struct P': 16, 'unsigned long long': 8, 'S16': 2}
LITS = [('', (32, True)), ('U', (32, False)), ('L', (64, True)), ('UL', (64, False)), ('LL', (64, True)),
        ('ULL', (64, False))]


def rng(t):
    b, s = t
    return (-(1 << b - 1), (1 << b - 1) - 1) if s else (0, (1 << b) - 1)


def promote(t):
    return (32, True) if t[0] < 32 else t


def common(a, b):
    a, b = promote(a), promote(b)
    if a[1] == b[1]:
        return max(a[0], b[0]), a[1]
    u, s = (b, a) if a[1] else (a, b)
    return (u[0], False) if u[0] >= s[0] else (s[0], True)


def conv(iv, t):
    """The interval of a value converted to t; None when a conversion to a signed type could be out of range."""
    lo, hi = iv
    L, H = rng(t)
    if L <= lo and hi <= H:
        return iv
    if t[1]:
        return None
    m = 1 << t[0]
    return (lo + m, hi + m) if hi < 0 and lo + m >= 0 else (0, m - 1)


def cdiv(x, y):
    q = abs(x) // abs(y)
    return q if (x >= 0) == (y >= 0) else -q


class E:
    """A bound expression: text, C type, interval, precedence (1 additive, 2 multiplicative, 3 unary/primary)."""
    def __init__(self, text, t, lo, hi, prec):
        self.text, self.t, self.lo, self.hi, self.prec = text, t, lo, hi, prec


class Stack:
    """Programs whose functions declare variable-length arrays (alloca=False) or call __builtin_alloca (alloca=True):
    nested scopes, loops with break/continue, backward and forward goto, switch, statement expressions, recursion,
    calls between such functions, early returns of every type, and a churn loop that overflows an arena whose top
    some path forgets to restore. Each array is filled and its contents, sizeof and element distances are printed,
    and the live arrays are printed again after every construct that could clobber them."""
    ELEMS = ['int', 'char', 'unsigned char', 'short', 'long', 'unsigned long long', 'double', 'struct P', 'int *',
             'row']

    def __init__(self, g, alloca):
        self.g, self.r, self.alloca = g, g.r, alloca
        self.rare = g.rare
        self.funcs = []
        self.lab = 0

    def p(self, k):
        return self.r.random() < k

    def fresh(self, s):
        return self.g.fresh(s)

    # ---------- bounds ----------
    def leaf(self, env):
        r = self.r
        vis = self.visible(env)
        k = r.random()
        if vis and k < 0.6:
            n, ty, lo, hi = r.choice(vis)
            return E(n, T[ty] if ty in T else (16, True), lo, hi, 3)
        if k < 0.75:
            st = r.choice(list(SIZEOF))
            return E(f'sizeof({st})', (64, False), SIZEOF[st], SIZEOF[st], 3)
        sfx, t = r.choice(LITS)
        v = r.choice([0, 1, 2, 3, 5, 7, 10, 16, 33]) if self.p(0.9) else r.choice([100, 1000, 65536])
        if self.p(0.03):
            v, sfx, t = 3000000000, '', (64, True)  # an unsuffixed literal of type long
        return E(f'{v}{sfx}', t, v, v, 3)

    def par(self, e):
        """e in parentheses. cfront's bound parser reads `(name` as a cast, so outside rare programs a parenthesised
        expression never starts with a name."""
        if (e.text[0].isalpha() or e.text[0] == '_') and not e.text.startswith('sizeof') and not self.rare:
            return f'(0 + {e.text})'
        return f'({e.text})'

    def bexp(self, env, d):
        for _ in range(30):
            e = self.try_bexp(env, d)
            if e is not None:
                return e
        return self.leaf([])

    def try_bexp(self, env, d):
        r = self.r
        if d <= 0 or self.p(0.3):
            return self.leaf(env)
        op = r.choice(['+', '-', '*', '/', '%', 'neg', 'par', '+', '-'])
        x = self.bexp(env, d - 1)
        if op == 'par':
            return E(self.par(x), x.t, x.lo, x.hi, 3)
        if op == 'neg':
            t = promote(x.t)
            iv = conv((x.lo, x.hi), t)
            if iv is None:
                return None
            lo, hi = -iv[1], -iv[0]
            txt = f'-{x.text}' if x.prec == 3 and not x.text.startswith('-') else f'-{self.par(x)}'
            L, H = rng(t)
            if L <= lo and hi <= H:
                return E(txt, t, lo, hi, 3)
            if t[1]:
                return None
            return E(txt, t, 0, H, 3)
        y = self.bexp(env, d - 1)
        t = common(x.t, y.t)
        xi, yi = conv((x.lo, x.hi), t), conv((y.lo, y.hi), t)
        if xi is None or yi is None:
            return None
        (a, b), (c, dd) = xi, yi
        if op == '+':
            lo, hi = a + c, b + dd
        elif op == '-':
            lo, hi = a - dd, b - c
        elif op == '*':
            cs = [a * c, a * dd, b * c, b * dd]
            lo, hi = min(cs), max(cs)
        else:
            if c <= 0 <= dd:
                return None
            if t[1] and a <= rng(t)[0] and c <= -1 <= dd:
                return None
            if op == '/':
                cs = [cdiv(a, c), cdiv(a, dd), cdiv(b, c), cdiv(b, dd)]
                lo, hi = min(cs), max(cs)
            else:
                m = max(abs(c), abs(dd)) - 1
                lo, hi = (0 if a >= 0 else max(a, -m)), (0 if b <= 0 else min(b, m))
        L, H = rng(t)
        if not (L <= lo and hi <= H):
            if t[1]:
                return None
            lo, hi = 0, H
        P = 1 if op in '+-' else 2
        lt = x.text if x.prec >= P else self.par(x)
        rt = y.text if y.prec > P else self.par(y)
        return E(f'{lt} {op} {rt}', t, lo, hi, P)

    def bound(self, env, lim):
        """A bound in [1, lim]: an expression whose interval fits, else one reduced modulo a constant."""
        e = self.bexp(env, self.r.randint(0, 3))
        if 1 <= e.lo and e.hi <= lim:
            return e.text
        k = self.r.randint(1, lim - 1)
        if promote(e.t) == (32, False) and self.p(0.5):
            return f'{e.text if e.prec >= 2 else self.par(e)} % {k}U + 1'
        return f'{e.text if e.prec >= 2 else self.par(e)} % {k}UL + 1'

    @staticmethod
    def visible(env):
        seen = {}
        for scope in env:
            for v in scope:
                seen[v[0]] = v
        return list(seen.values())

    # ---------- arrays ----------
    def decl_type(self, ek, name, b):
        if ek == 'row':
            return f'int {name}[{b}][3];'
        if ek == 'int *':
            return f'int *{name}[{b}];'
        return f'{ek} {name}[{b}];'

    def fill(self, ek, a, salt, n=None):
        n = n or self.sizes.get(a) or f'sizeof {a} / sizeof {a}[0]'
        j = self.fresh('j')
        body = {'int': f'{a}[{j}] = (int){j} * 7 + {salt};', 'char': f'{a}[{j}] = (char)((int){j} * 5 + {salt});',
                'unsigned char': f'{a}[{j}] = (unsigned char)((int){j} * 3 + {salt});',
                'short': f'{a}[{j}] = (short)((int){j} * 11 - {salt});', 'long': f'{a}[{j}] = (long){j} * 100003L + {salt};',
                'unsigned long long': f'{a}[{j}] = (unsigned long long){j} * 0x9e3779b9ULL + {salt};',
                'double': f'{a}[{j}] = (double){j} * 0.25 + {salt};',
                'struct P': f'{a}[{j}].x = (int){j} + {salt}; {a}[{j}].c = (char){j}; {a}[{j}].y = (long){j} * 3 - {salt};',
                'int *': f'{a}[{j}] = &gtab[({j} + {salt}) & 7];',
                'row': f'{a}[{j}][0] = (int){j}; {a}[{j}][1] = (int){j} * 2 + {salt}; {a}[{j}][2] = {salt} - (int){j};'}[ek]
        return f'for (unsigned long {j} = 0; {j} < {n}; {j}++) {{ {body} }}'

    def show(self, ek, a, n=None):
        """Print a weighted sum of the contents (padding is never read)."""
        n = n or self.sizes.get(a) or f'sizeof {a} / sizeof {a}[0]'
        j = self.fresh('j')
        term = {'int': f'(long){a}[{j}]', 'char': f'(long){a}[{j}]', 'unsigned char': f'(long){a}[{j}]',
                'short': f'(long){a}[{j}]', 'long': f'{a}[{j}]', 'unsigned long long': f'(long)({a}[{j}] >> 3)',
                'double': f'(long)({a}[{j}] * 4)', 'struct P': f'({a}[{j}].x + {a}[{j}].c + {a}[{j}].y)',
                'int *': f'({a}[{j}] - gtab)', 'row': f'({a}[{j}][0] + {a}[{j}][1] * 3 + {a}[{j}][2] * 5)'}[ek]
        return (f'{{ unsigned long s_ = 0; for (unsigned long {j} = 0; {j} < {n}; {j}++) '
                f's_ = s_ * 3 + (unsigned long){term}; pu(s_); }}')

    def elem_t(self, ek):
        return {'row': 'int[3]'}.get(ek, ek)

    def vla(self, ctx, out, ind, lim=40):
        r = self.r
        ek = r.choice(self.ELEMS)
        a = self.fresh('a')
        lim = lim if self.p(0.95) else 4000
        salt = r.randint(0, 99)
        if ek in ('int', 'int *', 'row') and self.p(0.3) and not ctx.get('nodecl'):
            # several declarators: an object declared earlier in the same declaration names the bound
            k = self.fresh('k')
            v = r.randint(1, 9)
            ctx['env'][-1].append((k, 'int', v, v))
            b = self.bound(ctx['env'], lim)
            d = {'int': f'{a}[{b}]', 'int *': f'*{a}[{b}]', 'row': f'{a}[{b}][3]'}[ek]
            out.append(f'{ind}int {k} = {v}, {d}, {k}x = {k} + 1;')
            ctx['env'][-1].append((k + 'x', 'int', v + 1, v + 1))
        else:
            out.append(ind + self.decl_type(ek, a, self.bound(ctx['env'], lim)))
        out.append(ind + self.fill(ek, a, salt))
        out.append(f'{ind}pu(sizeof {a}); pu(sizeof {a} / sizeof {a}[0]); pu(sizeof({a}[0]));')
        out.append(f'{ind}pi((char *)&{a}[sizeof {a} / sizeof {a}[0] - 1] - (char *){a}); '
                   f'pu((unsigned long){a} % _Alignof({self.elem_t(ek)}));')
        out.append(ind + self.show(ek, a))
        ctx['vlas'].append((a, ek))
        return a, ek

    @staticmethod
    def enter(ctx, scope=()):
        ctx['env'].append(list(scope))
        return len(ctx['vlas']), len(ctx['late'])

    @staticmethod
    def leave(ctx, mark):
        del ctx['vlas'][mark[0]:]
        del ctx['late'][mark[1]:]
        ctx['env'].pop()

    def block(self, ctx, out, ind, depth):
        """A compound statement."""
        out.append(ind + '{')
        m = self.enter(ctx)
        for _ in range(self.r.randint(1, 4 if depth > 0 else 2)):
            self.stmt(ctx, out, ind + '  ', depth)
        self.leave(ctx, m)
        out.append(ind + '}')

    def recheck(self, ctx, out, ind):
        for a, ek in ctx['vlas'][-3:]:
            out.append(ind + self.show(ek, a))

    def ivar(self, ctx, out, ind, name=None):
        r = self.r
        ty = r.choice([t for t, _, _ in INTS] + ['S16'])
        L, H = rng(T.get(ty, (16, True)))
        v = r.randint(max(L, -60), min(H, 60)) if self.p(0.85) else r.choice([H, max(L, -1000), min(H, 1000)])
        name = name or self.fresh('n')
        out.append(f'{ind}{ty} {name} = {v}{"ULL" if v >= 1 << 63 else ""};')
        ctx['env'][-1].append((name, ty, v, v))

    def stmt(self, ctx, out, ind, depth):
        r = self.r
        k = r.randrange(16) if depth > 0 else r.choice([0, 1, 1, 2, 3])
        alloca = self.alloca
        if k == 0:
            # an integer object, sometimes hiding an outer one (the bound must use the innermost)
            vis = self.visible(ctx['env'])
            self.ivar(ctx, out, ind, r.choice(vis)[0] if vis and self.p(0.3) and not ctx['env'][-1] else None)
        elif k in (1, 2, 3):
            self.alloc(ctx, out, ind)
        elif k == 4:
            self.block(ctx, out, ind, depth - 1)
            self.recheck(ctx, out, ind)
        elif k == 5:
            # a for loop; its index sometimes hides an outer name
            vis = [v for v in self.visible(ctx['env']) if v[1] == 'int']
            i = vis[0][0] if vis and self.p(0.3) else self.fresh('i')
            n = r.randint(1, 4)
            out.append(f'{ind}for (int {i} = 0; {i} < {n}; {i}++) {{')
            m = self.enter(ctx, [(i, 'int', 0, n - 1)])
            loop = ctx['loop']
            ctx['loop'] = True
            ctx['frozen'].append(i)
            self.block(ctx, out, ind + '  ', depth - 1)
            if self.p(0.5):
                out.append(f'{ind}  if ({i} == {r.randint(0, n)}) {r.choice(["continue", "break"])};')
                self.block(ctx, out, ind + '  ', depth - 1)
            ctx['frozen'].pop()
            ctx['loop'] = loop
            self.leave(ctx, m)
            out.append(ind + '}')
            self.recheck(ctx, out, ind)
        elif k == 6:
            # while / do-while with continue and break out of an array's scope
            c = self.fresh('c')
            n = r.randint(1, 4)
            out.append(f'{ind}{{ int {c} = 0;')
            m = self.enter(ctx, [(c, 'int', 0, n)])
            loop = ctx['loop']
            ctx['loop'] = True
            ctx['frozen'].append(c)
            if self.p(0.5):
                out.append(f'{ind}  while ({c} < {n}) {{ {c}++;')
                self.block(ctx, out, ind + '    ', depth - 1)
                out.append(f'{ind}    if ({c} & 1) continue;')
                self.block(ctx, out, ind + '    ', depth - 1)
                out.append(f'{ind}  }}')
            else:
                out.append(f'{ind}  do {{ {c}++;')
                self.block(ctx, out, ind + '    ', depth - 1)
                out.append(f'{ind}    if ({c} == {r.randint(1, n)}) {r.choice(["continue", "break"])};')
                self.block(ctx, out, ind + '    ', depth - 1)
                out.append(f'{ind}  }} while ({c} < {n});')
            ctx['frozen'].pop()
            ctx['loop'] = loop
            self.leave(ctx, m)
            out.append(f'{ind}  pi({c}); }}')
            self.recheck(ctx, out, ind)
        elif k == 7:
            # a backward goto to before an array's declaration in the same block
            c, L = self.fresh('c'), self.fresh('L')
            n = r.randint(1, 4)
            out.append(f'{ind}{{ int {c} = 0;')
            out.append(f'{ind}{L}: ;')
            m = self.enter(ctx, [(c, 'int', 0, n - 1)])
            ctx['frozen'].append(c)
            self.alloc(ctx, out, ind + '  ')
            if self.p(0.5):
                self.stmt(ctx, out, ind + '  ', depth - 1)
            out.append(f'{ind}  if (++{c} < {n}) goto {L};')
            ctx['frozen'].pop()
            self.leave(ctx, m)
            out.append(f'{ind}  pi({c}); }}')
            self.recheck(ctx, out, ind)
        elif k == 8:
            # a forward goto out of nested scopes
            L = self.fresh('L')
            v = self.fresh('g')
            out.append(f'{ind}{{ int {v} = {r.randint(0, 3)};')
            out.append(f'{ind}  {{')
            m = self.enter(ctx, [(v, 'int', 0, 3)])
            self.block(ctx, out, ind + '    ', depth - 1)
            out.append(f'{ind}    if ({v} >= {r.randint(0, 3)}) goto {L};')
            self.block(ctx, out, ind + '    ', depth - 1)
            self.leave(ctx, m)
            out.append(f'{ind}  }}')
            out.append(f'{ind}  pi(-1);')
            out.append(f'{ind}{L}: pi({v}); }}')
            self.recheck(ctx, out, ind)
        elif k == 9:
            # switch: arrays in case blocks and before the switch
            v = self.fresh('s')
            out.append(f'{ind}{{ int {v} = {r.randint(0, 3)};')
            m = self.enter(ctx, [(v, 'int', 0, 3)])
            out.append(f'{ind}  switch ({v}) {{')
            for cs in r.sample(range(4), r.randint(1, 3)):
                out.append(f'{ind}  case {cs}:')
                self.block(ctx, out, ind + '    ', depth - 1)
                out.append(f'{ind}    {r.choice(["break;", "/* fallthrough */"])}')
            out.append(f'{ind}  default: pi(99);')
            out.append(f'{ind}  }}')
            self.leave(ctx, m)
            out.append(f'{ind}}}')
            self.recheck(ctx, out, ind)
        elif k == 10:
            # a statement expression that allocates and yields a value
            se = []
            m = self.enter(ctx)
            ctx['nodecl'] = True
            a, ek = self.alloc(ctx, se, '')
            ctx['nodecl'] = False
            self.leave(ctx, m)
            val = self.first(ek, a)
            # in a local's initialiser: the head lifts statement expressions there, not in call arguments (idea#809)
            v = self.fresh('e')
            out.append(f'{ind}{{ long {v} = ({{ {" ".join(se)} {val}; }}); pi({v}); }}')
            self.recheck(ctx, out, ind)
        elif k == 11 and ctx['vlas']:
            # mutate a live array, then read it back after a call that allocates
            a, ek = r.choice(ctx['vlas'])
            out.append(f'{ind}{self.fill(ek, a, r.randint(0, 99))}')
            out.append(f'{ind}pi({self.helper_call(ctx)});')
            out.append(ind + self.show(ek, a))
        elif k == 12:
            out.append(f'{ind}pi({self.helper_call(ctx)});')
            self.recheck(ctx, out, ind)
        elif k == 13 and ctx['ret'] is not None:
            # an early return from inside the scopes
            out.append(f'{ind}if ({self.cond(ctx)}) {self.ret(ctx)}')
        elif k == 14:
            # change an object a bound read: the arrays keep their length
            vis = [v for v in ctx['env'][-1] if v[1] in T and T[v[1]][0] >= 16 and v[0] not in ctx['frozen']]
            if vis:
                n, ty, lo, hi = r.choice(vis)
                nv = r.randint(0, 40)
                out.append(f'{ind}{n} = {nv};')
                scope = ctx['env'][-1]
                for i, v in enumerate(scope):
                    if v[0] == n:
                        scope[i] = (n, ty, min(lo, nv), max(hi, nv))
                for a, ek in ctx['vlas'][-2:]:
                    out.append(f'{ind}pu(sizeof {a});')
        elif k == 15 and ctx['loop'] and depth > 0:
            out.append(f'{ind}if ({self.cond(ctx)}) {r.choice(["continue", "break"])};')
        else:
            self.alloc(ctx, out, ind)

    def cond(self, ctx):
        vis = [v for v in self.visible(ctx['env']) if v[1] == 'int']
        if vis and self.p(0.7):
            n, _, lo, hi = self.r.choice(vis)
            return f'{n} == {self.r.randint(lo, hi) if hi - lo < 100 else lo}'
        return f'calls % {self.r.randint(2, 5)} == 0'

    def first(self, ek, a):
        return {'struct P': f'{a}[0].x', 'int *': f'(int)({a}[0] - gtab)', 'row': f'{a}[0][1]',
                'double': f'(int)({a}[0] * 4)', 'unsigned long long': f'(int)({a}[0] & 255)'}.get(ek, f'{a}[0]')

    def ret(self, ctx):
        rt = ctx['ret']
        sz = f'(long)sizeof {ctx["vlas"][-1][0]}' if ctx['vlas'] and not self.alloca else '0L'
        v = f'{self.first(ctx["vlas"][-1][1], ctx["vlas"][-1][0])} + {sz}' if ctx['vlas'] else f'{self.r.randint(0, 9)}'
        if rt == 'void':
            return f'{{ pi({v}); return; }}'
        if rt == 'struct R':
            return f'{{ struct R r_ = {{ {v}, calls }}; return r_; }}'
        if rt == 'double':
            return f'return ({v}) * 0.5;'
        return f'return ({rt})({v});'

    # ---------- allocation sites ----------
    def alloc(self, ctx, out, ind):
        if not self.alloca:
            return self.vla(ctx, out, ind)
        r = self.r
        ek = r.choice([e for e in self.ELEMS if e != 'row'])
        a = self.fresh('p')
        n = self.fresh('m')
        b = self.bound(ctx['env'], 40 if self.p(0.95) else 4000)
        et = ek
        k = r.randrange(6)
        if k == 0:
            out.append(f'{ind}unsigned long {n} = {b}; {et} *{a} = __builtin_alloca({n} * sizeof *{a});')
        elif k == 1:
            out.append(f'{ind}unsigned long {n} = {b}; {et} *{a} = ({et} *)__builtin_alloca(sizeof({et}) * {n});')
        elif k == 2:
            # as a call argument
            out.append(f'{ind}unsigned long {n} = {b}; {et} *{a} = ({et} *)pass(__builtin_alloca({n} * sizeof({et})));')
        elif k == 3:
            # inside a statement expression: the block lives until the function returns
            out.append(f'{ind}unsigned long {n} = {b}; {et} *{a} = ({{ void *t_ = __builtin_alloca({n} * sizeof({et})); '
                       f'calls++; ({et} *)t_; }});')
        elif k == 4:
            # the size comes from a call to a function that allocates itself
            out.append(f'{ind}unsigned long {n} = (unsigned long)(sz(({b}) * 7) / 7); {et} *{a} = '
                       f'__builtin_alloca({n} * sizeof({et}));')
        else:
            # several blocks in a loop, all alive until the function returns
            ps = self.fresh('ps')
            m = r.randint(2, 6)
            out.append(f'{ind}{et} *{ps}[{m}]; unsigned long {n} = {b};')
            out.append(f'{ind}for (int q_ = 0; q_ < {m}; q_++) {{ {ps}[q_] = __builtin_alloca(({n} + q_) * sizeof({et})); '
                       f'{self.fill(ek, ps + "[q_]", "q_", f"{n} + q_")} }}')
            out.append(f'{ind}{et} *{a} = {ps}[{m - 1}]; {n} += {m - 1};')
            ctx['late'].append(f'for (int q_ = 0; q_ < {m}; q_++) ' + self.show(ek, f'{ps}[q_]', f'{n} - {m - 1} + q_'))
        out.append(f'{ind}{self.fill(ek, a, r.randint(0, 99), n)}')
        out.append(f'{ind}pu((unsigned long){a} % 16); pi((char *)&{a}[{n} - 1] - (char *){a});')
        out.append(ind + self.show(ek, a, n))
        ctx['vlas'].append((a, ek))
        ctx['late'].append(self.show(ek, a, n))
        self.sizes[a] = n
        return a, ek

    def helper_call(self, ctx):
        r = self.r
        if not self.helpers:
            return 'calls'
        f = r.choice(self.helpers)
        return f'{f}({r.randint(-20, 20)}, {r.randint(0, 3)})'

    # ---------- functions and program ----------
    def function(self, name, rt, depth):
        r = self.r
        params = [('x', 'int', -20, 20), ('d', 'int', 0, 3)]
        ctx = {'env': [list(params)], 'vlas': [], 'loop': False, 'ret': rt, 'late': [], 'frozen': []}
        out = []
        for _ in range(r.randint(2, 5)):
            self.stmt(ctx, out, '  ', depth)
        if self.alloca and ctx['late']:
            # every block allocated by this call is still alive
            out += ['  ' + x for x in ctx['late']]
        if rt == 'void':
            out.append('  pi(calls);')
        else:
            out.append('  ' + self.ret(ctx))
        return f'static {rt} {name}(int x, int d) {{\n  calls++;\n' + '\n'.join(out) + '\n}'

    def program(self):
        g, r = self.g, self.r
        self.sizes = {}
        g.decls.append('struct P { int x; char c; long y; };\nstruct R { long v; int c; };\ntypedef short S16;\n'
                       'static int gtab[8];\nextern void *memset(void *, int, unsigned long);\n'
                       'static void *pass(void *p) { calls++; return p; }')
        if self.alloca:
            g.decls.append('static unsigned long sz(unsigned long n) { unsigned char *b = __builtin_alloca(n + 1); '
                           'memset(b, 1, n + 1); unsigned long s = 0; for (unsigned long i = 0; i <= n; i++) s += b[i]; '
                           'return s - 1; }')
        # helpers that allocate, called from inside other functions' scopes (they must not clobber the caller)
        self.helpers = []
        for i in range(r.randint(1, 2)):
            h = self.fresh('h')
            g.decls.append(self.function(h, 'long', 1))
            self.helpers.append(h)
        # a recursive function: its arrays survive the nested calls
        rec = self.fresh('rec')
        el = 'long' if self.p(0.5) else 'int'
        if self.alloca:
            body = (f'  {el} *a = __builtin_alloca((unsigned long)(n % 7 + d + 1) * sizeof({el}));\n'
                    f'  for (int j = 0; j <= n % 7 + d; j++) a[j] = ({el})(j * 3 + n + d);\n')
            sumn = 'n % 7 + d'
        else:
            body = (f'  {el} a[n % 7UL + d + 1];\n'
                    f'  for (unsigned long j = 0; j < sizeof a / sizeof a[0]; j++) a[j] = ({el})(j * 3 + n + d);\n')
            sumn = '(int)(sizeof a / sizeof a[0]) - 1'
        g.decls.append(f'static unsigned long {rec}(int d, int n) {{\n  calls++;\n{body}'
                       f'  unsigned long s = 0;\n  if (d > 0) {{ s += {rec}(d - 1, n * 3 + d); '
                       f'if (d % 2 == 0) {{ s += {rec}(d - 2 < 0 ? 0 : d - 2, n + 1); }} }}\n'
                       f'  if (n % 5 == {r.randint(0, 4)}) return s + a[0];\n'
                       f'  for (int j = 0; j <= {sumn}; j++) s = s * 3 + a[j];\n  return s;\n}}')
        # a churn function: 64 KiB per call, called far more often than an unrestored 8 MiB arena allows
        ch = self.fresh('churn')
        if self.alloca:
            g.decls.append(f'static int {ch}(int r) {{\n  long *a = __builtin_alloca(8192 * sizeof(long));\n  a[0] = r;\n'
                           f'  if (r & 1) return (int)a[0];\n  for (int i = 0; i < 3; i++) {{ int *b = __builtin_alloca(4096); '
                           f'b[0] = r + i; if (r % 3 == i) return b[0]; }}\n  return 2;\n}}')
        else:
            g.decls.append(f'static int {ch}(int r) {{\n  int n = 8192 + r % 3;\n  long a[n];\n  a[0] = r;\n'
                           f'  if (r & 1) return (int)a[0];\n  for (int i = 0; i < 3; i++) {{ int b[1024 + i]; b[0] = r + i; '
                           f'if (r % 3 == i) return b[0]; }}\n  {{ char c[n]; c[0] = 1; if (r % 4 == 0) return c[0]; }}\n'
                           f'  return 2;\n}}')
        names = []
        for i in range(r.randint(2, 4)):
            rt = r.choice(['int', 'long', 'void', 'struct R', 'double', 'unsigned char'])
            f = self.fresh('f')
            g.decls.append(self.function(f, rt, 2))
            names.append((f, rt))
        if self.rare:
            g.decls.append(self.rare_form())
        body = g.body
        for f, rt in names:
            for _ in range(r.randint(1, 3)):
                call = f'{f}({r.randint(-20, 20)}, {r.randint(0, 3)})'
                body.append({'void': f'  {call};', 'struct R': f'  {{ struct R v_ = {call}; pi(v_.v); pi(v_.c); }}',
                             'double': f'  pd({call});'}.get(rt, f'  pi((long){call});'))
        body.append(f'  pu({rec}({r.randint(0, 5)}, {r.randint(0, 30)}));')
        body.append(f'  {{ long t_ = 0; for (int r_ = 0; r_ < 300; r_++) t_ += {ch}(r_); pi(t_); }}')
        # main allocates too
        ctx = {'env': [[]], 'vlas': [], 'loop': False, 'ret': None, 'late': [], 'frozen': []}
        out = []
        for _ in range(r.randint(1, 3)):
            self.stmt(ctx, out, '  ', 1)
        body += out
        if self.alloca:
            body += ['  ' + x for x in ctx['late']]
        if self.rare:
            body.append('  pi(rare_(3));')

    def rare_form(self):
        """A form cfront rejects (fail-closed), or one it may accept and gcc then judges."""
        r = self.r
        return r.choice([
            'static int rare_(int n) { int a[n][n]; a[n - 1][n - 1] = 4; return a[n - 1][n - 1]; }',
            'static int rare_(int n) { int a[n]; int (*q)[n] = &a; (*q)[0] = 5; return a[0]; }',
            'static int rare_(int n) { typedef int TV[n + 1]; TV a; a[n] = 6; return a[n] + (int)sizeof(TV); }',
            'static int rare_(int n) { int a[gtab[0] + n]; a[0] = 7; return a[0]; }',
            'static int rare_(int n) { int a[(int)(n * 1.5)]; a[0] = 8; return a[0]; }',
            'static int rare_(int n) { static int s_ = 2; int a[s_ + n]; a[0] = 9; return a[0]; }',
            'static int rare_(int n) { int a[n]; char *p = __builtin_alloca(4); a[0] = p[0] = 1; return a[0] + p[0]; }',
            'static int rare_(int n) { int a[(n + 1) * 2]; a[2 * n + 1] = 3; return a[2 * n + 1] + (int)sizeof a; }',
            'static int rare_(int n) { return (int)sizeof(int[n + 2]); }',
            'static int rare_(int n) { enum { K_ = 2 }; int a[K_ + n]; a[0] = 4; return (int)sizeof a; }',
            'static int vp_(int n, int a[n]) { return a[n - 1] + (int)sizeof a; }\n'
            'static int rare_(int n) { int b[3] = { 1, 2, 3 }; return vp_(n, b); }',
            'static int rare_(int n) { int a[n + 1]; int *q = a; q[n] = 3; return a[n] + (int)(sizeof (a) / sizeof *a); }',
            'static int rare_(int n) { unsigned char u = 200; int a[u - 190 + n]; a[0] = 1; return (int)sizeof a; }',
        ])

if __name__ == '__main__':
    seed = int(sys.argv[1])
    fam = sys.argv[2] if len(sys.argv) > 2 else FAMILIES[seed % len(FAMILIES)]
    sys.stdout.write(G(seed).program(fam))
