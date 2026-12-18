#!/bin/sh
# fixes-fr2 smoke run of the analysis A/B's workloads: one round, 36812b9 against 98eb1cb
. "$(dirname "$0")/env.sh"
while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done
export BUILD_LOCK=$LOCK AB_LOGS=$W/.superpowers/sdd/fixes/logs
AB_DIR=$W/target/ab-analysis "$W/bench/analysis_ab/ab.sh" fr2-smoke-analysis 1 base=36812b9 head=98eb1cb
echo "analysis_ab rc=$?"
