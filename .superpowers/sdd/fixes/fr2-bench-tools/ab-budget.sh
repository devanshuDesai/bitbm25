#!/bin/sh
# fixes-fr2 measured Postgres A/B, 6 rounds, two runs: the highlight workloads, HEAD ($1) against
# a8f4bb2 (finding 2's parent): what the budget check and the rest of finding 2 cost each case
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
export BUILD_LOCK=$LOCK AB_LOGS=$W/../bitbm25-fixes/.superpowers/sdd/fixes/logs AB_DIR=$W/target/ab-pg AB_PORT=29961
X=$W/../bitbm25-fixes/.superpowers/sdd/fixes
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
for run in 1 2; do
	pause
	AB_SETUP=$X/fr2-ab-highlight-setup.sql AB_CASES=$X/fr2-ab-highlight-cases.txt "$W/bench/pg_ab/ab.sh" fr2-budget-a8f4bb2-$run 6 base=a8f4bb2 head=$HEAD
	echo "budget a8f4bb2 run $run rc=$?"
done
