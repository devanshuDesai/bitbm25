"""bench_v2's gate: whole runs of A and B (each through measure, so no ASLR and fixed seeds), each
workload's in-process count (`instructions<TAB>name<TAB>n` on stdout), per workload the medians'
ratio B/A and the spread of the runs (largest (max - min) / median of the two sides).

    python3 bench/det/v2ab.py RUNS 'A command' 'B command' [--over 1.005] [--out DIR]

Commands are written as for ab.py (VAR=value words first; LD_PRELOAD or DYLD_INSERT_LIBRARIES
replaces the default fixseed library, to add detalloc). Runs alternate A, B (DET_JOBS=<n> runs up
to n at once, for callgrind). --out keeps each run's stdout as DIR/{a,b}-<i>.txt. Prints every
workload, then those whose ratio is above --over.
"""
import os, re, shlex, statistics, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

DET = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "target", "det")
PRELOAD, EXT = ("DYLD_INSERT_LIBRARIES", "dylib") if sys.platform == "darwin" else ("LD_PRELOAD", "so")


def run(line, keep):
    words = shlex.split(line)
    env = dict(os.environ, **{PRELOAD: os.path.join(DET, f"fixseed.{EXT}")})
    while words and re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", words[0]):
        k, v = words.pop(0).split("=", 1)
        env[k] = v
    p = subprocess.run([os.path.join(DET, "measure")] + words, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode != 0:
        sys.exit(f"{line!r} failed:\n{p.stderr[-2000:]}")
    if keep:
        with open(keep, "w") as f:
            f.write(p.stdout)
    counts = {}
    for l in p.stdout.splitlines():
        parts = l.split("\t")
        if len(parts) == 3 and parts[0] == "instructions":
            counts[parts[1]] = int(parts[2])
    if not counts:
        sys.exit(f"{line!r} printed no instruction counts (no counter on this machine?)")
    return counts


def main():
    args = sys.argv[1:]
    over, out = 1.005, None
    if "--over" in args:
        i = args.index("--over"); over = float(args[i + 1]); del args[i : i + 2]
    if "--out" in args:
        i = args.index("--out"); out = args[i + 1]; del args[i : i + 2]
        os.makedirs(out, exist_ok=True)
    runs, a, b = int(args[0]), args[1], args[2]
    jobs = int(os.environ.get("DET_JOBS", "1"))
    order = [(i, s) for i in range(runs) for s in ("ab" if i % 2 == 0 else "ba")]
    keep = lambda i, s: out and os.path.join(out, f"{s}-{i}.txt")
    with ThreadPoolExecutor(jobs) as pool:
        futs = [(i, s, pool.submit(run, a if s == "a" else b, keep(i, s))) for i, s in order]
        res = {"a": [], "b": []}
        for i, s, f in futs:
            res[s].append(f.result())
    names = [n for n in res["a"][0] if all(n in r for r in res["a"] + res["b"])]
    missing = sorted(set().union(*res["a"], *res["b"]) - set(names))
    rows = []
    for n in names:
        va, vb = [r[n] for r in res["a"]], [r[n] for r in res["b"]]
        ma, mb = statistics.median(va), statistics.median(vb)
        spread = max((max(v) - min(v)) / statistics.median(v) if statistics.median(v) else 0.0 for v in (va, vb))
        rows.append((n, ma, mb, mb / ma if ma else float("nan"), spread))
    for n, ma, mb, r, s in rows:
        print(f"{n}\t{ma:,.0f}\t{mb:,.0f}\t{r:.4f}\tspread {s:.4f}")
    print(f"{len(rows)} workloads; max spread {max(r[4] for r in rows):.4f}; not in every run: {missing or 'none'}")
    bad = [r for r in rows if r[3] > over]
    print(f"over {over}: " + (", ".join(f"{n} {r:.4f}" for n, _, _, r, _ in bad) if bad else "none"))


main()
