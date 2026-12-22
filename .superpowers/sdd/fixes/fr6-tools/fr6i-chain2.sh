#!/bin/sh
# fr6i-chain2.sh WAITPID...: fixes-fr6 phase 2i, the second fix, once WAITPID... (the localization
# run) have exited: a compile check of the working tree's pg/src/page/meta.rs (the metapage decoded
# in place, the recovery ask out of line), its commit, the recovery tests (block_access_tests,
# planning_again_reads_no_recovery_state), the planner-only A/B of it against 98eb1cb
# (fr6i-plan.sh r2, fr6-plan-cells.txt, K=8, epochs 8, seed 61226), then the Postgres part of the
# close and the warnings on it (logs/fr6-close3-*). Stops at the first step that isn't as expected.
# Log: logs/fr6-p2i-chain2.log.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=$X/logs
LOG=$L/fr6-p2i-chain2.log
say() { echo "$(date '+%F %T') $*" >>$LOG; }
stop() { say "STOPPED: $*"; exit 2; }
for p in "$@"; do
	while kill -0 "$p" 2>/dev/null; do sleep 30; done
done
say "processes $* have exited"
cd $W || stop "no worktree"
[ "$(git rev-parse --abbrev-ref HEAD)" = piece-fixes ] || stop "not on piece-fixes"
[ "$(git status --porcelain --untracked-files=no)" = " M pg/src/page/meta.rs" ] || stop "tracked changes other than pg/src/page/meta.rs: $(git status --porcelain --untracked-files=no | tr '\n' ' ')"
room
echo "# $(git rev-parse --short HEAD) + pg/src/page/meta.rs; $(date '+%F %T'); cargo check pg18, pg18 pg_test" >$L/fr6-p2i-check2.log
/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $W/pg && env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo check --features pg18 --no-default-features >>$L/fr6-p2i-check2.log 2>&1 && env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo check --features 'pg18 pg_test' --no-default-features --tests >>$L/fr6-p2i-check2.log 2>&1; echo rc=\$? >>$L/fr6-p2i-check2.log"
tail -1 $L/fr6-p2i-check2.log | grep -qx 'rc=0' || stop "compile check failed (logs/fr6-p2i-check2.log)"
say "compile check: $(grep -c '^warning' $L/fr6-p2i-check2.log) warning lines"
commit() { # MESSAGE FILE...
	m=$1
	shift
	git add -- "$@" || return 1
	for i in 1 2 3 4 5; do
		git commit -q -m "$m" -- "$@" && return 0
		sleep 5
	done
	return 1
}
commit "Fix a metapage read's leftover cost (fr6 phase 2i): decode in place, ask recovery out of line

After 5f44251 the planner-only A/B still put case 17's WHERE alone
(nocalls50) at +0.079% [+0.037%, +0.122%] against 98eb1cb, about 670
instructions a plan. The disassembly of the A/B's own libraries shows two
costs in every metapage read, eleven reads a plan:

- read_meta_as built Meta { read_in_recovery, ..decode(..) }: decode
  returned the struct and the update copied it whole, 22 instructions;
- read_meta inlined recovery_in_progress's guarded RecoveryInProgress()
  call, so even the answered-already path saved and restored six
  register pairs around a call to read_meta_as, about 25 instructions.

decode now takes the flag and builds Meta where it is returned, and
recovery_in_progress is inlined down to a load and a branch, its ask of
Postgres in a cold function (ask_recovery). Behavior is unchanged: the
same answers, the same one ask until recovery is over.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>" pg/src/page/meta.rs || stop "fix commit"
FIX=$(git rev-parse --short HEAD)
say "fix commit $FIX"
pgt() { # NAME FILTER: logs/fr6-p2i-NAME.log
	log=$L/fr6-p2i-$1.log
	echo "# $(git rev-parse --short HEAD) $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T'); cargo pgrx test pg18 $2" >$log
	room
	/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $W/pg && env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 $2 >>$log 2>&1; echo rc=\$? >>$log"
	tail -1 $log | grep -qx 'rc=0'
}
pgt green2 planning_again_reads_no_recovery_state || stop "planning_again_reads_no_recovery_state (logs/fr6-p2i-green2.log)"
say "GREEN planning_again_reads_no_recovery_state: $(grep -m1 '^test result' $L/fr6-p2i-green2.log)"
pgt blocks2 block_access_tests || stop "block_access_tests (logs/fr6-p2i-blocks2.log)"
say "block_access_tests: $(grep -m1 '^test result' $L/fr6-p2i-blocks2.log)"

sh $T/fr6i-plan.sh r2 8 8 61226 $FIX >$L/fr6-p2i-ab2-driver.log 2>&1
say "planner-only A/B r2 rc=$? ($(tail -1 $L/fr6-p2i-ab2-driver.log)): $(grep 'M5 VERDICT' $L/fr6-p2i-ab2-driver.log | cut -c1-200)"

FR6_CLOSE_TAG=3 PART=pg sh $T/fr6-close.sh >$L/fr6-close3-driver.log 2>&1
FR6_CLOSE_TAG=3 PART=engine FR6_CLOSE_SKIP="engine-test merge-memory pkg-memory pkg-lib" sh $T/fr6-close.sh >>$L/fr6-close3-driver.log 2>&1
say "close3: $(tr '\n' ' ' <$L/fr6-close3-driver.log | cut -c1-300)"
say "done"
