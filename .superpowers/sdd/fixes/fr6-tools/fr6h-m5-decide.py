#!/usr/bin/env python3
"""fr6h-m5-decide.py LOG [LOG...]: fixes-fr6 phase 2h, the coordinator's ruling on M5 (it replaces the
three-run design of e6ebb6e), applied to case 17 (c17 full) of one M5 run, or of several runs pooled
(m5-ci.py's pooled_lines). The unit is the build pair, each at its own path; D_k is pair k's
100 * (head build mean / base build mean - 1); the interval is m5-ci.py's two-sided 95% t interval of
their mean; spread = max D_k - min D_k. In order of precedence:

  (b) REGRESSION   the interval excludes 0 with the head slower (lower end > 0): stop, report at once.
  (a) ARTIFACT     the interval includes 0 and spread >= 0.96% (916ddf8's case 17 difference): a
                   layout artifact; stop.
  (c) INCONCLUSIVE the interval includes 0, spread < 0.96% and upper end >= +0.5%: run r2 and r3 and
                   decide on the pooled interval under the same rules (once pooled, (c) is final).
      NO SLOWDOWN  the interval includes 0, spread < 0.96% and upper end < +0.5% (no slowdown of 0.5%
                   or more), or the interval lies below 0: conclusive; stop.

Beside the verdict: sd, the pre-registered decision at +0.1% (pass iff the upper end <= +0.1%), and
mixed case 2's (mixed2 full) D and interval from the same run(s). Exit 0: conclusive, stop; 10: (c),
run r2 and r3; 2: the run is invalid (m5-ci.py analyze's own checks), nothing decided."""
import importlib.util
import os
import statistics as st
import sys

SPREAD, UPPER = 0.96, 0.5
here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("m5ci", os.path.join(here, "m5-ci.py"))
m5 = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m5)

paths = sys.argv[1:]
if len(paths) == 1:
    lines = [l.rstrip("\n") for l in open(paths[0], errors="replace")]
else:
    lines, problem = m5.pooled_lines(paths)
    if problem:
        print(f"M5 RULING: INVALID (pooling: {problem})")
        sys.exit(2)
out, rc = m5.analyze_lines(lines)
if rc == 2:
    print("M5 RULING: INVALID, nothing decided (m5-ci.py analyze):")
    print("\n".join(l for l in out if "INVALID" in l or "VERDICT" in l))
    sys.exit(2)
header, cells, rows, notes, refused, builds = m5.parse_lines(lines)
conf, limit = header["conf"], header["limit"]


def cell(w, c):
    ks, d, base, head = m5.pair_diffs(m5.by_build(rows, w, c, set()), st.mean)
    mean, sd, se, t, lo, hi = m5.interval(d, conf)
    return ks, d, mean, sd, lo, hi


print(f"# M5 ruling on {', '.join(os.path.basename(p) for p in paths)}")
ks, d, mean, sd, lo, hi = cell("c17", "full")
spread = max(d) - min(d)
print("c17 full D_k: " + ", ".join(f"{k}: {x:+.3f}%" for k, x in zip(ks, d)))
print(f"c17 full: K = {len(ks)}, D = {mean:+.3f}%, sd {sd:.3f} pp, {conf:g} interval [{lo:+.3f}%, {hi:+.3f}%], "
      f"spread (max - min D_k) {spread:.3f} pp")
if lo > 0:
    verdict, code = "(b) REGRESSION: the interval excludes 0 with the head slower; stop, report at once", 0
elif hi < 0:
    verdict, code = "NO SLOWDOWN: the interval lies below 0 (the head faster); stop", 0
elif spread >= SPREAD:
    verdict, code = f"(a) ARTIFACT: the interval includes 0 and the spread {spread:.3f} >= {SPREAD} pp; a layout artifact; stop", 0
elif hi >= UPPER:
    final = len(paths) > 1
    verdict = (f"(c) INCONCLUSIVE: the interval includes 0, spread {spread:.3f} < {SPREAD} pp, upper end {hi:+.3f}% >= +{UPPER}%"
               + ("; pooled, so final" if final else "; run r2 and r3"))
    code = 0 if final else 10
else:
    verdict, code = (f"NO SLOWDOWN of {UPPER}% or more: the interval includes 0, spread {spread:.3f} < {SPREAD} pp, "
                     f"upper end {hi:+.3f}% < +{UPPER}%; stop"), 0
print(f"M5 RULING (case 17): {verdict}")
print(f"pre-registered decision at +{limit:g}%: upper end {hi:+.3f}% -> {'PASS' if hi <= limit else 'FAIL'}")
ks2, d2, mean2, sd2, lo2, hi2 = cell("mixed2", "full")
print(f"mixed2 full: K = {len(ks2)}, D = {mean2:+.3f}%, sd {sd2:.3f} pp, {conf:g} interval [{lo2:+.3f}%, {hi2:+.3f}%], "
      f"spread {max(d2) - min(d2):.3f} pp; pre-registered decision at +{limit:g}%: {'PASS' if hi2 <= limit else 'FAIL'}")
sys.exit(code)
