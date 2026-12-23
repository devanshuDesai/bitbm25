import sys, json
words = {}
lines = 0
with open(sys.argv[1], encoding='utf-8') as f:
    for line in f:
        lines += 1
        parts = line.split()
        if parts:
            words[parts[0]] = 1
ws = set(words)
def han_default(c):
    o = ord(c)
    if 0x4E00 <= o <= 0x9FFF: return True
    if o < 128: return c.isalnum() or c in '+#&._%-'
    return (0x3400<=o<=0x4DBF or 0xF900<=o<=0xFAFF or 0x20000<=o<=0x2A6DF or 0x2A700<=o<=0x2B73F or 0x2B740<=o<=0x2B81F or 0x2B820<=o<=0x2CEAF or 0x2CEB0<=o<=0x2EBEF or 0x2F800<=o<=0x2FA1F)
best = (0, None); best_h = (0, None)
maxlen = (0, None); maxlen_h = (0, None)
nodes = set()
for w in ws:
    k = sum(1 for i in range(1, len(w)+1) if w[:i] in ws)
    if k > best[0]: best = (k, w)
    allh = all(han_default(c) for c in w)
    if allh and k > best_h[0]: best_h = (k, w)
    if len(w) > maxlen[0]: maxlen = (len(w), w)
    if allh and len(w) > maxlen_h[0]: maxlen_h = (len(w), w)
    for i in range(1, len(w)+1): nodes.add(w[:i])
print("lines", lines, "distinct words", len(ws))
print("W (prefix words at one position, any word)", best)
print("W over words of han_default chars only", best_h)
print("longest word chars", maxlen, "han_default-only", maxlen_h)
print("trie nodes (distinct prefixes)", len(nodes))
bmp_first = sum(1 for p in nodes if len(p)==1 and ord(p) < 0x10000)
print("depth-1 nodes in BMP root table", bmp_first, "slot nodes", len(nodes)-bmp_first)
