#!/bin/sh
# fixes-fr1 engine A/B, head e33a65e (engine sources as d76ea6a) against 36812b9, two runs, the fixed engine_ab
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr1-tools/env.sh
F=$W/.superpowers/sdd/fixes
export BUILD_LOCK=$LOCK AB_LOGS=$F/logs
quiet() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
for run in 1 2; do
	quiet; AB_DIR=$W/target/ab-engine $W/bench/engine_ab/ab.sh fr1-engine-patched-$run 6 base=36812b9 head=e33a65e; echo "engine_ab $run rc=$?"
done
