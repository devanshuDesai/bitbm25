#!/bin/sh
# fixes-fr1 A/Bs, head d76ea6a against 36812b9, two runs each, the fixed harnesses
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr1-tools/env.sh
F=$W/.superpowers/sdd/fixes
export BUILD_LOCK=$LOCK AB_LOGS=$F/logs PG_CONFIG=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config
quiet() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
for run in 1 2; do
	quiet; AB_DIR=$W/target/ab-pg AB_SETUP=$F/fr1-ab-highlight-setup.sql AB_CASES=$F/fr1-ab-highlight-cases.txt $W/bench/pg_ab/ab.sh fr1-highlight-$run 6 base=36812b9 head=d76ea6a; echo "pg_ab $run rc=$?"
done
for run in 1 2; do
	quiet; AB_DIR=$W/target/ab-analysis $W/bench/analysis_ab/ab.sh fr1-analysis-$run 6 base=36812b9 head=d76ea6a; echo "analysis_ab $run rc=$?"
done
for run in 1 2; do
	quiet; AB_DIR=$W/target/ab-engine $W/bench/engine_ab/ab.sh fr1-engine-$run 6 base=36812b9 head=d76ea6a; echo "engine_ab $run rc=$?"
done
