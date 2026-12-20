#!/usr/bin/env python3
"""fndiff.py A B: fixes-fr5b step 2, where two builds' machine code differs. Disassembles both
libraries (objdump -d, no raw bytes), splits them into functions at each symbol, and compares the
functions by name with each crate's hash blanked (v0 mangling's crate disambiguator, Cs<base 62>_,
and the legacy 17h<16 hex>E), LTO's numbered local copies, the outliner's numbering, and the crate a
shared generic is attributed to, so a build path's hash in a name does not count. Prints the count
of functions equal byte for byte (addresses included), equal once every address, immediate and
data-reference annotation is blanked, and different, then each different function with its size
in each, and how many functions sit at a different offset (layout)."""
import re, subprocess, sys

def norm(s):
    # a crate's hash; LTO's numbered local copies (.9161) and outlined functions; and which crate a
    # shared generic is attributed to (its path's last crate root): none of them is an instruction
    s = re.sub(r'17h[0-9a-f]{16}E', '17hE', re.sub(r'Cs[0-9A-Za-z]+_(?=\d)', 'Cs_', s))
    s = re.sub(r'\.\d+(?=>|$)', '.K', re.sub(r'_OUTLINED_FUNCTION_\d+', '_OUTLINED_FUNCTION_K', s))
    return re.sub(r'ECs_\d+[a-z_0-9]+(?=>|$)', 'ECs_K', s)

def functions(path):
    out = subprocess.run(['objdump', '-d', '--no-show-raw-insn', path], capture_output=True, text=True, check=True).stdout
    fns, name, body, addr = {}, None, [], {}
    for line in out.splitlines():
        m = re.match(r'^([0-9a-f]+) <(.+)>:$', line)
        if m:
            if name:
                fns[name] = body
            name, body = norm(m.group(2)), []
            addr[name] = int(m.group(1), 16)
            continue
        m = re.match(r'^\s*([0-9a-f]+):\s+(.*)$', line)
        if m and name:
            body.append(norm(m.group(2).strip()))
    if name:
        fns[name] = body
    return fns, addr

def blank(lines):
    # a page address's annotation names whatever symbol lies nearest, which moves with the layout
    lines = [re.sub(r'<[^<>]*\+0x[0-9a-f]+>$', '<+N>', re.sub(r'^(adrp\s.*)<[^<>]*>$', r'\1<page>', l)) for l in lines]
    return [re.sub(r'(#?-?0x[0-9a-f]+|\b[0-9a-f]{6,}\b)', 'N', l) for l in lines]

(fa, aa), (fb, ab) = functions(sys.argv[1]), functions(sys.argv[2])
same = blanked = 0
diff = []
for n in sorted(set(fa) & set(fb)):
    if fa[n] == fb[n]:
        same += 1
    elif blank(fa[n]) == blank(fb[n]):
        blanked += 1
    else:
        diff.append(n)
moved = sum(1 for n in set(aa) & set(ab) if aa[n] - min(aa.values()) != ab[n] - min(ab.values()))
print(f'functions: {len(fa)} in A, {len(fb)} in B; only in A {len(set(fa) - set(fb))}, only in B {len(set(fb) - set(fa))}')
print(f'equal byte for byte {same}; equal with addresses and immediates blanked {blanked}; different {len(diff)}; at a different offset {moved}')
for n in diff[:40]:
    print(f'  differs: {n[:140]} ({len(fa[n])} vs {len(fb[n])} instructions)')
