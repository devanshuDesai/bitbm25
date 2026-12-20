#!/bin/sh
# fixes-fr4 Postgres A/Bs, 6 rounds: the highlight workloads (fr3-ab-highlight-*: fr2's with
# digests, and the long few-mark snippet, varied short titles and the 3.3 MB document), HEAD ($1)
# against each BASE named after it; RUN ($2) labels the run. AB_PORT from $3.
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
export AB_DIR=$D/ab-pg AB_PORT=${3:?port}
shift 3
for base in "$@"; do
	pause
	AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr3-ab-highlight-cases.txt "$W/bench/pg_ab/ab.sh" fr4-highlight-$base-$RUN 6 base=$base head=$HEAD
	echo "highlight $base $RUN rc=$?"
done
