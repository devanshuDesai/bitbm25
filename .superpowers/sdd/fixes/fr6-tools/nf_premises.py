"""Check, from unicode-normalization 0.1.26's own tables, the premises the bounded folds
(src/analysis/nf.rs) rest on: every scalar with a nonzero canonical combining class is a combining
mark; how many distinct nonzero classes there are (a run longer than `RUN` is read once a class);
and, for the canonical (NFC) and compatibility (NFKC) decompositions both, the longest full
decomposition, whether a starter ever follows a nonstarter inside one, and the most nonstarters one
scalar decomposes to (against `RUN`). Reads tables.rs only (no build).
Usage: python3 -I nf_premises.py <unicode-normalization-0.1.26>/src/tables.rs"""
import re, sys
src = open(sys.argv[1]).read()
def block(name):
    m = re.search(r'pub\(crate\) const ' + name + r': &\[[^\]]*\] = &\[(.*?)\n\];', src, re.S)
    return m.group(1)
ccc = {}
for v in re.findall(r'0x([0-9A-Fa-f]+)', block('CANONICAL_COMBINING_CLASS_KV')):
    v = int(v, 16); ccc[v >> 8] = v & 0xff
marks = {int(v, 16) for v in re.findall(r'0x([0-9A-Fa-f]+)', block('COMBINING_MARK_KV'))}
cl = lambda c: ccc.get(ord(c), 0)
nonmark = sorted(c for c, k in ccc.items() if k and c not in marks)
print('scalars with ccc != 0:', sum(1 for k in ccc.values() if k), '; of them not combining marks:', [hex(c) for c in nonmark])
classes = sorted({k for k in ccc.values() if k})
print('distinct nonzero canonical combining classes:', len(classes), classes)
for form in ('CANONICAL', 'COMPATIBILITY'):
    chars = [chr(int(c, 16)) for c in re.findall(r"'\\u\{([0-9A-Fa-f]+)\}'", block(form + '_DECOMPOSED_CHARS'))]
    kv = [(int(a, 16), int(b, 16), int(c, 16)) for a, b, c in re.findall(r'\(0x([0-9A-Fa-f]+), \(0x([0-9A-Fa-f]+), 0x([0-9A-Fa-f]+)\)\)', block(form + '_DECOMPOSED_KV'))]
    longest = max(n for _, _, n in kv)
    print(form.lower(), 'decompositions:', len(kv), '; longest:', longest, [hex(c) for c, _, n in kv if n == longest][:6])
    bad = []; most_ns = 0; most_ns_at = None; ratio = (0, None)
    for c, s, n in kv:
        d = chars[s:s + n]
        seen_ns = False
        for x in d:
            if cl(x):
                seen_ns = True
            elif seen_ns:
                bad.append(hex(c))
        ns = sum(1 for x in d if cl(x))
        if ns > most_ns:
            most_ns, most_ns_at = ns, hex(c)
        b = sum(len(x.encode()) for x in d) / len(chr(c).encode())
        if b > ratio[0]:
            ratio = (b, hex(c))
    print(form.lower(), 'decompositions with a starter after a nonstarter:', bad)
    print(form.lower(), 'most nonstarters from one scalar:', most_ns, most_ns_at)
    print(form.lower(), 'largest decomposed/own UTF-8 bytes (no Hangul):', ratio)
lens = {}
for c, k in ccc.items():
    if k: lens[len(chr(c).encode())] = lens.get(len(chr(c).encode()), 0) + 1
print('UTF-8 length of nonstarters:', lens)
