#!/usr/bin/env python3
"""fr6-efloor.py LOG BASE HEAD: fixes-fr6 phase 2, the engine's floor read from a same-path run
(fr6-bisect.sh with FR6_AA=1: binaries bin-BASE, bin-BASE-aa, bin-HEAD, bin-HEAD-aa, built at one path,
the -aa ones byte-identical copies). Per round and case: A/B = HEAD over BASE, A/A = each copy over its
original. D = mean(A/B) - mean(A/A), SE from the rounds' spread; round 5's bar: D <= +0.1% is within,
D > +0.1% and beyond 2 SE a regression, else unresolved."""
import re, statistics as st, sys

log, base, head = sys.argv[1:4]
runs, names = {}, {}
for l in open(log):
    m = re.match(r'round=(\d+) case=(\d+) bin=(\S+) instructions=(\d+)', l)
    if m:
        runs.setdefault((int(m[2]), m[3]), {})[int(m[1])] = int(m[4])
    m = re.match(r'# median (\d+) \((.*?)\): ', l)
    if m:
        names[int(m[1])] = m[2]
B, Ba, H, Ha = f'bin-{base}', f'bin-{base}-aa', f'bin-{head}', f'bin-{head}-aa'
print(f'log: {log.split("/")[-1]}; base {base}, head {head}; A/A: byte-identical copies at the same path\n')
print('| Case | base | head | head vs base (mean A/B) | mean A/A | D | SE | verdict |')
print('|---|---|---|---|---|---|---|---|')
for n in sorted(names):
    rs = sorted(runs[(n, B)])
    ab = [runs[(n, H)][r] / runs[(n, B)][r] - 1 for r in rs]
    aa = [runs[(n, Ba)][r] / runs[(n, B)][r] - 1 for r in rs] + [runs[(n, Ha)][r] / runs[(n, H)][r] - 1 for r in rs]
    d = st.mean(ab) - st.mean(aa)
    se = (st.variance(ab) / len(ab) + st.variance(aa) / len(aa)) ** 0.5
    v = 'within' if d <= 0.001 else ('regression' if d > 2 * se else 'unresolved')
    mb, mh = st.median(runs[(n, B)].values()), st.median(runs[(n, H)].values())
    print(f'| {names[n]} | {mb / 1e9:.4f}G | {mh / 1e9:.4f}G | {st.mean(ab) * 100:+.3f}% | {st.mean(aa) * 100:+.3f}% | {d * 100:+.3f}% | {se * 100:.3f}% | {v} |')
