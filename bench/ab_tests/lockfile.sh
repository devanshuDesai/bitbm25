#!/bin/sh
# I5: an analysis A/B side builds against its commit's Cargo.lock, prints the registry versions it
# resolved, and is not measured when its build resolved a version that lock doesn't pin.
T=lockfile
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
"$REPO/bench/analysis_ab/ab.sh" pinned 1 a=$c1 b=$c2 >"$WORK/pinned.out" 2>&1 || fail "the pinned run failed: $(tail -3 "$WORK/pinned.out")"
log=$(ls "$AB_LOGS"/ab-pinned-*.log 2>/dev/null | head -1)
for side in a b; do
	grep -q "^# $side=.*registry packages, each as its Cargo.lock pins: .*unicode-segmentation 1\." "$log" || fail "side $side names no resolved versions pinned by its Cargo.lock"
done
FAKE_CARGO_RESOLVE="unicode-segmentation 9.9.9" "$REPO/bench/analysis_ab/ab.sh" unpinned 1 a=$c1 b=$c2 >"$WORK/unpinned.out" 2>&1 && fail "a side that resolved unicode-segmentation 9.9.9 was measured"
grep -q "not pinned: unicode-segmentation 9.9.9" "$WORK/unpinned.out" || fail "the refusal names no unpinned package: $(tail -3 "$WORK/unpinned.out")"
! ls "$AB_LOGS"/ab-unpinned-*.log >/dev/null 2>&1 || ! grep -q "^round=" "$AB_LOGS"/ab-unpinned-*.log || fail "the unpinned run measured rounds"
finish
