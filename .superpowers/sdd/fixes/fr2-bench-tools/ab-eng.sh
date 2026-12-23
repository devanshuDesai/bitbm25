#!/bin/sh
# fixes-fr2 measured analysis and engine A/Bs, 6 rounds, two runs each: HEAD ($1) against 36812b9
# and against 98eb1cb
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
export BUILD_LOCK=$LOCK AB_LOGS=$W/../bitbm25-fixes/.superpowers/sdd/fixes/logs
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
for run in 1 2; do
	for base in 36812b9 98eb1cb; do
		pause
		AB_DIR=$W/target/ab-analysis "$W/bench/analysis_ab/ab.sh" fr2-analysis-$base-$run 6 base=$base head=$HEAD
		echo "analysis $base run $run rc=$?"
		pause
		AB_DIR=$W/target/ab-engine "$W/bench/engine_ab/ab.sh" fr2-engine-$base-$run 6 base=$base head=$HEAD
		echo "engine $base run $run rc=$?"
	done
done
