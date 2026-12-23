#!/usr/bin/env python3
"""abtable.py KIND [BASE...]: the fixes-fr4 A/B medians of logs/ab-fr4-KIND-<base>-<run>-*.log as a markdown
table, one row per case: the head's change against each base and run (RUNS, default `final`), and
the base and head medians of the first column (bases 98eb1cb and ba57177 unless named). A median line reads `# median CASE B vs A: instructions
<A> [..] vs <B> [..] (<B against A>); results equal` (the harness prints A first)."""
import glob, os, re, sys

kind = sys.argv[1]
logs = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'logs')
line = re.compile(r'^# median (.+?) head vs base: (?:instructions|phase_instructions|\w+) (\S+) \[([^\]]+)\] vs (\S+) \[([^\]]+)\] \(([-+][\d.]+)%\)(?:; results (\w+))?')
cols, rows, order, files = [], {}, [], []
for base in sys.argv[2:] or ('98eb1cb', 'ba57177'):
    for run in os.environ.get('RUNS', 'final').split():
        found = sorted(glob.glob(os.path.join(logs, f'ab-fr4-{kind}-{base}-{run}-*.log')))
        if not found:
            continue
        col = f'{base} run {run}'
        cols.append(col)
        head = next((m.group(1) for m in map(re.compile(r'^# .*?head=(\w+)').match, open(found[-1], encoding='utf-8', errors='replace')) if m), '?')
        files.append(f'{os.path.basename(found[-1])} (head {head})')
        for l in open(found[-1], encoding='utf-8', errors='replace'):
            m = line.match(l)
            if not m:
                continue
            case = m.group(1)
            if case not in rows:
                rows[case] = {}
                order.append(case)
            rows[case][col] = m.groups()[1:]
print('logs: ' + ', '.join(files))
print()
print('| Case | ' + ' | '.join(cols) + ' | base, head (first column) |')
print('|---' * (len(cols) + 2) + '|')
worst = (-1e9, None)
for case in order:
    cells = []
    for c in cols:
        g = rows[case].get(c)
        if not g:
            cells.append('-')
            continue
        a, b = (float(re.sub('[A-Za-z]', '', x)) for x in (g[0], g[2]))
        ch = (b - a) / a * 100
        if c.startswith(cols[0].split()[0]) and ch > worst[0]:
            worst = (ch, f'{case}, {c}')
        cells.append(f'{ch:+.3f}%' + ('' if g[5] in ('equal', None) else f' (results {g[5]})'))
    g = rows[case].get(cols[0])
    print(f'| {case} | ' + ' | '.join(cells) + f' | {g[0]} [{g[1]}], {g[2]} [{g[3]}] |' if g else ' | - |')
print()
print(f'largest change against {cols[0].split()[0]}: {worst[0]:+.3f}% ({worst[1]})')
