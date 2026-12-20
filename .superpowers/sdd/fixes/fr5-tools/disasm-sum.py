# sum.py LOG BASE VARIANT...: each case's median change against BASE, and each variant's spread
import statistics as st, collections, sys
d = collections.defaultdict(list); order = []
for l in open(sys.argv[1]):
    p = l.rstrip('\n').split('\t')
    if len(p) == 3 and p[2]:
        d[(p[1], p[0])].append(int(p[2]))
        if p[1] not in order: order.append(p[1])
base, vs = sys.argv[2], sys.argv[3:]
for c in order:
    b = st.median(d[(c, base)])
    print(f"{c[:28]:28s}", ' '.join(f"{v}:{(st.median(d[(c, v)]) / b - 1) * 100:+.3f}%" for v in vs))
