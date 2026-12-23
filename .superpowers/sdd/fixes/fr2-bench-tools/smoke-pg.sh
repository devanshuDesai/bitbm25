#!/bin/sh
# fixes-fr2 smoke runs of the Postgres A/B's workloads, one round each: the highlight pair, 36812b9
# against 98eb1cb; the mixed pair, 98eb1cb against itself
. "$(dirname "$0")/env.sh"
export BUILD_LOCK=$LOCK AB_LOGS=$W/.superpowers/sdd/fixes/logs AB_DIR=$W/target/ab-pg AB_PORT=29951
X=$W/.superpowers/sdd/fixes
while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done
AB_SETUP=$X/fr2-ab-highlight-setup.sql AB_CASES=$X/fr2-ab-highlight-cases.txt "$W/bench/pg_ab/ab.sh" fr2-smoke-highlight 1 base=36812b9 head=98eb1cb
echo "highlight pair rc=$?"
while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done
AB_SETUP=$X/fr2-ab-mixed-setup.sql AB_CASES=$X/fr2-ab-mixed-cases.txt "$W/bench/pg_ab/ab.sh" fr2-smoke-mixed 1 a=98eb1cb b=98eb1cb
echo "mixed pair rc=$?"
