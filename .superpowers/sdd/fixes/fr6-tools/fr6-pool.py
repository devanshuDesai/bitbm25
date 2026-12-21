#!/usr/bin/env python3
"""fr6-pool.py KIND CASE [HEAD]: fixes-fr6 (fr5-tools/pool.py), a case's floor runs
(logs/ab-fr6-KIND-{aa,ab}-<i>-*.log) read by
build instead of by run. Each side of each run is one build: 98eb1cb's are both sides of an A/A
run and the base of an A/B run, HEAD (default 9095dd3)'s the head of an A/B run. Prints each build's median over
its rounds, then HEAD against 98eb1cb three ways: the mean of the build medians, and of the
build minimums (each with Welch's standard error, builds as the samples), and every round pooled
(the Hodges-Lehmann shift, the median of all pairwise differences, and a Mann-Whitney rank-sum z).
Rounds of one build share its code, so the pooled figures overstate the evidence when builds
differ; the build-level ones do not."""
import glob, math, os, re, statistics as st, sys

kind, case = sys.argv[1], sys.argv[2]
HEADC = sys.argv[3] if len(sys.argv) > 3 else '9095dd3'
logs = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'logs')
builds = {'98eb1cb': [], HEADC: []}
for f in sorted(glob.glob(os.path.join(logs, f'ab-fr6-{kind}-*-*-*.log'))):
    m = re.match(rf'ab-fr6-{kind}-(aa|ab)-(\d+)-', os.path.basename(f))
    rounds = {}
    for l in open(f, errors='replace'):
        if l.startswith('round='):
            kv = dict(x.split('=', 1) for x in l.split())
            if kv['case'] == case:
                rounds.setdefault(kv['variant'], []).append(float(kv['instructions']))
    for side, xs in rounds.items():
        commit = HEADC if (m.group(1), side) == ('ab', 'head') else '98eb1cb'
        builds[commit].append((f'{m.group(1)}-{m.group(2)} {side}', xs))
for commit, bs in builds.items():
    print(f'{commit}: ' + '; '.join(f'{n} {st.median(xs) / 1e6:.3f}M' for n, xs in bs))
a = [st.median(xs) for _, xs in builds['98eb1cb']]
b = [st.median(xs) for _, xs in builds[HEADC]]
d = (st.mean(b) / st.mean(a) - 1) * 100
se = math.sqrt(st.variance(a) / len(a) + st.variance(b) / len(b)) / st.mean(a) * 100
print(f'build medians: {HEADC} {st.mean(b) / 1e6:.3f}M ({len(b)} builds) against 98eb1cb {st.mean(a) / 1e6:.3f}M ({len(a)} builds): {d:+.3f}%, SE {se:.3f}%')
# each build's least round: extra work from waiting (spins, retries) only adds instructions
la = [min(xs) for _, xs in builds['98eb1cb']]
lb = [min(xs) for _, xs in builds[HEADC]]
dl = (st.mean(lb) / st.mean(la) - 1) * 100
sel = math.sqrt(st.variance(la) / len(la) + st.variance(lb) / len(lb)) / st.mean(la) * 100
print(f'build minimums: {HEADC} {st.mean(lb) / 1e6:.3f}M against 98eb1cb {st.mean(la) / 1e6:.3f}M: {dl:+.3f}%, SE {sel:.3f}%')
ra = [x for _, xs in builds['98eb1cb'] for x in xs]
rb = [x for _, xs in builds[HEADC] for x in xs]
hl = st.median(y - x for x in ra for y in rb) / st.median(ra) * 100
allv = sorted([(x, 0) for x in ra] + [(y, 1) for y in rb])
ranks, i = {}, 0
while i < len(allv):
    j = i
    while j < len(allv) and allv[j][0] == allv[i][0]:
        j += 1
    for k in range(i, j):
        ranks[k] = (i + j + 1) / 2
    i = j
u = sum(ranks[k] for k, (_, g) in enumerate(allv) if g == 1) - len(rb) * (len(rb) + 1) / 2
mu, sd = len(ra) * len(rb) / 2, math.sqrt(len(ra) * len(rb) * (len(ra) + len(rb) + 1) / 12)
print(f'rounds pooled: {len(rb)} of {HEADC} against {len(ra)} of 98eb1cb; Hodges-Lehmann shift {hl:+.3f}%; rank-sum z {(u - mu) / sd:+.2f}')
