"""The parity foundation's speed gate, applied to the engine (foundation plan, Task 15).

    python3 scripts/engine-gate.py <baseline-rev> <corpus.txt> <queries.tsv> <docs> <work-dir>

Builds `examples/bench.rs` (this tree's copy) against the baseline revision, in a worktree, and
against this tree; builds each index with its own binary, alternating, recording build time and
bytes; then runs the two `bench run`s alternately, at least 5 pairs and up to 10 while a ratio's
interval straddles. A run is discarded when memory pressure isn't normal or swap grew.

Pass, per workload (query kind x top10/count): the paired qps ratio's mean >= 0.98 with its 95%
bootstrap interval above 0.95, and p99 latency within 110%; and index bytes <= 102%, build time
<= 105%. Instruction counts are not used.
"""

import os
import random
import re
import shutil
import time
import statistics
import subprocess
import sys
from pathlib import Path

CARGO = {**os.environ, "CARGO_HOME": "/Volumes/ExternalData/XDG/cargo"}


def sh(cmd, cwd=None, env=None):
    return subprocess.run(cmd, cwd=cwd, env=env, check=True, capture_output=True, text=True).stdout


def machine_ok(last_swap):
    pressure = sh(["memory_pressure"]).strip().splitlines()[-1]
    free = int(re.search(r"(\d+)%", pressure).group(1))
    swap = float(re.search(r"used = ([\d.]+)M", sh(["sysctl", "vm.swapusage"])).group(1))
    return free >= 20 and (last_swap is None or swap <= last_swap + 64), swap


def build_bench(tree: Path, target: Path) -> Path:
    sh(["cargo", "build", "--release", "--example", "bench"], cwd=tree, env={**CARGO, "CARGO_TARGET_DIR": str(target)})
    return target / "release" / "examples" / "bench"


def per_workload(dump: Path):
    out = {}
    for line in dump.read_text().splitlines():
        kind, mode, _, ms = line.split("\t")
        out.setdefault((kind, mode), []).append(float(ms))
    return out


def qps(ms):
    return len(ms) / sum(ms) * 1e3


def p99(ms):
    s = sorted(ms)
    return s[int((len(s) - 1) * 0.99)]


def bootstrap(xs, n=10_000):
    rng = random.Random(7)
    means = sorted(statistics.fmean(rng.choices(xs, k=len(xs))) for _ in range(n))
    return means[int(0.025 * n)], means[int(0.975 * n)]


def main():
    rev, corpus, queries, docs, work = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4], Path(sys.argv[5])
    here = Path(__file__).resolve().parent.parent
    work.mkdir(parents=True, exist_ok=True)
    base_tree = work / "baseline"
    if not base_tree.exists():
        sh(["git", "worktree", "add", "--detach", str(base_tree), rev], cwd=here)
    shutil.copy(here / "examples" / "bench.rs", base_tree / "examples" / "bench.rs")
    bins = {"base": build_bench(base_tree, work / "target-base"), "cand": build_bench(here, work / "target-cand")}
    # indexes, built alternately three times each
    builds = {"base": [], "cand": []}
    for _ in range(3):
        for who in ("base", "cand"):
            out = sh([str(bins[who]), "build", str(corpus), docs, str(work / f"{who}.seg")])
            vals = dict(line.split("\t") for line in out.strip().splitlines())
            builds[who].append((float(vals["build_seconds"]), int(vals["bytes"])))
    size = builds["cand"][0][1] / builds["base"][0][1]
    build = statistics.fmean(c[0] / b[0] for b, c in zip(builds["base"], builds["cand"]))
    # paired runs
    pairs, swap = [], None
    while True:
        ok, swap = machine_ok(swap)
        if not ok:
            print("machine busy or swapping: run discarded", file=sys.stderr)
            time.sleep(30)
            continue
        run = {}
        order = ("base", "cand") if len(pairs) % 2 == 0 else ("cand", "base")
        for who in order:
            dump = work / f"{who}-{len(pairs)}.tsv"
            dump.unlink(missing_ok=True)
            sh([str(bins[who]), "run", str(work / f"{who}.seg"), str(queries), str(dump)], env={**os.environ, "REPS": "15"})
            run[who] = per_workload(dump)
        pairs.append(run)
        if len(pairs) < 5:
            continue
        straddle = False
        for w in pairs[0]["base"]:
            r = [qps(p["cand"][w]) / qps(p["base"][w]) for p in pairs]
            lo, _ = bootstrap(r)
            if statistics.fmean(r) >= 0.98 and lo < 0.95 or statistics.fmean(r) < 0.98 and lo >= 0.95:
                straddle = True
        if not straddle or len(pairs) >= 10:
            break
    print(f"pairs {len(pairs)}; index bytes {size:.4f}x (pass <= 1.02); build time {build:.4f}x (pass <= 1.05)")
    print(f"{'workload':<16} {'qps ratio':>9} {'95% CI':>17} {'p99 ratio':>9}  verdict")
    passed = size <= 1.02 and build <= 1.05
    for w in pairs[0]["base"]:
        r = [qps(p["cand"][w]) / qps(p["base"][w]) for p in pairs]
        lo, hi = bootstrap(r)
        tail = statistics.fmean(p99(p["cand"][w]) / p99(p["base"][w]) for p in pairs)
        mean = statistics.fmean(r)
        verdict = "pass" if mean >= 0.98 and lo > 0.95 and tail <= 1.10 else ("inconclusive" if mean >= 0.98 and lo <= 0.95 else "FAIL")
        passed &= verdict == "pass"
        print(f"{w[0] + '/' + w[1]:<16} {mean:>9.4f} {lo:>8.4f}..{hi:<8.4f} {tail:>9.4f}  {verdict}")
    print("GATE", "PASS" if passed else "NOT PASSED")


main()
