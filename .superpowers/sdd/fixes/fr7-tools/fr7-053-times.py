#!/usr/bin/env python3
"""fixes-fr7: the 053 fresh-reference block's statement times in t/053_pending_parts.pl server logs
(053_pending_parts_parts.log, log_statement = all): for each log, the PostgreSQL major version,
the 12,000-row INSERT, the first fresh reference build (no parts held), the reuse count that builds
A's parts, and the second reference build, each from its statement's line to the next statement
line of the server (the next statement in the test waits for it). usage: fr7-053-times.py LOG..."""
import re, sys
from datetime import datetime

line = re.compile(r'^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d+) \S+ \[(\d+)\] (?:\S+ )?LOG:  (statement: |starting PostgreSQL )(.*)')
marks = [('insert', "INSERT INTO fr SELECT"), ('ref0', "measure_single_reference('fr_idx'"), ('count', "FROM fr WHERE body ==> 'w1'"),
         ('ref1', "measure_single_reference('fr_idx'")]
for path in sys.argv[1:]:
    events, version, end = [], '?', None
    for l in open(path, encoding='utf-8', errors='replace'):
        m = line.match(l)
        if not m:
            m2 = re.match(r'^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d+) ', l)
            if m2 and 'shut down' in l:
                end = datetime.strptime(m2.group(1), '%Y-%m-%d %H:%M:%S.%f')
            continue
        t = datetime.strptime(m.group(1), '%Y-%m-%d %H:%M:%S.%f')
        if m.group(3).startswith('starting'):
            version = m.group(4).split()[0]
            continue
        events.append((t, m.group(4)))
    out, i = [], 0
    for name, pat in marks:
        while i < len(events) and pat not in events[i][1]:
            i += 1
        if i >= len(events):
            out.append(f'{name} -')
            continue
        t0 = events[i][0]
        t1 = events[i + 1][0] if i + 1 < len(events) else end
        out.append(f'{name} {(t1 - t0).total_seconds():.1f}s' + ('' if i + 1 < len(events) else ' (to shutdown)'))
        i += 1
    print(f'{events[0][0]:%m-%d %H:%M} pg{version}: ' + ', '.join(out) + f'  {path}')
