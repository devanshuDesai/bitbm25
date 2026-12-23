#!/usr/bin/env python3
"""fr6g-loops.py BIN REGEX: fixes-fr6 phase 2g, the loops of the functions matching REGEX in a bench
binary (fr6g-fn.py's disassembly): each backward branch's span, with its instructions, its loads and
stores through sp (spills and reloads) and its calls, innermost first."""
import re, subprocess, sys
b, pat = sys.argv[1], re.compile(sys.argv[2])
out = subprocess.run([sys.executable, __file__.replace('fr6g-loops.py', 'fr6g-fn.py'), b, sys.argv[2], '-d'], capture_output=True, text=True, check=True).stdout
fn = None
body = {}
for line in out.splitlines():
    m = re.match(r'^\s*\d+ ins .*0x([0-9a-f]+)\s+(.*)$', line)
    if m:
        fn = m.group(2); body[fn] = []; continue
    m = re.match(r'^\s+([0-9a-f]+): (.*)$', line)
    if m and fn:
        body[fn].append((int(m.group(1), 16), m.group(2)))
for fn, ins in body.items():
    addrs = [a for a, _ in ins]
    loops = []
    for a, i in ins:
        m = re.match(r'^(b|b\.\w+|cbz|cbnz|tbz|tbnz)\s.*?0x([0-9a-f]+)', i)
        if m and int(m.group(2), 16) < a and int(m.group(2), 16) >= addrs[0]:
            loops.append((int(m.group(2), 16), a))
    print(f'== {fn[:150]}: {len(ins)} instructions, {len(loops)} loops')
    for lo, hi in sorted(loops, key=lambda x: x[1] - x[0]):
        span = [i for a, i in ins if lo <= a <= hi]
        sp = sum(1 for i in span if re.search(r'\[sp', i) and re.match(r'^(ldr|str|ldp|stp|ldur|stur|ldrb|strb)', i))
        calls = sum(1 for i in span if re.match(r'^(bl|blr)\b', i))
        print(f'  loop {lo:x}-{hi:x}: {len(span)} ins, {sp} sp loads/stores, {calls} calls')
