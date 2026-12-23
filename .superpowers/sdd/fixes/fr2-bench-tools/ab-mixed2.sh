#!/bin/sh
# fixes-fr2 measured Postgres A/B, 6 rounds: the mixed set's case 2 (a bound snippet of 1,600
# 8-word jsonb titles) alone, HEAD ($1) against BASE ($2), on ports $3 and $3 + 1, to place its cost
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
BASE=${2:?base commit}
export BUILD_LOCK=$LOCK AB_LOGS=$W/../bitbm25-fixes/.superpowers/sdd/fixes/logs AB_DIR=$W/target/ab-pg AB_PORT=${3:?port}
X=$W/../bitbm25-fixes/.superpowers/sdd/fixes
while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done
AB_SETUP=$X/fr2-ab-mixed-setup.sql AB_CASES=$X/fr2-ab-mixed2-cases.txt "$W/bench/pg_ab/ab.sh" fr2-mixed2-$BASE-$HEAD 6 base=$BASE head=$HEAD
echo "mixed2 $BASE $HEAD rc=$?"
