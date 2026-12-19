#!/bin/sh
# fixes-fr2 measured Postgres A/Bs, 6 rounds, two runs each: the highlight workloads, HEAD ($1)
# against 36812b9 and against 98eb1cb; the mixed workloads against 98eb1cb (their setup's header:
# 36812b9 crashes or binds them differently)
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
export BUILD_LOCK=$LOCK AB_LOGS=$W/../bitbm25-fixes/.superpowers/sdd/fixes/logs AB_DIR=$W/target/ab-pg AB_PORT=29951
X=$W/../bitbm25-fixes/.superpowers/sdd/fixes
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
for run in 1 2; do
	for base in 36812b9 98eb1cb; do
		pause
		AB_SETUP=$X/fr2-ab-highlight-setup.sql AB_CASES=$X/fr2-ab-highlight-cases.txt "$W/bench/pg_ab/ab.sh" fr2-highlight-$base-$run 6 base=$base head=$HEAD
		echo "highlight $base run $run rc=$?"
	done
	pause
	AB_SETUP=$X/fr2-ab-mixed-setup.sql AB_CASES=$X/fr2-ab-mixed-cases.txt "$W/bench/pg_ab/ab.sh" fr2-mixed-98eb1cb-$run 6 base=98eb1cb head=$HEAD
	echo "mixed 98eb1cb run $run rc=$?"
done
