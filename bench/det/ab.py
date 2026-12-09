"""A/B instruction counts, fixed hash seeds and no ASLR (see README.md).

    python3 bench/det/ab.py REPS 'A command' 'B command' [OPEN_A OPEN_B]

Each command is split like a shell line; leading VAR=value words go to its environment, except
STDIN=<path>, which opens <path> as the command's standard input (a single-user `postgres --single`
reads its SQL that way). The pair
runs REPS times in alternating order, after one warm-up run of each command. OPEN_A / OPEN_B (optional) are commands doing only the setup,
whose median is subtracted. Prints each pair's counts and ratio, then the medians and their ratio.

The seed library goes in through DYLD_INSERT_LIBRARIES (macOS, fixseed.dylib) or LD_PRELOAD (Linux,
fixseed.so); a VAR=value word naming that variable replaces it (to add detalloc). DET_JOBS=<n>
(default 1) runs up to n commands at once: for a deterministic counter (callgrind, see
measure-linux.c) where one run takes minutes; with a hardware counter, keep 1. DET_WARMUP=0 skips
the warm-up runs: callgrind counts no page faults, so a cold first run counts the same.
"""
import os, re, shlex, statistics, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

DET = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "target", "det")
PRELOAD, EXT = ("DYLD_INSERT_LIBRARIES", "dylib") if sys.platform == "darwin" else ("LD_PRELOAD", "so")


def instructions(line):
    words = shlex.split(line)
    env = dict(os.environ, **{PRELOAD: os.path.join(DET, f"fixseed.{EXT}")})
    stdin = None
    while words and re.match(r"^[A-Za-z_][A-Za-z0-9_]*=", words[0]):
        k, v = words.pop(0).split("=", 1)
        if k == "STDIN":
            stdin = v
        else:
            env[k] = v
    f = open(stdin, "rb") if stdin else None  # none given: the command inherits ours, as before
    try:
        p = subprocess.run([os.path.join(DET, "measure")] + words, env=env, stdin=f, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    finally:
        if f:
            f.close()
    if p.returncode != 0:
        sys.exit(f"{line!r} failed:\n{p.stderr[-2000:]}")
    return int(re.search(r"(\d+) instructions retired", p.stderr).group(1))


def main():
    reps, a, b = int(sys.argv[1]), sys.argv[2], sys.argv[3]
    opens = sys.argv[4:6]
    jobs = int(os.environ.get("DET_JOBS", "1"))
    warm = [a, b] + opens if os.environ.get("DET_WARMUP", "1") != "0" else []
    if jobs > 1:
        return parallel(reps, a, b, opens, jobs, warm)
    for line in warm:
        instructions(line)  # a warm-up: a first run after its files were cold counts more (page faults)
    base = [statistics.median(instructions(o) for _ in range(3)) for o in opens] if len(opens) == 2 else [0, 0]
    ra, rb = [], []
    for i in range(reps):
        for side in ("ab" if i % 2 == 0 else "ba"):
            (ra if side == "a" else rb).append(instructions(a if side == "a" else b) - (base[0] if side == "a" else base[1]))
        print(f"{i} {ra[-1]:,.0f} {rb[-1]:,.0f} {rb[-1] / ra[-1]:.4f}", flush=True)
    ma, mb = statistics.median(ra), statistics.median(rb)
    print(f"median A {ma:,.0f}  B {mb:,.0f}  B/A {mb / ma:.4f}")


def parallel(reps, a, b, opens, jobs, warm):
    """main's runs, up to `jobs` at once: warm-ups, then the open runs and every pair's runs."""
    with ThreadPoolExecutor(jobs) as pool:
        list(pool.map(instructions, warm))
        o = [pool.submit(instructions, line) for line in opens for _ in range(3)]
        ja = [pool.submit(instructions, a) for _ in range(reps)]
        jb = [pool.submit(instructions, b) for _ in range(reps)]
        base = [statistics.median(f.result() for f in o[:3]), statistics.median(f.result() for f in o[3:])] if len(opens) == 2 else [0, 0]
        ra = [f.result() - base[0] for f in ja]
        rb = [f.result() - base[1] for f in jb]
    for i in range(reps):
        print(f"{i} {ra[i]:,.0f} {rb[i]:,.0f} {rb[i] / ra[i]:.4f}", flush=True)
    ma, mb = statistics.median(ra), statistics.median(rb)
    print(f"median A {ma:,.0f}  B {mb:,.0f}  B/A {mb / ma:.4f}")


main()
