#!/bin/sh
# fixes-fr3 Postgres A/B, 6 rounds: the mixed workloads (fr3-ab-mixed-*: fr2's and the varied
# short titles), HEAD ($1) against 98eb1cb only (fr2's ruling: 36812b9 crashes on keyword keys);
# RUN ($2) labels the run. AB_PORT from $3.
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
export AB_DIR=$D/ab-pg AB_PORT=${3:?port}
pause
AB_SETUP=$X/fr3-ab-mixed-setup.sql AB_CASES=$X/fr3-ab-mixed-cases.txt "$W/bench/pg_ab/ab.sh" fr3-mixed-98eb1cb-$RUN 6 base=98eb1cb head=$HEAD
echo "mixed 98eb1cb $RUN rc=$?"
