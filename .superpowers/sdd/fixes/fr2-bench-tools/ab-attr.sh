#!/bin/sh
# fixes-fr2 attribution: highlight cases 1, 2, 8 and 22 (attr-cases.txt), 3 rounds, for each
# BASE=HEAD pair given
. "$(dirname "$0")/env.sh"
export BUILD_LOCK=$LOCK AB_LOGS=$W/../bitbm25-fixes/.superpowers/sdd/fixes/logs AB_DIR=$W/target/ab-pg AB_PORT=29971
X=$W/../bitbm25-fixes/.superpowers/sdd/fixes
for pair in "$@"; do
	while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done
	base=${pair%%=*} head=${pair#*=}
	AB_SETUP=$X/fr2-ab-highlight-setup.sql AB_CASES=$X/fr2-bench-tools/attr-cases.txt "$W/bench/pg_ab/ab.sh" fr2-attr-$base-$head 3 base=$base head=$head
	echo "attr $base $head rc=$?"
done
