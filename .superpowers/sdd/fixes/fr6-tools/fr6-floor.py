#!/usr/bin/env python3
"""fr6-floor.py [KIND]: fixes-fr6 (fr5-tools/floor.py with M7's median format) from
logs/ab-fr6-KIND-{aa,ab}-<i>-*.log, KIND floor (fr6-ab-floor.sh, the default) or floorp
(fr6-ab-floor-restart.sh).
Per case, each run's delta (the head's median against the base's, as the harness prints it), the
means of the A/A and A/B runs, D = mean(A/B) - mean(A/A), its standard error from the two samples
(sqrt(s_AB^2/n_AB + s_AA^2/n_AA), sample standard deviations) and the brief's verdict: D <= +0.1%
within the bar; D > +0.1% and D > 2 SE a regression; otherwise unresolved. Then each side's
median per run, which shows how far one commit's count moves between runs, and whether the two
clusters of each run had equal page and statistics digests."""
import glob, math, os, re, statistics as st, sys

kind = sys.argv[1] if len(sys.argv) > 1 else 'floor'
logs = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'logs')
what = {17: 'EXPLAIN', 23: 'DDL, control', 25: 'DDL', 28: 'snippet, short titles'}
here = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..')
full = [l.rstrip('\n') for l in open(os.path.join(here, 'fr3-ab-highlight-cases.txt'))]
# a case of another workload (phase 2h: any case an A/B put over the bar) is named by its file and line
others = [(k, [l.rstrip('\n') for l in open(os.path.join(here, f))]) for k, f in
          (('mixed', 'fr3-ab-mixed-cases.txt'), ('i12', 'fr6-ab-i12-cases.txt'), ('cjkpg', 'fr6-ab-cjk-cases.txt'))]


def case_name(stmt):
    if stmt in full:
        k = full.index(stmt) + 1
        return f'{k} ({what.get(k, "")})'
    for kind, lines in others:
        if stmt in lines:
            return f'{kind} {lines.index(stmt) + 1}'
    return stmt[:50]
names = {}
med = re.compile(r'^# median case (\d+) instructions: base \S+?=\w+ (\S+)M \[[^\]]+\], head \S+?=(\w+) (\S+)M \[[^\]]+\], head vs base ([-+][\d.]+)%; results (\w+)')
runs = {}
for f in glob.glob(os.path.join(logs, f'ab-fr6-{kind}-*-*-*.log')):
    m = re.match(rf'ab-fr6-{kind}-(aa|ab)-(\d+)-', os.path.basename(f))
    text = open(f, errors='replace').read()
    for n, stmt in re.findall(r'^# case (\d+): (.*)$', text, re.M):
        names[n] = case_name(stmt)
    r = {'file': os.path.basename(f), 'cases': {}, 'digests': dict(re.findall(r'^# digests (\w+): (.*?)\s*$', text, re.M)),
         'heads': dict(re.findall(r'^# (\w+)=(\w+): ', text, re.M))}
    for l in text.splitlines():
        g = med.match(l)
        if g:
            r['cases'][g.group(1)] = (float(g.group(2)), float(g.group(4)), float(g.group(5)), g.group(6))
            r['head'] = g.group(3)
    if r['cases']:
        runs[(m.group(1), int(m.group(2)))] = r
order = sorted(runs, key=lambda k: (k[1], k[0]))
print('runs: ' + ', '.join(f'{k}-{i}' for k, i in order))
print()
print('| Case | A/A deltas | A/B deltas | mean A/A | mean A/B | D | SE | D/SE | verdict |')
print('|---|---|---|---|---|---|---|---|---|')
for c in sorted(names):
    aa = [runs[k]['cases'][c][2] for k in order if k[0] == 'aa' and c in runs[k]['cases']]
    ab = [runs[k]['cases'][c][2] for k in order if k[0] == 'ab' and c in runs[k]['cases']]
    if len(aa) < 2 or len(ab) < 2:
        print(f'| {names[c]} | {aa} | {ab} | - | - | - | - | - | too few runs |')
        continue
    d = st.mean(ab) - st.mean(aa)
    se = math.sqrt(st.variance(ab) / len(ab) + st.variance(aa) / len(aa))
    verdict = 'within the bar' if d <= 0.1 else ('regression' if d > 2 * se else 'unresolved')
    fmt = lambda xs: ', '.join(f'{x:+.3f}%' for x in xs)
    print(f'| {names[c]} | {fmt(aa)} | {fmt(ab)} | {st.mean(aa):+.3f}% | {st.mean(ab):+.3f}% | {d:+.3f}% | {se:.3f}% | {d / se if se else float("inf"):+.2f} | {verdict} |')
print()
print('Each side\'s median per run (M instructions; base is 98eb1cb in every run, head is 98eb1cb in A/A and the A/B head in A/B):')
print()
print('| Case | ' + ' | '.join(f'{k}-{i}' for k, i in order) + ' | spread of 98eb1cb (max/min - 1) |')
print('|---' * (len(order) + 2) + '|')
for c in sorted(names):
    cells, same = [], []
    for k in order:
        b, h, _, res = runs[k]['cases'].get(c, (None, None, None, None))
        cells.append(f'{b:.2f} / {h:.2f}' if b else '-')
        if b:
            same.append(b)
            if k[0] == 'aa':
                same.append(h)
    print(f'| {names[c]} | ' + ' | '.join(cells) + f' | {(max(same) / min(same) - 1) * 100:.3f}% over {len(same)} builds |')
print()
for k in order:
    r = runs[k]
    dg = r['digests']
    eq = 'equal' if len(dg) == 2 and len(set(dg.values())) == 1 else 'DIFFER'
    res = 'equal' if all(v[3] == 'equal' for v in r['cases'].values()) else 'DIFFER'
    print(f"{k[0]}-{k[1]}: {r['file']}; results {res}; cluster digests {eq}: " + '; '.join(f'{n} {v}' for n, v in sorted(dg.items())))
