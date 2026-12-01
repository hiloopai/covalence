"""idea870 (worker#1486): differential of gen.py programs, gcc -O0 as the only oracle.
usage: [CFRONT=BIN] [GDIFF_OUT=DIR] python3 -I gdiff.py WORKTREE LO:HI OUT.jsonl [--jobs N] [--family F] [--gen FILE]
Per seed (GDIFF_OUT/<N>/, default ./gseeds next to this script): gen.py -> p.c; gcc -O0 with UBSan + float-cast-overflow must run clean
and print what plain gcc -O0 prints (ref, built with cerb-prelude.h as Clang reads it); clang-json.sh p.c -> x.json;
cfront ail -> x.sexp; frozen ccomp; run; compare with ref (status, exit, stdout). Programs print every value, so the first
differing line names the statement (`first_diff`, `gcc`, `cfront`)."""
import json, os, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

E = Path(__import__('os').environ['CFRONT_EVAL_ROOT'])
sys.path.insert(0, str(E / 'lib'))
import runexe  # noqa: E402

ROOT = Path(sys.argv[1]).resolve()
HERE = Path(__file__).resolve().parent
SEEDS = Path(os.environ.get('GDIFF_OUT', HERE / 'gseeds'))  # per-seed artifacts
FAM = sys.argv[sys.argv.index('--family') + 1] if '--family' in sys.argv else None
GEN = sys.argv[sys.argv.index('--gen') + 1] if '--gen' in sys.argv else 'gen.py'  # gen_aligned.py: idea876
PRE = ['-include', str(E / 'lib/cerb-prelude.h')]
GCC = ['gcc', '-x', 'c', '-std=gnu11', '-w', '-O0']
SAN = ['-fsanitize=undefined,float-cast-overflow', '-fno-sanitize-recover=all']


def sh(args, out=None, timeout=300, env=None):
    try:
        r = subprocess.run(['nice', '-n', '19', *map(str, args)], stdin=subprocess.DEVNULL,
                           stdout=out or subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout, env=env)
        return r.returncode, (r.stdout if out is None else b''), r.stderr.decode(errors='replace')
    except subprocess.TimeoutExpired:
        return 'timeout', b'', 'timeout'


def sig(r):
    return [r['status'], r['exit'], r['signal'], r['stdout_sha256']]


def one(seed):
    d = SEEDS / str(seed)
    d.mkdir(parents=True, exist_ok=True)
    c = d / 'p.c'
    args = [sys.executable, '-I', HERE / GEN, seed] + ([FAM] if FAM else [])
    with open(c, 'wb') as f:
        rc, _, err = sh(args, out=f)
    fam = FAM or ('aligned' if GEN == 'gen_aligned.py' else ['complex', 'vector', 'packed', 'bitfield', 'gnu'][seed % 5])
    row = {'seed': seed, 'family': fam}
    if rc != 0:
        return dict(row, stage='filtered', fate='gen failed', diag=err[-200:])
    rc, _, err = sh(GCC + SAN + PRE + ['-o', d / 'san.out', c, '-lm'])
    if rc != 0:
        return dict(row, stage='filtered', fate='gcc compile error', diag=err[-200:])
    x = runexe.run([str(d / 'san.out')], 10)
    (d / 'san.out').unlink(missing_ok=True)
    if x['status'] != 'ok' or 'runtime error' in x['stderr_head']:
        return dict(row, stage='filtered', fate='ubsan', diag=x['stderr_head'][:200])
    sh(GCC + PRE + ['-o', d / 'gcc.out', c, '-lm'])
    ref = runexe.run([str(d / 'gcc.out')], 10)
    if sig(ref) != sig(x):
        return dict(row, stage='filtered', fate='sanitized build differs')
    with open(d / 'x.json', 'wb') as f:
        rc, _, err = sh([E / 'clang-json.sh', c], out=f)
    if rc != 0:
        return dict(row, stage='clang', diag=err[-300:])
    with open(d / 'x.sexp', 'wb') as f:
        rc, _, err = sh([os.environ.get('CFRONT', ROOT / '.lake/build/bin/cfront'), 'ail', d / 'x.json'], out=f)
    if rc != 0:
        return dict(row, stage='cfront', diag=err.strip().splitlines()[-1][-300:] if err.strip() else str(rc))
    env = dict(os.environ, CCOMP_AIL_CACHE=str(E / 'cache/ccomp-ail'))
    (d / 'cf.out').unlink(missing_ok=True)
    rc, _, err = sh([E / 'tools/ccomp/ccomp', '--ail-from-oracle', '--runtime', E / 'tools/ccomp/runtime', '-o',
                     d / 'cf.out', d / 'x.sexp'], env=env, timeout=600)
    if rc != 0:
        return dict(row, stage='ccomp', diag=err[-300:])
    r = runexe.run([str(d / 'cf.out')], 20)
    st = 'pass' if sig(r) == sig(ref) else 'wrong_vs_gcc'
    if st != 'pass':
        a, b = ref['stdout_head'].splitlines(), r['stdout_head'].splitlines()
        i = next((i for i, (p, q) in enumerate(zip(a, b)) if p != q), min(len(a), len(b)))
        row.update(first_diff=i, gcc=a[i] if i < len(a) else '<eof>', cfront=b[i] if i < len(b) else '<eof>',
                   run=sig(r)[:3])
    return dict(row, stage=st)


def main():
    lo, hi = map(int, sys.argv[2].split(':'))
    jobs = int(sys.argv[sys.argv.index('--jobs') + 1]) if '--jobs' in sys.argv else 4
    SEEDS.mkdir(parents=True, exist_ok=True)
    with open(sys.argv[3], 'w') as f, ThreadPoolExecutor(jobs) as ex:
        for r in ex.map(one, range(lo, hi)):
            f.write(json.dumps(r) + '\n')
            f.flush()
            print(r['stage'], r['seed'], r['family'], r.get('fate') or r.get('diag', '')[:150], flush=True)


if __name__ == '__main__':
    main()
