#!/usr/bin/env python3
"""fr6g-rows.py TABLE BASE A B: fixes-fr6 phase 2g, a commit message's rows from fr6-efloor.py tables
(several in one file): for each case, D (SE) of A against BASE, then of B against BASE."""
import re, sys
t, base, a, b = sys.argv[1:5]
sec, rows = None, {}
for l in open(t):
    m = re.match(r'log: .*; base (\w+), head (\w+);', l)
    if m:
        sec = (m[1], m[2]); continue
    c = [x.strip() for x in l.strip().strip('|').split(' | ')]
    if sec and len(c) == 8 and c[5].endswith('%') and c[0] != 'Case':
        rows.setdefault(c[0], {})[sec] = (c[5], c[6])
for case, r in rows.items():
    if (base, a) in r and (base, b) in r:
        (da, sa), (db, sb) = r[(base, a)], r[(base, b)]
        print(f'- {case:52s} {da} ({sa[:-1]}) -> {db} ({sb[:-1]})')
