#!/bin/sh
# fixes-fr6 Postgres A/Bs (fr5-tools/ab-pg.sh), 6 rounds: the highlight workloads
# (fr3-ab-highlight-*), HEAD ($1) against each BASE named after it; RUN ($2) labels the run
# (logs ab-fr6-highlight-<base>-<run>-*). AB_PORT from $3. FR6_SETUP and FR6_CASES replace the
# setup and cases, FR6_KIND the label's kind (the new cases of step 2).
. "$(dirname "$0")/fr6-env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
export AB_DIR=$D/ab-pg AB_PORT=${3:?port}
shift 3
for base in "$@"; do
	pause
	AB_SETUP=${FR6_SETUP:-$X/fr3-ab-highlight-setup.sql} AB_CASES=${FR6_CASES:-$X/fr3-ab-highlight-cases.txt} "$W/bench/pg_ab/ab.sh" fr6-${FR6_KIND:-highlight}-$base-$RUN 6 base=$base head=$HEAD
	echo "${FR6_KIND:-highlight} $base $RUN rc=$?"
done
