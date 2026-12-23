import json, sys
a = json.load(open(sys.argv[1], encoding='utf-8')); b = json.load(open(sys.argv[2], encoding='utf-8'))
print("same keys", sorted(a) == sorted(b))
diff = [k for k in a if a[k] != b.get(k)]
print("differing top-level entries", diff)
