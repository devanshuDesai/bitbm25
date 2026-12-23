import json, sys
d = json.load(open(sys.argv[1], encoding='utf-8'))
def cap(B): return B-1 if B < 8 else B//8*7
def buckets(n):
    B = 4
    while cap(B) < n: B *= 2
    return B
GW = 16  # ctrl trailing group bytes, upper of NEON(8)/SSE2(16)
tables = strings = allocs = 0; peak_grow = 0
for name, v in d.items():
    if isinstance(v, dict) and 'map' in v:
        m = v['map']; n = len(m)
        if n == 0: continue
        B = buckets(n); t = B*48 + B + GW
        tables += t; peak_grow = max(peak_grow, t + (B//2)*49 + GW)
        strings += sum(len(k.encode())+len(x.encode()) for k,x in m.items()); allocs += 2*n
MiB = 1<<20
print(f"Dictionary: tables {tables/MiB:.2f} MiB, key/value strings {strings/MiB:.2f} MiB in {allocs} allocations, largest-table resize transient {peak_grow/MiB:.2f} MiB")
slots = 1024
while 821517*8 > slots*6: slots *= 2
rec = 4
while rec < 588833: rec *= 2
J = 65536*8 + slots*16 + rec*16 + rec*8
print(f"Jieba: slots {slots} x16 = {slots*16/MiB:.1f} MiB, records cap {rec} x16 = {rec*16/MiB:.1f} MiB, log_freqs {rec*8/MiB:.1f} MiB, root 0.5 MiB; retained {J/MiB:.1f} MiB")
D = tables + strings
print(f"retained after init ~ {(D+J)/MiB:.1f} MiB; peak during last trie rehash ~ {(D + J + slots*8 + 8_700_000)/MiB:.1f} MiB (adds old slot table and the 8.7 MB decompressed text)")
