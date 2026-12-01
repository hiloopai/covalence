"""Stage histogram of gdiff.py outputs: python3 -I ghist.py OUT.jsonl..."""
import json, re, sys, collections
c = collections.Counter(); fam = collections.Counter()
for p in sys.argv[1:]:
    for l in open(p):
        r = json.loads(l)
        d = re.sub(r'^.*?x\.json: ', '', r.get('diag') or r.get('fate') or '')
        d = re.sub(r'0x[0-9a-f]+|\d+', 'N', d)[:100] if r['stage'] in ('cfront', 'ccomp', 'clang', 'filtered') else ''
        c[(r['stage'], d)] += 1
        fam[(r['family'], r['stage'] if r['stage'] in ('pass', 'wrong_vs_gcc', 'filtered') else 'reject')] += 1
for k, v in c.most_common(): print(f'{v:4} {k[0]}: {k[1]}')
print(dict(sorted(fam.items())))
