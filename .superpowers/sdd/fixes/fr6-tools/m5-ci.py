#!/usr/bin/env python3
"""m5-ci.py: the plan and the statistics of m5-paired.sh (fixes-fr6, finding M5).

  m5-ci.py plan --seed S --k K --epochs E --blocks P --workloads "c17 mixed2" --cells FILE
      The run's schedule, from the seed alone, one line each (m5-paired.sh logs it before any build):
        B k first                    build pair k, `first` (base|head) built first
        E w k e startfirst           epoch e of workload w on build pair k: both servers restart, the
                                     side named first, then a warm-up backend runs every statement
        M w k e b cell first         one paired block of a cell: both sides run once, `first` first
        S w k e first cell           the cell under bitbm25.debug_timing on both sides (stage breakdown)
      Orders are balanced: over one (workload, pair, cell) each side runs first as often as the
      other (one extra, at random, when the count is odd), in a shuffled sequence.

  m5-ci.py analyze LOG [LOG...] [--exclude FILE]
      Several logs: their pairs pooled into one interval (pooled_lines), for independent runs of one
      contrast, each with a fresh path a pair; an --exclude row counts the pooled log's `m` lines.
      The verdict and the tables from a run's log. The unit of every interval is the build pair.
      A build's value for a cell is the MEAN of its measurements (all of them: epochs x blocks); the
      pair's difference is 100 * (head build mean / base build mean - 1); the interval is the t
      interval of the mean of the K pair differences (K - 1 degrees of freedom) at the log's
      CONF; the verdict passes iff its upper end is at or below the log's LIMIT. Both numbers are read
      from the log's `# decision` line, which m5-paired.sh writes before any measurement; no flag
      here changes them. No measurement is left out unless --exclude names its row (the order of the
      log's `m` lines, from 1) with a cause; the decision line always uses every measurement, and an
      exclusion-adjusted result is printed beneath it, labelled, for the owner to weigh.
      The `# build` lines give each build's directory: each pair's two builds must share one, and no
      two pairs may (m5-paired.sh makes a fresh path for each pair, so a path's effect on the layout
      varies across pairs and is inside the interval); a log without directories (m5-paired.sh before
      per-pair paths, every build at one path) is analyzed with that noted.
      Exit 0: every deciding cell passes and the data are valid; 1: not cleared; 2: invalid data
      (a refusal in the log, results that differ in a deciding cell, a missing measurement, K < 2,
      a pair built at two paths or a path shared by two pairs).

  m5-ci.py selftest      the t quantiles against known values, the plan's reproducibility, the
                         analysis on a synthetic log, the build-path check, and the interval's
                         coverage when a path effect is drawn once a run against once a pair
"""
import argparse
import math
import random
import re
import statistics as st
import sys

SIDES = ("base", "head")


def other(side):
    return "head" if side == "base" else "base"


# ---------------------------------------------------------------- the t distribution (stdlib only)

def _betacf(a, b, x):
    """Continued fraction of the incomplete beta function (modified Lentz)."""
    tiny = 1e-300
    qab, qap, qam = a + b, a + 1.0, a - 1.0
    c = 1.0
    d = 1.0 - qab * x / qap
    if abs(d) < tiny:
        d = tiny
    d = 1.0 / d
    h = d
    for m in range(1, 2000):
        m2 = 2 * m
        aa = m * (b - m) * x / ((qam + m2) * (a + m2))
        d = 1.0 + aa * d
        if abs(d) < tiny:
            d = tiny
        c = 1.0 + aa / c
        if abs(c) < tiny:
            c = tiny
        d = 1.0 / d
        h *= d * c
        aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))
        d = 1.0 + aa * d
        if abs(d) < tiny:
            d = tiny
        c = 1.0 + aa / c
        if abs(c) < tiny:
            c = tiny
        d = 1.0 / d
        de = d * c
        h *= de
        if abs(de - 1.0) < 1e-15:
            break
    return h


def _betai(a, b, x):
    """The regularized incomplete beta function I_x(a, b)."""
    if x <= 0.0:
        return 0.0
    if x >= 1.0:
        return 1.0
    bt = math.exp(math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b) + a * math.log(x) + b * math.log1p(-x))
    if x < (a + 1.0) / (a + b + 2.0):
        return bt * _betacf(a, b, x) / a
    return 1.0 - bt * _betacf(b, a, 1.0 - x) / b


def t_two_tail(t, df):
    """P(|T| > t) for Student's t with df degrees of freedom."""
    return _betai(df / 2.0, 0.5, df / (df + t * t))


def t_quantile(q, df):
    """The t with P(T <= t) = q, for 0.5 < q < 1."""
    target = 2.0 * (1.0 - q)
    lo, hi = 0.0, 1.0
    while t_two_tail(hi, df) > target and hi < 1e150:
        hi *= 2.0
    for _ in range(120):
        mid = (lo + hi) / 2.0
        if t_two_tail(mid, df) > target:
            lo = mid
        else:
            hi = mid
    return (lo + hi) / 2.0


def tq(conf, df):
    """The two-sided critical value at confidence level conf."""
    return t_quantile(0.5 + conf / 2.0, df)


def interval(d, conf):
    """(mean, sd, se, t, lower, upper) of the values d, a t interval."""
    n = len(d)
    mean = st.mean(d)
    sd = st.stdev(d)
    se = sd / math.sqrt(n)
    t = tq(conf, n - 1)
    return mean, sd, se, t, mean - t * se, mean + t * se


def builds_needed(mean, sd, conf, limit):
    """The fewest builds per side whose interval would end at or below limit, if the mean and the
    spread of the pair differences stay as observed; None if the mean is not under the limit."""
    if mean >= limit or sd == 0.0:
        return None
    for n in range(2, 201):
        if mean + tq(conf, n - 1) * sd / math.sqrt(n) <= limit:
            return n
    return None


def welch(a, b, conf):
    """Unpaired: the head builds' mean against the base builds', as a percentage of the base's, with
    a Welch interval (delta method). Returns (diff, lower, upper, df) or None."""
    if len(a) < 2 or len(b) < 2:
        return None
    ma, mb = st.mean(a), st.mean(b)
    va, vb = st.variance(a) / len(a), st.variance(b) / len(b)
    se = math.sqrt(va + vb)
    if se == 0.0:
        return (mb - ma) / ma * 100.0, (mb - ma) / ma * 100.0, (mb - ma) / ma * 100.0, float(len(a) + len(b) - 2)
    df = (va + vb) ** 2 / (va ** 2 / (len(a) - 1) + vb ** 2 / (len(b) - 1))
    t = tq(conf, df)
    diff = (mb - ma) / ma * 100.0
    half = t * se / ma * 100.0
    return diff, diff - half, diff + half, df


# ---------------------------------------------------------------- the plan

def read_cells(path, workloads):
    cells = {w: [] for w in workloads}
    for line in open(path):
        line = line.rstrip("\n")
        if not line or line.startswith("#"):
            continue
        parts = line.split("^^", 4)
        if len(parts) != 5:
            sys.exit(f"m5-ci: a cells line without five fields: {line[:80]!r}")
        w, name, flags = parts[0], parts[1], parts[2]
        if w in cells:
            cells[w].append((name, set(flags.split(","))))
    return cells


def make_plan(seed, k_builds, epochs, blocks, workloads, cells_path):
    rng = random.Random(seed)
    cells = read_cells(cells_path, workloads)
    out = [f"# plan seed={seed} k={k_builds} epochs={epochs} blocks={blocks} workloads={' '.join(workloads)}"]
    for k in range(1, k_builds + 1):
        out.append(f"B {k} {rng.choice(SIDES)}")
    n = epochs * blocks
    for k in range(1, k_builds + 1):
        for w in workloads:
            cs = cells[w]
            timed = [c for c, f in cs if "timed" in f]
            stage = [c for c, f in cs if "stage" in f]
            first = {}
            for c in timed:
                seq = list(SIDES) * (n // 2) + ([rng.choice(SIDES)] if n % 2 else [])
                rng.shuffle(seq)
                first[c] = seq
            start = rng.choice(SIDES)
            for e in range(1, epochs + 1):
                sf = start if e % 2 == 1 else other(start)
                out.append(f"E {w} {k} {e} {sf}")
                for b in range(1, blocks + 1):
                    order = timed[:]
                    rng.shuffle(order)
                    for c in order:
                        out.append(f"M {w} {k} {e} {b} {c} {first[c][(e - 1) * blocks + b - 1]}")
                for c in stage:
                    out.append(f"S {w} {k} {e} {rng.choice(SIDES)} {c}")
    return out


def cmd_plan(a):
    print("\n".join(make_plan(a.seed, a.k, a.epochs, a.blocks, a.workloads.split(), a.cells)))
    return 0


# ---------------------------------------------------------------- reading a log

def parse_lines(lines):
    header = {"limit": None, "conf": None}
    cells = {}
    rows, notes, refused, builds = [], [], [], []
    for line in lines:
        line = line.rstrip("\n")
        if line.startswith("# build side="):
            kv = dict(x.split("=", 1) for x in line[len("# build "):].split() if "=" in x)
            builds.append({"side": kv["side"], "k": int(kv["k"]), "dir": kv.get("dir"), "text": kv.get("text_sha256")})
            continue
        m = re.match(r"# decision limit_pct=(\S+) conf=(\S+)", line)
        if m:
            header["limit"], header["conf"] = float(m.group(1)), float(m.group(2))
            continue
        m = re.match(r"# cell (\S+) (\S+) (\S+)$", line)
        if m:
            cells[(m.group(1), m.group(2))] = set(m.group(3).split(","))
            continue
        if line.startswith("# refused"):
            refused.append(line)
        elif line.startswith("m "):
            kv = dict(x.split("=", 1) for x in line[2:].split())
            rows.append({"w": kv["w"], "cell": kv["cell"], "k": int(kv["k"]), "epoch": int(kv["epoch"]),
                         "block": int(kv["block"]), "side": kv["side"], "order": int(kv["order"]),
                         "ins": float(kv["instructions"]), "result": kv["result"], "row": len(rows) + 1})
        elif line.startswith("n "):
            head, _, stages = line[2:].partition(" stages=")
            kv = dict(x.split("=", 1) for x in head.split())
            kv["stages"] = stages
            notes.append(kv)
    return header, cells, rows, notes, refused, builds


def read_exclusions(path, nrows):
    drop = {}
    if not path:
        return drop
    for line in open(path):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2 or not parts[0].isdigit():
            sys.exit(f"m5-ci: an exclusion needs a row number and a cause: {line!r}")
        row = int(parts[0])
        if row < 1 or row > nrows:
            sys.exit(f"m5-ci: exclusion of row {row}: the log has {nrows} measurements")
        drop[row] = parts[1]
    return drop


# ---------------------------------------------------------------- the statistics

def pct(x):
    return f"{x:+.3f}%"


def mi(x):
    return f"{x / 1e6:.3f}"


def by_build(rows, w, cell, drop):
    by = {}
    for r in rows:
        if r["w"] == w and r["cell"] == cell and r["row"] not in drop:
            by.setdefault((r["k"], r["side"]), []).append(r["ins"])
    return by


def pair_diffs(by, stat):
    """(ks, per-pair differences in percent, base values, head values) with `stat` of each build's
    measurements; (ks, None, ..) if a build has none."""
    ks = sorted({k for k, _ in by})
    if any((k, s) not in by for k in ks for s in SIDES):
        return ks, None, None, None
    base = [stat(by[(k, "base")]) for k in ks]
    head = [stat(by[(k, "head")]) for k in ks]
    return ks, [(h / b - 1.0) * 100.0 for b, h in zip(base, head)], base, head


def cell_section(rows, w, cell, flags, drop, limit, conf, out, full):
    """Appends one cell's report to out; returns (valid, passed or None)."""
    by = by_build(rows, w, cell, drop)
    ks, d, base, head = pair_diffs(by, st.mean)
    deciding = "decide" in flags
    label = "DECIDES" if deciding else "diagnostic"
    out.append(f"### {w} {cell} [{label}]")
    out.append("")
    if d is None or len(ks) < 2:
        out.append(f"INVALID: need at least two build pairs with measurements on both sides; have pairs {ks}")
        out.append("")
        return False, None
    counts = {k: (len(by[(k, 'base')]), len(by[(k, 'head')])) for k in ks}
    out.append("measurements per build pair (base, head): " + ", ".join(f"{k}: {a}/{b}" for k, (a, b) in counts.items()))
    unbalanced = any(a != b for a, b in counts.values()) or len({a for a, _ in counts.values()}) > 1
    if unbalanced:
        out.append("WARNING: unequal numbers of measurements; the build means are not on the same footing")
    med = pair_diffs(by, st.median)
    out.append("")
    out.append("| pair | base build mean (M) | head build mean (M) | head vs base (mean) | head vs base (median, secondary) |")
    out.append("|---|---|---|---|---|")
    for i, k in enumerate(ks):
        out.append(f"| {k} | {mi(base[i])} | {mi(head[i])} | {pct(d[i])} | {pct(med[1][i])} |")
    mean, sd, se, t, lo, hi = interval(d, conf)
    out.append("")
    out.append(f"unit: the build pair (K = {len(ks)}). D = mean of the pair differences = {pct(mean)}, sd {sd:.3f} pp, SE {se:.3f} pp, "
               f"t({len(ks) - 1}, {conf:g} two-sided) = {t:.3f}, interval [{pct(lo)}, {pct(hi)}]")
    verdict = None
    if deciding:
        verdict = hi <= limit
        out.append(f"decision: upper limit {pct(hi)} {'<=' if verdict else '>'} {pct(limit)} -> {'PASS' if verdict else 'FAIL'}"
                   + ("" if full else " (exclusion-adjusted, for the owner to weigh; the decision is the all-measurements one)"))
        if not verdict:
            if lo > limit:
                out.append("  the whole interval is above the limit: a cost, shown")
            else:
                out.append(f"  inconclusive or a cost: the interval holds values at or below the limit (lower end {pct(lo)})")
            need = builds_needed(mean, sd, conf, limit)
            out.append("  builds per side that would end the interval at or below the limit if D and sd held: "
                       + (str(need) if need else "none (D is at or above the limit, or the spread is zero)"))
    w_ = welch([x for x in base], [x for x in head], conf)
    if w_:
        out.append(f"unpaired sensitivity (Welch, builds as the samples): {pct(w_[0])} [{pct(w_[1])}, {pct(w_[2])}], df {w_[3]:.1f}")
    out.append("")
    if deciding or full:
        out.append("tails, per build (nothing is dropped; the largest values and where they ran):")
        out.append("")
        out.append("| build | n | min (M) | median (M) | mean (M) | max (M) | max/median - 1 | values over median + 2% | largest 3 (epoch.block) |")
        out.append("|---|---|---|---|---|---|---|---|---|")
        for k in ks:
            for s in SIDES:
                v = by[(k, s)]
                md = st.median(v)
                top = sorted(((r["ins"], r["epoch"], r["block"]) for r in rows
                              if (r["w"], r["cell"], r["k"], r["side"]) == (w, cell, k, s) and r["row"] not in drop), reverse=True)[:3]
                over = sum(1 for x in v if x > md * 1.02)
                out.append(f"| {s}-{k} | {len(v)} | {mi(min(v))} | {mi(md)} | {mi(st.mean(v))} | {mi(max(v))} | {pct((max(v) / md - 1) * 100)} | {over} | "
                           + ", ".join(f"{mi(x)} ({e}.{b})" for x, e, b in top) + " |")
        out.append("")
        eps = sorted({r["epoch"] for r in rows if r["w"] == w and r["cell"] == cell})
        out.append("server-start offsets: each epoch's mean against its build's mean (the epoch's two servers are fresh starts)")
        out.append("")
        out.append("| build | " + " | ".join(f"epoch {e}" for e in eps) + " |")
        out.append("|---|" + "---|" * len(eps))
        for k in ks:
            for s in SIDES:
                bm = st.mean(by[(k, s)])
                cells_ = []
                for e in eps:
                    v = [r["ins"] for r in rows if (r["w"], r["cell"], r["k"], r["side"], r["epoch"]) == (w, cell, k, s, e) and r["row"] not in drop]
                    cells_.append(pct((st.mean(v) / bm - 1) * 100) if v else "-")
                out.append(f"| {s}-{k} | " + " | ".join(cells_) + " |")
        out.append("")
        pairs = {}
        for r in rows:
            if (r["w"], r["cell"]) == (w, cell) and r["row"] not in drop:
                pairs.setdefault((r["k"], r["epoch"], r["block"]), {})[r["order"]] = r["ins"]
        eff = [(p[2] / p[1] - 1) * 100 for p in pairs.values() if 1 in p and 2 in p]
        if len(eff) > 1:
            out.append(f"order effect (the run second against the run first in a block, sides mixed by the randomization): {pct(st.mean(eff))} "
                       f"+- {st.stdev(eff) / math.sqrt(len(eff)):.3f} pp over {len(eff)} blocks")
            out.append("")
    return True, verdict


def path_check(builds):
    """The build directories: (lines, problem or None). Each pair's two builds share one directory and
    no two pairs share one, so a path's effect varies across pairs, inside the interval."""
    if not builds:
        return ["build paths: the log has no `# build` lines"], None
    texts = {s: [b["text"] for b in builds if b["side"] == s] for s in SIDES}
    distinct = ", ".join(f"{s} {len(set(texts[s]))} of {len(texts[s])}" for s in SIDES)
    if any(b["dir"] is None for b in builds):
        return [f"build paths: not recorded (m5-paired.sh before per-pair paths built every pair at one path, so a path's "
                f"effect on the difference is common to every pair and outside the interval); distinct __text hashes: {distinct}"], None
    dirs, owners = {}, {}
    for b in builds:
        dirs.setdefault(b["k"], set()).add(b["dir"])
        owners.setdefault(b["dir"], set()).add(b["k"])
    split = sorted(k for k, d in dirs.items() if len(d) > 1)
    shared = sorted(d for d, ks in owners.items() if len(ks) > 1)
    lines = [f"build paths: {len(dirs)} pairs in {len(owners)} directories, one a pair; distinct __text hashes: {distinct}"]
    problem = None
    if split or shared:
        problem = ("pairs built at more than one path: " + ", ".join(map(str, split)) if split else "") + \
                  ("; " if split and shared else "") + \
                  ("a path shared by pairs " + "; ".join(f"{d}: {sorted(owners[d])}" for d in shared) if shared else "")
        lines = [f"build paths: INVALID, {problem} (a path's effect would not vary across pairs as the interval assumes)"]
    return lines, problem


def results_check(rows, cells, drop):
    """Per cell: the set of result digests over both sides. Returns (lines, deciding_cell_differs)."""
    lines, bad = [], False
    for (w, cell), flags in cells.items():
        res = {s: {r["result"] for r in rows if (r["w"], r["cell"], r["side"]) == (w, cell, s)} for s in SIDES}
        union = res["base"] | res["head"]
        if len(union) > 1:
            lines.append(f"RESULTS DIFFER in {w} {cell}: base {sorted(res['base'])}, head {sorted(res['head'])}")
            bad = bad or "decide" in flags
    if not lines:
        lines.append("results: equal in every cell, on both sides, in every measurement")
    return lines, bad


def stage_section(notes, rows, conf, out):
    """The debug_timing stage breakdown: per (workload, cell, stage) the head's instructions against
    the base's, builds as the unit; the first plan of each backend (seq 1, the cache fill) is left
    out as the cold one, and noted."""
    per = {}
    for n in notes:
        if int(n["seq"]) < 2:
            continue
        prev, deltas = 0, {}
        for part in n["stages"].split(", "):
            f = part.split()
            if len(f) != 3:
                continue
            deltas[f[0]] = int(f[2]) - prev
            prev = int(f[2])
        deltas["(total of the stages)"] = prev
        for name, v in deltas.items():
            per.setdefault((n["w"], n["cell"], name, int(n["k"]), n["side"]), []).append(v)
    if not per:
        return
    out.append("## In-planner stages (bitbm25.debug_timing; set_rel_pathlist only, not the planner support)")
    out.append("")
    out.append("Plans 2 to 4 of each stage backend (cache hits), by build pair; head minus base in instructions. Diagnostic, no decision.")
    out.append("")
    keys = sorted({(w, c, s) for (w, c, s, _, _) in per})
    for w, c in sorted({(w, c) for w, c, _ in keys}):
        ref = st.mean([r["ins"] for r in rows if (r["w"], r["cell"], r["side"]) == (w, c, "base")] or [0.0])
        out.append(f"### {w} {c}")
        out.append("")
        out.append("| stage | base mean | head mean | head - base | interval over builds | % of the cell's base total |")
        out.append("|---|---|---|---|---|---|")
        for name in [s for (w2, c2, s) in keys if (w2, c2) == (w, c)]:
            ks = sorted({k for (w2, c2, s, k, _) in per if (w2, c2, s) == (w, c, name)})
            if any((w, c, name, k, s) not in per for k in ks for s in SIDES) or len(ks) < 2:
                out.append(f"| {name} | - | - | - | too few builds | - |")
                continue
            b = [st.mean(per[(w, c, name, k, "base")]) for k in ks]
            h = [st.mean(per[(w, c, name, k, "head")]) for k in ks]
            diff = [y - x for x, y in zip(b, h)]
            mean, sd, se, t, lo, hi = interval(diff, conf)
            share = f"{mean / ref * 100:+.3f}%" if ref else "-"
            out.append(f"| {name} | {st.mean(b):,.0f} | {st.mean(h):,.0f} | {mean:+,.0f} | [{lo:+,.0f}, {hi:+,.0f}] | {share} |")
        out.append("")


def analyze_lines(lines, exclude_path=None):
    header, cells, rows, notes, refused, builds = parse_lines(lines)
    out = []
    problems = []
    if header["limit"] is None:
        return ["INVALID: the log has no `# decision` line"], 2
    limit, conf = header["limit"], header["conf"]
    out.append(f"# M5 analysis: limit {pct(limit)}, confidence {conf:g} two-sided, unit = the build pair, {len(rows)} measurements")
    out.append("")
    if refused:
        problems.append("the run refused: " + "; ".join(refused[:3]))
    if not rows:
        problems.append("no measurements in the log")
    drop = read_exclusions(exclude_path, len(rows))
    res_lines, res_bad = results_check(rows, cells, drop)
    out.extend(res_lines)
    path_lines, path_problem = path_check(builds)
    out.extend(path_lines)
    out.append("")
    if path_problem:
        problems.append("build paths: " + path_problem)
    if res_bad:
        problems.append("results differ in a deciding cell")
    verdicts = {}
    for (w, cell), flags in sorted(cells.items(), key=lambda kv: (kv[0][0], 0 if "decide" in kv[1] else 1, kv[0][1])):
        ok, verdict = cell_section(rows, w, cell, flags, set(), limit, conf, out, True)
        if not ok:
            problems.append(f"{w} {cell}: no valid pairs")
        elif verdict is not None:
            verdicts[(w, cell)] = verdict
    if drop:
        out.append("## Exclusion-adjusted (recorded causes); the decision above does not use these")
        out.append("")
        for row, cause in sorted(drop.items()):
            r = rows[row - 1]
            out.append(f"- row {row} ({r['w']} {r['cell']} pair {r['k']} {r['side']} epoch {r['epoch']} block {r['block']}, {mi(r['ins'])}M): {cause}")
        out.append("")
        for (w, cell), flags in sorted(cells.items()):
            if "decide" in flags:
                cell_section(rows, w, cell, flags, set(drop), limit, conf, out, False)
    stage_section(notes, rows, conf, out)
    if problems:
        out.append("M5 VERDICT: INVALID (" + "; ".join(problems) + ")")
        return out, 2
    ok = all(verdicts.values()) and bool(verdicts)
    out.append("M5 VERDICT: " + ("PASS" if ok else "NOT CLEARED") + " ("
               + ", ".join(f"{w} {c}: {'pass' if v else 'fail'}" for (w, c), v in sorted(verdicts.items())) + ")")
    return out, 0 if ok else 1


def pooled_lines(paths):
    """Several runs' logs as one: every run's pairs, renumbered in order (run 1's 1..K1, then run 2's),
    each build's directory prefixed with its run. Valid only for runs of one contrast, one decision
    line and one set of cells, each run with a fresh path a pair: then pairs from different runs are
    independent draws just as pairs within a run are. Returns (lines, problem or None)."""
    merged, off, first, contrast = [], 0, None, None
    for i, path in enumerate(paths, 1):
        lines = [l.rstrip("\n") for l in open(path, errors="replace")]
        fixed = [l for l in lines if l.startswith("# decision ") or l.startswith("# cell ")]
        head = next((re.search(r": base (\S+), head (\S+) ", l) for l in lines if l.startswith("# M5 paired measurement")), None)
        if first is None:
            first, contrast = fixed, head and head.groups()
            merged.extend(fixed)
        elif fixed != first:
            return [], f"{path}: another decision line or set of cells than {paths[0]}"
        elif not head or head.groups() != contrast:
            return [], f"{path}: another base or head than {paths[0]}"
        builds = [l for l in lines if l.startswith("# build side=")]
        if not builds or any(" dir=" not in l for l in builds):
            return [], f"{path}: no build directories (one path a run): its pairs are not independent of each other"
        ks = [int(m.group(1)) for l in lines for m in [re.search(r" k=(\d+) ", l)] if m and (l.startswith("m ") or l.startswith("n ") or l.startswith("# build side="))]
        merged.extend(l for l in lines if l.startswith("# refused"))
        for l in lines:
            if l.startswith("m ") or l.startswith("n ") or l.startswith("# build side="):
                l = re.sub(r" k=(\d+) ", lambda m: f" k={int(m.group(1)) + off} ", l, count=1)
                merged.append(re.sub(r" dir=(\S+)", rf" dir=run{i}/\1", l, count=1))
        off += max(ks)
    return merged, None


def cmd_analyze(a):
    if len(a.log) == 1:
        out, rc = analyze_lines(open(a.log[0], errors="replace"), a.exclude)
    else:
        lines, problem = pooled_lines(a.log)
        if problem:
            print(f"M5 VERDICT: INVALID (pooling: {problem})")
            return 2
        out, rc = analyze_lines(lines, a.exclude)
        out.insert(0, f"# pooled: {len(a.log)} runs, their pairs renumbered in order: " + ", ".join(p.rsplit('/', 1)[-1] for p in a.log))
    print("\n".join(out))
    return rc


# ---------------------------------------------------------------- the self-test

def cmd_selftest(a):
    for df, want in ((1, 12.706), (2, 4.303), (3, 3.182), (4, 2.776), (9, 2.262), (30, 2.042)):
        got = tq(0.95, df)
        assert abs(got - want) < 2e-3, f"t(0.975, {df}) = {got}, want {want}"
    assert abs(t_quantile(0.95, 5) - 2.015) < 2e-3
    import os
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        p = os.path.join(d, "cells.txt")
        with open(p, "w") as f:
            f.write("c17^^full^^timed,stage,decide^^^^SELECT 1\nc17^^x^^timed^^^^SELECT 2\n")
        one = make_plan(7, 3, 2, 3, ["c17"], p)
        two = make_plan(7, 3, 2, 3, ["c17"], p)
        assert one == two
        for k in (1, 2, 3):
            ms = [l.split() for l in one if l.startswith(f"M c17 {k} ") and l.split()[5] == "full"]
            assert len(ms) == 6 and abs(sum(1 for m in ms if m[6] == "base") - 3) == 0
    rng = random.Random(1)
    lines = ["# decision limit_pct=0.10 conf=0.95", "# cell c17 full timed,stage,decide"]
    for k in (1, 2, 3):
        build_off = rng.gauss(0, 0.05)
        for side in SIDES:
            for e in (1, 2):
                for b in (1, 2):
                    v = 8.4e6 * (1 + build_off / 100 + (0.001 if side == "head" else 0.0) + rng.gauss(0, 0.001))
                    lines.append(f"m w=c17 cell=full k={k} epoch={e} block={b} side={side} order=1 instructions={v:.0f} result=b2:x:1")
    out, rc = analyze_lines(lines)
    text = "\n".join(out)
    assert "M5 VERDICT" in text, text
    assert "build paths: the log has no `# build` lines" in text, text
    print(text)
    selftest_paths()
    print("selftest ok")
    return 0


def synthetic_run(rng, k_builds, per_pair, path_sd, delta, noise=0.0002, n=4):
    """A synthetic log of one run, K pairs: each build's directory (one for the whole run, or one a pair),
    and n measurements a build of a deciding cell. A build path moves the head's count against the
    base's by a draw from N(0, path_sd%) (the layout a path gives: symbol hashes, code placement),
    drawn once for the run or once a pair as the directories say; the true head effect is delta%."""
    lines = ["# decision limit_pct=0.10 conf=0.95", "# cell mixed2 full timed,decide"]
    run_path = rng.gauss(0, path_sd)
    for k in range(1, k_builds + 1):
        path = rng.gauss(0, path_sd) if per_pair else run_path
        d = f"path-{k:06d}" if per_pair else "path-000000"
        for side in SIDES:
            lines.append(f"# build side={side} k={k} commit=c dir={d} seconds=1 library_sha256=x text_sha256={d}{side} text_bytes=1")
            for e in range(1, n + 1):
                shift = (delta + path) / 100 if side == "head" else 0.0
                v = 2.85e8 * (1 + shift + rng.gauss(0, noise))
                lines.append(f"m w=mixed2 cell=full k={k} epoch={e} block=1 side={side} order=1 instructions={v:.0f} result=b2:x:1")
    return lines


def selftest_paths():
    """Per-pair paths: the build-path check, and the interval's coverage of the true effect when a
    path effect is drawn once a pair (inside the interval) against once a run (outside it)."""
    rng = random.Random(60612)
    shared = analyze_lines(synthetic_run(rng, 4, False, 0.2, 0.0))
    assert shared[1] == 2 and "a path shared by pairs path-000000: [1, 2, 3, 4]" in "\n".join(shared[0]), "\n".join(shared[0])
    split = synthetic_run(rng, 3, True, 0.2, 0.0)
    split = [l.replace("k=2 commit=c dir=path-000002", "k=2 commit=c dir=path-000009") if "side=head k=2" in l else l for l in split]
    out = analyze_lines(split)
    assert out[1] == 2 and "pairs built at more than one path: 2" in "\n".join(out[0]), "\n".join(out[0])
    old = [l.replace(" dir=path-000001", "") if l.startswith("# build") else l for l in synthetic_run(rng, 3, True, 0.0, 0.0)]
    old = [l for l in old if not l.startswith("# build") or "k=1" in l]
    assert "build paths: not recorded" in "\n".join(analyze_lines(old)[0])
    ok = analyze_lines(synthetic_run(rng, 4, True, 0.2, 0.0))
    assert "build paths: 4 pairs in 4 directories, one a pair; distinct __text hashes: base 4 of 4, head 4 of 4" in "\n".join(ok[0]), "\n".join(ok[0])
    # coverage of the true effect (0) by the 95% interval, K = 6, path sd 0.2%, noise 0.02% a measurement
    cover = {}
    for per_pair in (True, False):
        hit = 0
        for _ in range(300):
            text = "\n".join(analyze_lines(synthetic_run(rng, 6, per_pair, 0.2, 0.0))[0])
            m = re.search(r"interval \[([-+][\d.]+)%, ([-+][\d.]+)%\]", text)
            hit += float(m.group(1)) <= 0.0 <= float(m.group(2))
        cover[per_pair] = hit / 300
    print(f"selftest: coverage of the true effect by the 95% interval over 300 runs of K = 6 with a path effect of sd 0.2%: "
          f"a path a pair {cover[True]:.3f}, one path a run {cover[False]:.3f}")
    assert cover[True] >= 0.90, cover
    assert cover[False] <= 0.30, cover
    # pooling: two runs of 3 pairs read as one of 6, pairs and directories renumbered; a one-path log refused
    import os
    import tempfile
    with tempfile.TemporaryDirectory() as d:
        paths = []
        for i, per_pair in enumerate((True, True, False)):
            paths.append(os.path.join(d, f"r{i}.log"))
            with open(paths[-1], "w") as f:
                f.write("# M5 paired measurement t: base aaa, head bbb (from x), started now\n")
                f.write("\n".join(synthetic_run(rng, 3, per_pair, 0.2, 0.0)) + "\n")
        lines, problem = pooled_lines(paths[:2])
        text = "\n".join(analyze_lines(lines)[0])
        assert problem is None and "build paths: 6 pairs in 6 directories, one a pair" in text and "(K = 6)" in text, text
        # a run at one path, pooled: its pairs share a directory, which the analysis refuses
        lines, problem = pooled_lines(paths[1:])
        out, rc = analyze_lines(lines)
        assert problem is None and rc == 2 and "a path shared by pairs run2/path-000000: [4, 5, 6]" in "\n".join(out), "\n".join(out)
        # a log of the old tool (no directories) is not pooled
        with open(paths[2], "w") as f:
            f.write("# M5 paired measurement t: base aaa, head bbb (from x), started now\n")
            f.write("\n".join(l.replace(" dir=path-000000", "") for l in synthetic_run(rng, 3, False, 0.2, 0.0)) + "\n")
        assert "no build directories" in (pooled_lines(paths)[1] or ""), pooled_lines(paths)[1]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("plan")
    p.add_argument("--seed", type=int, required=True)
    p.add_argument("--k", type=int, required=True)
    p.add_argument("--epochs", type=int, required=True)
    p.add_argument("--blocks", type=int, required=True)
    p.add_argument("--workloads", required=True)
    p.add_argument("--cells", required=True)
    p.set_defaults(fn=cmd_plan)
    p = sub.add_parser("analyze")
    p.add_argument("log", nargs="+", help="a run's log; several: their pairs pooled (runs with a fresh path a pair)")
    p.add_argument("--exclude")
    p.set_defaults(fn=cmd_analyze)
    p = sub.add_parser("selftest")
    p.set_defaults(fn=cmd_selftest)
    a = ap.parse_args()
    sys.exit(a.fn(a))


if __name__ == "__main__":
    main()
