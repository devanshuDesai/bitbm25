#!/bin/sh
# fr6i-chain.sh WAITPID...: fixes-fr6 phase 2i, run once the close's processes WAITPID... have
# exited: the test commit (fr6i-red.py) and its RED, the fix commit (fr6i-fix.py) and its GREEN
# (cargo pgrx test pg18 of the one test, under the shared build lock), the planner-only A/B of the
# fix against 98eb1cb (fr6i-plan.sh r1, K=8, epochs 8, seed 61224), then the Postgres part of the
# close and the warnings again on the fix (logs/fr6-close2-*). Stops at the first step that isn't as
# expected. Log: logs/fr6-p2i-chain.log.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=$X/logs
LOG=$L/fr6-p2i-chain.log
say() { echo "$(date '+%F %T') $*" >>$LOG; }
stop() { say "STOPPED: $*"; exit 2; }
for p in "$@"; do
	while kill -0 "$p" 2>/dev/null; do sleep 30; done
done
say "close processes $* have exited"
cd $W || stop "no worktree"
[ "$(git rev-parse --abbrev-ref HEAD)" = piece-fixes ] || stop "not on piece-fixes"
[ "$(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')" = 0 ] || stop "tracked changes before the test commit"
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
pgt() { # NAME: the one test, logs/fr6-p2i-NAME.log
	log=$L/fr6-p2i-$1.log
	echo "# $(git rev-parse --short HEAD) $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T'); cargo pgrx test pg18 planning_again_reads_no_recovery_state" >$log
	room
	/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $W/pg && env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 planning_again_reads_no_recovery_state >>$log 2>&1; echo rc=\$? >>$log"
}

python3 $T/fr6i-red.py || stop "fr6i-red.py"
commit "Test the planner's recovery-state reads (fr6 phase 2i): ten plans after the first ask none

r1b's in-hook stage counts put +2.2K instructions a plan on case 17's
WHERE alone (c17 nocalls), positive in all 8 build pairs: a metapage
read costs about 160 instructions more than at 98eb1cb, its pgrx-guarded
RecoveryInProgress() call, and a plan reads the metapage about twelve
times. plan_tests::planning_again_reads_no_recovery_state counts those
calls in test builds (testing::recovery_reads) over ten plans after a
first, and fails while every read asks.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>" pg/src/testing.rs pg/src/page/meta.rs pg/src/plan_tests.rs || stop "test commit"
say "test commit $(git rev-parse --short HEAD)"
pgt red
grep -q 'ten plans after the first asked for the recovery state' $L/fr6-p2i-red.log && ! tail -1 $L/fr6-p2i-red.log | grep -qx 'rc=0' || stop "RED not as expected (logs/fr6-p2i-red.log)"
say "RED: $(grep -m1 -A2 'ten plans after the first asked' $L/fr6-p2i-red.log | tr '\n' ' ' | cut -c1-300)"

python3 $T/fr6i-fix.py || stop "fr6i-fix.py"
commit "Fix the planner's metapage reads (fr6 phase 2i): stop asking the recovery state once it is over

Since rounds 2-5 every read_meta called recovery_in_progress(), a
pgrx-guarded pg_sys::RecoveryInProgress() (sigsetjmp, thread check,
exception stack swap): about 160 instructions a read, twelve reads a
plan of case 17's WHERE, about +0.17% of that EXPLAIN by the stage
counts. It now asks until
Postgres says recovery is over and then answers false with no call. The
answer is exact: a backend never sees recovery resume, and Postgres's
own RecoveryInProgress caches the same in LocalRecoveryInProgress. A
reader in recovery still asks on every read; the test GUC
bitbm25.test_metapage_in_recovery is read first, as before.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>" pg/src/page/meta.rs || stop "fix commit"
FIX=$(git rev-parse --short HEAD)
say "fix commit $FIX"
pgt green
tail -1 $L/fr6-p2i-green.log | grep -qx 'rc=0' || stop "GREEN not as expected (logs/fr6-p2i-green.log)"
say "GREEN: $(grep -m1 'planning_again_reads_no_recovery_state' $L/fr6-p2i-green.log | cut -c1-200)"

sh $T/fr6i-plan.sh r1 8 8 61224 $FIX >$L/fr6-p2i-ab-driver.log 2>&1
say "planner-only A/B r1 rc=$? ($(tail -1 $L/fr6-p2i-ab-driver.log)): $(grep 'M5 VERDICT' $L/fr6-p2i-ab-driver.log | cut -c1-200)"

FR6_CLOSE_TAG=2 PART=pg sh $T/fr6-close.sh >$L/fr6-close2-driver.log 2>&1
FR6_CLOSE_TAG=2 PART=engine FR6_CLOSE_SKIP="engine-test merge-memory pkg-memory pkg-lib" sh $T/fr6-close.sh >>$L/fr6-close2-driver.log 2>&1
say "close2: $(tr '\n' ' ' <$L/fr6-close2-driver.log | cut -c1-300)"
say "done"
