#!/bin/sh
# fixes-fr6 (fr5-tools/ab-held.sh): the held 3.3 MB document in Postgres (round 3's cases 30 and 31,
# numbered 1 and 2 here: fr5-ab-held-cases.txt), 6 rounds, HEAD ($1) against BASE ($2), RUN ($3),
# port $P (fr6-env.sh)
. "$(dirname "$0")/fr6-env.sh"
export AB_DIR=$D/ab-pg AB_PORT=$P
pause
AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr5-ab-held-cases.txt "$W/bench/pg_ab/ab.sh" fr6-held-${2:?base}-${3:?run} 6 base=$2 head=${1:?head}
echo "held $2 $3 rc=$?"
