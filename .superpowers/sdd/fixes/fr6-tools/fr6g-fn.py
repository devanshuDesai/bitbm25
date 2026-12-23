#!/usr/bin/env python3
"""fr6g-fn.py BIN REGEX [-d]: fixes-fr6 phase 2g, the functions of a bench binary (fr6-benchbin.sh)
whose demangled name matches REGEX, with their instruction counts (objdump -d, padding left out);
-d prints their disassembly too. The disassembly is cached beside the binary (BIN.dis)."""
import os, re, subprocess, sys

b, pat = sys.argv[1], re.compile(sys.argv[2])
dis = b + '.dis'
if not os.path.exists(dis) or os.path.getmtime(dis) < os.path.getmtime(b):
    out = subprocess.run(['objdump', '-d', '--no-show-raw-insn', '-C', b], capture_output=True, text=True, check=True).stdout
    open(dis + '.tmp', 'w').write(out)
    os.replace(dis + '.tmp', dis)
fns, name = [], None
for line in open(dis):
    m = re.match(r'^([0-9a-f]+) <(.+)>:$', line)
    if m:
        name = m.group(2)
        fns.append((name, int(m.group(1), 16), []))
        continue
    m = re.match(r'^\s*([0-9a-f]+):\s+(.*)$', line)
    if m and fns:
        fns[-1][2].append((int(m.group(1), 16), m.group(2).strip()))
for name, addr, body in fns:
    if not pat.search(name):
        continue
    body = [x for x in body if not re.match(r'^(udf|nop)\b', x[1])] or body
    calls = sum(1 for _, i in body if re.match(r'^(bl|blr)\b', i))
    print(f'{len(body):6d} ins {calls:4d} calls  {addr:#x}  {name[:200]}')
    if '-d' in sys.argv[3:]:
        for a, i in body:
            print(f'    {a:x}: {i}')
