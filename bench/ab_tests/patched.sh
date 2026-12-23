#!/bin/sh
# An engine A/B side whose commit patches rust-stemmers to its vendor/ copy builds with that copy
# (the engine's [patch.crates-io] doesn't reach a bench crate, a workspace of its own), and is
# measured. 36812b9 and d76ea6a are the sides the fix round's engine A/B refused.
T=patched
. "$(dirname "$0")/common.sh"
c1=36812b9 c2=d76ea6a
"$REPO/bench/engine_ab/ab.sh" patched 1 a=$c1 b=$c2 >"$WORK/patched.out" 2>&1 || fail "the run failed: $(tail -3 "$WORK/patched.out")"
log=$(ls "$AB_LOGS"/ab-patched-*.log 2>/dev/null | head -1)
for side in a b; do
	grep -q "^# $side=.*Compiling rust-stemmers v1.2.0 ([^)]*/$side/vendor/rust-stemmers)" "$log" 2>/dev/null || fail "side $side was not built with its vendored rust-stemmers"
done
grep -q "^round=1 " "$log" 2>/dev/null || fail "no round was measured"
finish
