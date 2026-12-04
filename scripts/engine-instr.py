"""The per-piece engine gate by instruction counts (a parent ruling: machine load doesn't move
instructions retired, so it runs beside other builds).

    python3 scripts/engine-instr.py <base bench> <candidate bench> <corpus.txt> <queries.tsv> <docs> <work-dir> [runs]

For each analyzer configuration (whitespace, today's gate; standard, TIN's default analysis), it
builds the segment with each binary, alternating, `runs` times (default 5), counting the build's
instructions with /usr/bin/time -l; then runs every query workload (or, and, phrase x top10,
count) in each binary, alternating, counting each workload's instructions in process (the
segment's open and verify left out). Prints median ratios candidate/base and their spread.
Pass: every query workload <= 1.010, build <= 1.03.
"""
import os
import re
import statistics
import subprocess
import sys

base, cand, corpus, queries, docs, work = sys.argv[1:7]
runs = int(sys.argv[7]) if len(sys.argv) > 7 else 5
os.makedirs(work, exist_ok=True)
CONFIGS = {"whitespace": "whitespace", "standard": "standard case=fold accents=fold maxtoken=256"}


def build(binary, form, out):
    env = {**os.environ, "BENCH_ANALYZER": form}
    r = subprocess.run(["/usr/bin/time", "-l", binary, "build", corpus, docs, out], env=env, capture_output=True, text=True, check=True)
    return int(re.search(r"(\d+)\s+instructions retired", r.stderr).group(1))


def query(binary, seg):
    env = {**os.environ, "WARM": "0"}
    r = subprocess.run([binary, "run", seg, queries, os.devnull], env=env, capture_output=True, text=True, check=True)
    return {m.group(1): int(m.group(2)) for m in re.finditer(r"instructions\t(\S+)\t(\d+)", r.stdout)}


ok = True
for name, form in CONFIGS.items():
    builds = {"base": [], "cand": []}
    qs = {"base": [], "cand": []}
    segs = {t: f"{work}/{name}-{t}.seg" for t in ("base", "cand")}
    for i in range(runs):
        order = [("base", base), ("cand", cand)] if i % 2 == 0 else [("cand", cand), ("base", base)]
        for tree, binary in order:
            builds[tree].append(build(binary, form, segs[tree]))
    for i in range(runs):
        order = [("base", base), ("cand", cand)] if i % 2 == 0 else [("cand", cand), ("base", base)]
        for tree, binary in order:
            qs[tree].append(query(binary, segs[tree]))
    same = open(segs["base"], "rb").read() == open(segs["cand"], "rb").read()
    print(f"== {name} ({form}); segments identical: {same}; {runs} alternating runs")
    ratios = [c / b for b, c in zip(builds["base"], builds["cand"])]
    r = statistics.median(builds["cand"]) / statistics.median(builds["base"])
    verdict = "pass" if r <= 1.03 else "FAIL"
    ok &= r <= 1.03
    print(f"build       median {statistics.median(builds['base']):>15,} -> {statistics.median(builds['cand']):>15,}  ratio {r:.4f}  spread {min(ratios):.4f}..{max(ratios):.4f}  {verdict}")
    for w in sorted(qs["base"][0]):
        b = [q[w] for q in qs["base"]]
        c = [q[w] for q in qs["cand"]]
        ratios = [y / x for x, y in zip(b, c)]
        r = statistics.median(c) / statistics.median(b)
        verdict = "pass" if r <= 1.010 else "FAIL"
        ok &= r <= 1.010
        print(f"{w:<12}median {statistics.median(b):>15,} -> {statistics.median(c):>15,}  ratio {r:.4f}  spread {min(ratios):.4f}..{max(ratios):.4f}  {verdict}")
print("GATE PASSED" if ok else "GATE NOT PASSED")
