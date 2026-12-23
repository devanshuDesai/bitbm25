#!/bin/sh
# fixes-fr5 Postgres A/B, 6 rounds: the mixed workloads (fr3-ab-mixed-*: fr2's and the varied
# short titles), HEAD ($1) against each BASE named after it; RUN ($2) labels the run. AB_PORT
# from $3. (36812b9 crashes on keyword keys, so round 3 ran only 98eb1cb; ba57177 does not.)
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
export AB_DIR=$D/ab-pg AB_PORT=${3:?port}
shift 3
for base in "$@"; do
	pause
	AB_SETUP=$X/fr3-ab-mixed-setup.sql AB_CASES=$X/fr3-ab-mixed-cases.txt "$W/bench/pg_ab/ab.sh" fr5-mixed-$base-$RUN 6 base=$base head=$HEAD
	echo "mixed $base $RUN rc=$?"
done
