#!/usr/bin/env python3
"""fr6-benchrun.py ROUNDS CASEFILE BIN...: fixes-fr6, the bench binaries of fr6-benchbin.sh run in
alternating order (a round runs every binary on every case, the order reversed on even rounds), as
bench/analysis_ab/ab.sh runs its two sides; the corpora are $AB_DIR/corpus-<name>.txt (default
/Volumes/ExternalData/exp/bitbm25-fr6-bench/ab-analysis). Prints a line per run and then, per case,
each binary's median, range and change against the first binary, and whether every result digest
agrees. CASEFILE holds ab.sh's case lines (`#` lines skipped)."""
import os, statistics as st, subprocess, sys

rounds, casefile, bins = int(sys.argv[1]), sys.argv[2], sys.argv[3:]
ab = os.environ.get('AB_DIR', '/Volumes/ExternalData/exp/bitbm25-fr6-bench/ab-analysis')
cases = [l.rstrip('\n') for l in open(casefile) if l.strip() and not l.startswith('#')]
got = {}
for r in range(1, rounds + 1):
    order = bins if r % 2 else bins[::-1]
    for n, case in enumerate(cases, 1):
        f = case.split('|')
        for b in order:
            if f[0] == 'highlight':
                q = f[2]
                if q.startswith('@'):
                    q = open(f'{ab}/query-{q[1:]}.txt').read()
                args = [b, 'highlight', f[1], q, f'{ab}/corpus-{f[3]}.txt']
            else:
                args = [b, 'analyze', f[1], f'{ab}/corpus-{f[2]}.txt']
            out = subprocess.run(args, capture_output=True, text=True, check=True).stdout.strip().split('\t')
            ins, res = int(out[-1]), out[3]
            got.setdefault((n, b), []).append((ins, res))
            print(f'round={r} case={n} bin={os.path.basename(b)} instructions={ins} result={res}', flush=True)
for n, case in enumerate(cases, 1):
    base = st.median(x for x, _ in got[(n, bins[0])])
    same = len({res for b in bins for _, res in got[(n, b)]}) == 1
    cells = []
    for b in bins:
        xs = [x for x, _ in got[(n, b)]]
        m = st.median(xs)
        cells.append(f'{os.path.basename(b)} {m / 1e9:.4f}G [{min(xs) / 1e9:.4f}-{max(xs) / 1e9:.4f}] {(m / base - 1) * 100:+.3f}%')
    print(f'# median {n} ({case}): ' + '; '.join(cells) + f'; results {"equal" if same else "DIFFER"}')
