#!/usr/bin/env python3
"""fr6-abtable.py KIND [BASE...]: the fixes-fr6 A/B medians of logs/ab-fr6-KIND-<base>-<run>-*.log as a
markdown table, one row per case: base and head medians, the head's change against the base
(recomputed from the medians), round 5's change on the same case (logs/ab-fr5-KIND-98eb1cb-clean-*,
head e92ef98), and the verdict against round 5's bar (+0.1% against 98eb1cb: at or under it within;
over it, the case goes to the floor measurement, which decides). RUNS (default `clean`) names the
runs; BASE defaults to 98eb1cb. FR5_KIND names round 5's kind where it differs (layout ran as
`layout-C2r-98eb1cb`, stop as `stop-C2h-98eb1cb`, held as `held-C1t-98eb1cb`).

It reads both median formats. M7's (round 6), which names each side:
  # median case N instructions: base A=<sha> <v>M [..], head B=<sha> <v>M [..], head vs base +x%; results equal
  # median N:KEY (TEXT): instructions base A=<sha> <v>G [..], head B=<sha> <v>G [..], head vs base +x%; results equal
and round 5's: `# median CASE head vs base: instructions <A> [..] vs <B> [..] (+x%); results equal`.
An analysis case is named as round 5 named it: TEXT with `|` as `:` and spaces as `_`."""
import glob, os, re, sys
from urllib.parse import unquote

BAR = 0.1
here = os.path.dirname(os.path.abspath(__file__))
logs = os.path.join(here, '..', 'logs')
new = re.compile(r'^# median (.+?):? instructions:? base (\S+?)=(\w+) (\S+) \[([^\]]+)\], head (\S+?)=(\w+) (\S+) \[([^\]]+)\], head vs base ([-+][\d.]+)%; results (\w+)')
old = re.compile(r'^# median (.+?) head vs base: (?:instructions|phase_instructions|\w+) (\S+) \[([^\]]+)\] vs (\S+) \[([^\]]+)\] \(([-+][\d.]+)%\)(?:; results (\w+))?')


def name(key):
    m = re.match(r'^(\d+):(\S+) \((.*)\)$', key)
    if not m:
        return key  # `case N`, or round 5's key
    return unquote(m.group(2)).replace('|', ':').replace(' ', '_')


def read(path):
    """case -> (base, base range, head, head range, result, base sha, head sha, head vs base %), in log order;
    the % is the harness's own, from the unrounded medians (the printed medians carry two decimals, so a
    ratio of them is off by up to 0.12 pp on an 8M-instruction case)"""
    out = {}
    for l in open(path, encoding='utf-8', errors='replace'):
        m = new.match(l)
        if m:
            g = m.groups()
            out[name(g[0])] = (g[3], g[4], g[7], g[8], g[10], g[2], g[6], float(g[9]))
            continue
        m = old.match(l)
        if m:
            g = m.groups()
            out[name(g[0])] = (g[1], g[2], g[3], g[4], g[6] or 'equal', '?', '?', float(g[5]))
    return out


def latest(pattern):
    found = sorted(glob.glob(os.path.join(logs, pattern)))
    return found[-1] if found else None


kind = sys.argv[1]
bases = sys.argv[2:] or ['98eb1cb']
runs = os.environ.get('RUNS', 'clean').split()
fr5 = latest(f"ab-fr5-{os.environ.get('FR5_KIND', kind + '-98eb1cb-clean')}-*.log")
r5 = read(fr5) if fr5 else {}
for base in bases:
    for run in runs:
        f = latest(f'ab-fr6-{kind}-{base}-{run}-*.log')
        if not f:
            print(f'no log ab-fr6-{kind}-{base}-{run}-*.log')
            continue
        rows = read(f)
        lock = next((l.strip() for l in open(f, errors='replace') if l.startswith('# bench lock')), '# bench lock: NONE')
        shas = next(iter(rows.values()))[5:7] if rows else ('?', '?')
        print(f'log: {os.path.basename(f)} (base {shas[0]}, head {shas[1]}); {lock}')
        if fr5:
            print(f'round 5: {os.path.basename(fr5)}')
        print()
        print(f'| Case | base {shas[0]} | head {shas[1]} | head vs base | round 5 (e92ef98 vs 98eb1cb) | verdict |')
        print('|---|---|---|---|---|---|')
        worst = (-1e9, None)
        for case, g in rows.items():
            ch = g[7]
            if ch > worst[0]:
                worst = (ch, case)
            p = r5.get(case)
            prev = f'{p[7]:+.3f}%' if p else '-'
            res = '' if g[4] == 'equal' else f' (results {g[4]})'
            verdict = ('within' if ch <= BAR else f'over +{BAR}%: floor') + res
            print(f'| {case} | {g[0]} [{g[1]}] | {g[2]} [{g[3]}] | {ch:+.3f}% | {prev} | {verdict} |')
        print()
        print(f'largest change: {worst[0]:+.3f}% ({worst[1]}); every result equal: {all(g[4] == "equal" for g in rows.values())}')
        print()
