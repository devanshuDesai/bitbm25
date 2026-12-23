#!/bin/sh
# fixes-fr8: the Linux engine harness (fr7-tools/linux/analysis_ab.sh) under AB_COUNTER=callgrind,
# with no perf, as far as it can be checked away from Linux. bench/ab_tests' stand-in cargo makes
# the bench programs; a stand-in valgrind runs the program it is given and writes callgrind's
# output file. The harness must take each phase's count from that file, never the program's own,
# and must refuse where valgrind fails or writes no summary. (The program itself opens
# perf_event_open only where AB_COUNTER isn't callgrind: linux/analysis_main.rs, COUNTER.)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
export FR6_LOCK_HELD=1
. $X/fr6-tools/fr6-env.sh
L=$X/fr7-tools/linux
WORK=$(mktemp -d "$X/fr7-tmp/cg-XXXXXX")
rc=0
fail() { echo "FAIL callgrind: $*"; rc=1; }
mkdir "$WORK/bin"
cat >"$WORK/bin/valgrind" <<'EOS'
#!/bin/sh
echo "$*" >>"$CG_ARGS"
[ "${CG_FAKE:-}" != fail ] || { echo "valgrind: fake failure marker" >&2; exit 1; }
while :; do
	case $1 in
	--callgrind-out-file=*) out=${1#*=} ;;
	--*) ;;
	*) break ;;
	esac
	shift
done
[ "$AB_COUNTER" = callgrind ] || { echo "the program would open perf_event_open" >&2; exit 1; }
"$@" || exit $?
n=777001
{
	printf '# callgrind format\nversion: 1\ncreator: callgrind-3.25.1\npid: 1\ncmd: %s\npart: 1\n\n\ndesc: Trigger: Program termination\n\npositions: line\nevents: Ir\n' "$*"
	[ "${CG_FAKE:-}" = nosummary ] || echo "summary: $n"
	printf '\n\nfn=(1) ab_phase\n1 %s\n\ntotals: %s\n' $n $n
} >"$out"
EOS
chmod +x "$WORK/bin/valgrind"
export PATH=$WORK/bin:$W/bench/ab_tests/fake:$PATH CG_ARGS=$WORK/args
export BENCH_LOCK=$WORK/bench.lock AB_DIR=$WORK/ab AB_LOGS=$WORK/logs AB_COUNTER=callgrind
export AB_HARNESS=$W/bench/analysis_ab AB_MAIN=$L/analysis_main.rs AB_FEATURES='"icu", "jieba", "chinese-convert"'
AB_CASES=$(printf 'analyze|standard|en\nhighlight|standard|zz|dense')
export AB_CASES
unset BUILD_LOCK
sh "$L/analysis_ab.sh" cg 2 a=e1f98c7 b=8c2905c >"$WORK/out" 2>&1 || fail "the run: $(tail -3 "$WORK/out")"
log=$(/bin/ls "$AB_LOGS"/ab-cg-*.log | head -1)
n=$(grep -c '^round=.* phase_instructions=777001$' "$log")
[ "$n" = 8 ] || fail "$n of 8 measurements took callgrind's count: $(grep '^round=' "$log" | head -2)"
grep -q '^# counter: callgrind' "$log" || fail "the log doesn't name the counter"
[ "$(grep -c '^# median .*results equal' "$log")" = 2 ] || fail "not two medians: $(grep '^# median' "$log")"
grep -qv -- '--tool=callgrind --collect-atstart=no --toggle-collect=ab_phase ' "$CG_ARGS" && fail "valgrind's arguments: $(head -1 "$CG_ARGS")"
CG_FAKE=fail sh "$L/analysis_ab.sh" cgfail 1 a=e1f98c7 b=8c2905c >"$WORK/out" 2>&1 && fail "a run whose valgrind failed was measured"
grep -q 'fake failure marker' "$WORK/out" || fail "the refusal doesn't keep valgrind's message: $(tail -3 "$WORK/out")"
CG_FAKE=nosummary sh "$L/analysis_ab.sh" cgnone 1 a=e1f98c7 b=8c2905c >"$WORK/out" 2>&1 && fail "a run without callgrind's summary was measured"
grep -q 'callgrind wrote no summary' "$WORK/out" || fail "the refusal doesn't say there was no summary: $(tail -3 "$WORK/out")"
grep -q '#\[no_mangle\]' "$L/analysis_main.rs" && grep -q 'fn ab_phase' "$L/analysis_main.rs" || fail "analysis_main.rs has no ab_phase to toggle on"
[ $rc != 0 ] || echo "PASS callgrind"
exit $rc
