import sys, json
d = json.load(open(sys.argv[1], encoding='utf-8'))
print("top keys", [k for k in d.keys()][:40])
tot_e = tot_b = 0
for name, v in d.items():
    if isinstance(v, dict) and 'map' in v:
        m = v['map']
        kb = sum(len(k.encode()) for k in m); vb = sum(len(x.encode()) for x in m.values())
        mk = max((len(k) for k in m), default=0)
        tot_e += len(m); tot_b += kb + vb
        print(f"{name:28s} entries={len(m):7d} keybytes={kb:8d} valbytes={vb:8d} max_key_chars={mk:3d} max_len_field={v.get('max_len')} min_len={v.get('min_len')}")
print("total entries", tot_e, "total key+val bytes", tot_b)
