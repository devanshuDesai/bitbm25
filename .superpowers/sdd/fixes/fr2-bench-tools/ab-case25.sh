#!/bin/sh
# fixes-fr2 measured Postgres A/B, 6 rounds: highlight case 25 (insert 4,000 rows, delete a third,
# vacuum, query) cut at each statement, HEAD ($1) against BASE ($2), to place its cost
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
BASE=${2:?base commit}
export BUILD_LOCK=$LOCK AB_LOGS=$W/../bitbm25-fixes/.superpowers/sdd/fixes/logs AB_DIR=$W/target/ab-pg AB_PORT=29971
X=$W/../bitbm25-fixes/.superpowers/sdd/fixes
while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done
AB_SETUP=$X/fr2-ab-highlight-setup.sql AB_CASES=$X/fr2-ab-case25-cases.txt "$W/bench/pg_ab/ab.sh" fr2-case25-$BASE-$HEAD 6 base=$BASE head=$HEAD
echo "case25 $BASE $HEAD rc=$?"
