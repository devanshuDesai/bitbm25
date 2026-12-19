#!/bin/sh
# fixes-fr2 finding 9: the analysis A/B requires equal results, round by round. A run whose sides'
# results differ, or whose sides' results swap between rounds (equal as sets), or whose results
# change between rounds equal on both sides (each side's against its own first round: fixes-fr3
# Minor 4), says so and fails; a run whose results agree passes.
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
FAKE_ROUND_COUNTER=$WORK/rounds "$REPO/bench/analysis_ab/ab.sh" rounds 2 a=$c1 b=$c2 >"$WORK/rounds.out" 2>&1 && fail "a run whose results change between rounds, equal on both sides, succeeded"
grep -q "^# median .*results DIFFER (round 2: a and its round 1; round 2: b and its round 1)" "$AB_LOGS"/ab-rounds-*.log 2>/dev/null || fail "a run whose results change between rounds, equal on both sides, is not reported different against each side's first round"
finish
