#!/usr/bin/env python3
"""fixes-fr7: for a whole-file t/053 run kept by fr7-053-file.sh (DIR with procs.log and the
server log), the last block's reuse count: its wall time from the server log (statement to the
next), and its backend's CPU time over it from procs.log (the 5 s samples nearest its start and
end), with the 1-minute load at its start, middle and end. usage: fr7-053-cpu.py DIR..."""
import re, sys
from datetime import datetime

def t(s):
    return datetime.strptime(s, '%H:%M:%S')

def cpu(s):
    p = [float(x) for x in s.split(':')]
    v = 0.0
    for x in p:
        v = v * 60 + x
    return v

for d in sys.argv[1:]:
    log = open(f'{d}/053_pending_parts_parts.log', errors='replace').read().splitlines()
    start = end = pid = None
    for i, line in enumerate(log):
        m = re.match(r'\S+ (\d\d:\d\d:\d\d)\.\d+ \S+ \[(\d+)\].*statement: SELECT count\(\*\) FROM fr WHERE', line)
        if m:
            start, pid = m.group(1), m.group(2)
            for later in log[i + 1:]:
                n = re.match(r'\S+ (\d\d:\d\d:\d\d)\.\d+ ', later)
                if n and n.group(1) >= start and 'statement:' in later or (n and 'shutdown' in later):
                    end = n.group(1)
                    killed = 'shutdown' in later
                    break
    samples = []  # (time, load1, cpu of pid)
    now = load = None
    for line in open(f'{d}/procs.log'):
        m = re.match(r'(\d\d:\d\d:\d\d) \{ ([\d.]+)', line)
        if m:
            now, load = m.group(1), float(m.group(2))
            continue
        f = line.split()
        if f and f[0] == pid:
            samples.append((now, load, cpu(f[1])))
    inside = [s for s in samples if start <= s[0] <= end]
    before = [s for s in samples if s[0] <= start]
    c0 = before[-1][2] if before else (inside[0][2] if inside else 0.0)
    c1 = inside[-1][2] if inside else 0.0
    wall = (t(end) - t(start)).seconds
    loads = [s[1] for s in inside]
    mid = loads[len(loads) // 2] if loads else None
    print(f'{d.rstrip("/").split("/")[-1]}: count {start}-{end} {wall} s wall{" (killed)" if killed else ""}, backend {pid} CPU {c1 - c0:.1f} s by {inside[-1][0] if inside else "?"}, load1 {loads[0] if loads else "?"} / {mid} / {loads[-1] if loads else "?"}')
