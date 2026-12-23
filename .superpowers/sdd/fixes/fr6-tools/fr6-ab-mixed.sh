#!/bin/sh
# fixes-fr6 Postgres A/B (fr5-tools/ab-mixed.sh), 6 rounds: the mixed workloads (fr3-ab-mixed-*),
# HEAD ($1) against each BASE named after it; RUN ($2) labels the run. AB_PORT from $3.
. "$(dirname "$0")/fr6-env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
export AB_DIR=$D/ab-pg AB_PORT=${3:?port}
shift 3
for base in "$@"; do
	pause
	AB_SETUP=$X/fr3-ab-mixed-setup.sql AB_CASES=$X/fr3-ab-mixed-cases.txt "$W/bench/pg_ab/ab.sh" fr6-mixed-$base-$RUN 6 base=$base head=$HEAD
	echo "mixed $base $RUN rc=$?"
done
