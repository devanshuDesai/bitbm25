#!/bin/sh
# fixes-fr2 finding 9: the analysis A/B requires equal results, round by round. A run whose sides'
# results differ, or whose sides' results swap between rounds (equal as sets), says so and fails;
# a run whose results agree passes.
T=results
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
export AB_CASES="analyze|standard|en"
"$REPO/bench/analysis_ab/ab.sh" agree 2 a=$c1 b=$c2 >"$WORK/agree.out" 2>&1 || fail "a run whose results agree failed: $(tail -3 "$WORK/agree.out")"
grep -q "^# median .*results equal" "$AB_LOGS"/ab-agree-*.log 2>/dev/null || fail "a run whose results agree is not reported equal"
FAKE_CARGO_RESULT=source "$REPO/bench/analysis_ab/ab.sh" sides 2 a=$c1 b=$c2 >"$WORK/sides.out" 2>&1 && fail "a run whose sides' results differ succeeded"
grep -q "^# median .*results DIFFER" "$AB_LOGS"/ab-sides-*.log 2>/dev/null || fail "a run whose sides' results differ is not reported different"
FAKE_RESULT_COUNTER=$WORK/counter "$REPO/bench/analysis_ab/ab.sh" swap 2 a=$c1 b=$c2 >"$WORK/swap.out" 2>&1 && fail "a run whose results swap sides between rounds succeeded"
grep -q "^# median .*results DIFFER" "$AB_LOGS"/ab-swap-*.log 2>/dev/null || fail "a run whose results swap sides between rounds is not reported different"
finish
