#!/bin/sh
# fixes-fr5 item 1: the held 3.3 MB document in Postgres (round 3's cases 30 and 31, numbered 1
# and 2 here: fr5-ab-held-cases.txt), 6 rounds, HEAD ($1) against BASE ($2), LABEL ($3), port 29891
. "$(dirname "$0")/env.sh"
export AB_DIR=$D/ab-pg AB_PORT=29891
pause
AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr5-ab-held-cases.txt "$W/bench/pg_ab/ab.sh" "${3:?label}" 6 base=${2:?base} head=${1:?head}
echo "held $3 rc=$?"
