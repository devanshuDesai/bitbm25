#!/usr/bin/env python3
"""fr6-overlap.py RUN|FILE...: fixes-fr6 (fr5-tools/overlap.py): for each A/B log of the runs named
(logs/ab-fr6-*-RUN-*.log), or each log named by path (an M5 log: its window starts at `# load at
start of measuring`), its measuring window (from `# load at start` to the log's last write) and
what else ran in it: the samples of fr6-loadlog.sh ($FR6_D/load.log, default bitbm25-fr6-bench's,
or FR6_LOAD, a kept copy) with a rustc, cargo, check.sh or regress process, and the close logs of this
round and of the write-path worktree (t10-close-*) last written inside it. A window before the first sample, or with no sample inside it (the logger
stopped), is reported as unrecorded."""
import datetime as dt, glob, os, re, sys

here = os.path.dirname(os.path.abspath(__file__))
logs = os.path.join(here, '..', 'logs')
# FR6_D, the exp folder of the runs (fr6-env.sh), holds load.log; FR6_LOAD names a kept copy
# (a torn-down folder's: logs/fr6-load.log for phase 2f, logs/fr6-p2h-load.log for phase 2h)
load = os.environ.get('FR6_LOAD') or os.path.join(os.environ.get('FR6_D', '/Volumes/ExternalData/exp/bitbm25-fr6-bench'), 'load.log')
if not os.path.exists(load):
    load = os.path.join(logs, 'fr6-load.log')  # its copy, kept when the bench folder was torn down
print(f'load record: {load}')
others = glob.glob(os.path.join(logs, 'fr6-close-*')) + \
    glob.glob('/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/t10-close-*')
# a sample: (time, others' rustc, others' cargo, check.sh, regress, this round's rustc + cargo).
# The first format counts every rustc and cargo as another's; the second (from `# loadlog v2`)
# splits them into this round's (the A/B harnesses' builds in the exp folder) and others'.
samples = []
for l in open(load):
    m = re.match(r'(\S+ \S+) rustc=(\d+) cargo=(\d+) check\.sh=(\d+) regress=(\d+)', l)
    if m:
        samples.append((dt.datetime.strptime(m.group(1), '%Y-%m-%d %H:%M:%S'), *map(int, m.groups()[1:]), 0))
        continue
    m = re.match(r'(\S+ \S+) rustc=(\d+)/(\d+) cargo=(\d+)/(\d+)\[[^]]*\] check\.sh=(\d+) regress=\[([^]]*)\]', l)
    if m:
        regress = len([x for x in m.group(7).split('|') if x])
        samples.append((dt.datetime.strptime(m.group(1), '%Y-%m-%d %H:%M:%S'), int(m.group(3)), int(m.group(5)), int(m.group(6)), regress, int(m.group(2)) + int(m.group(4))))
first = samples[0][0] if samples else None
for run in sys.argv[1:]:
    for f in ([run] if os.path.isfile(run) else sorted(glob.glob(os.path.join(logs, f'ab-fr6-*-{run}-*.log')))):
        name = os.path.basename(f)
        stamp = dt.datetime.strptime(re.search(r'-(\d{8}-\d{6})', name).group(1), '%Y%m%d-%H%M%S')
        st = next((re.search(r'load at start(?: of measuring)?: +(\d+):(\d+)', l) for l in open(f, errors='replace') if 'load at start' in l), None)
        if not st:
            print(f'{name}: no measuring window (unfinished?)'); continue
        start = stamp.replace(hour=int(st.group(1)), minute=int(st.group(2)), second=0)
        if start < stamp.replace(second=0):
            start += dt.timedelta(days=1)
        end = dt.datetime.fromtimestamp(os.path.getmtime(f))
        inside = [s for s in samples if start <= s[0] <= end]
        busy = [s for s in inside if any(s[1:5])]
        ours = [s for s in inside if s[5]]
        closes = [os.path.basename(o) for o in others if start <= dt.datetime.fromtimestamp(os.path.getmtime(o)) <= end]
        if first is None or start < first:
            verdict = 'UNRECORDED (before load.log)'
        elif not inside:
            verdict = 'UNRECORDED (no load.log sample in the window)'
        elif busy or closes:
            verdict = 'OVERLAPPED'
        else:
            verdict = 'clean'
        detail = f'{len(inside)} samples, {len(busy)} busy'
        if busy:
            detail += ' (max rustc %d, cargo %d, check.sh %d, regress %d)' % tuple(max(s[i] for s in busy) for i in range(1, 5))
        if ours:
            detail += f'; {len(ours)} with this round\'s own build (its tail before the minute-rounded start)'
        if closes:
            detail += '; written inside: ' + ', '.join(sorted(closes))
        print(f'{name}: {start:%H:%M}-{end:%H:%M:%S} {verdict}: {detail}')
