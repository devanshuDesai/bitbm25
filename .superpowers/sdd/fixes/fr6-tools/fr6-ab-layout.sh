#!/bin/sh
# fixes-fr6 (fr5-tools/ab-layout.sh): round 3's cases 23, 28 and 29 (numbered 1 to 3 here:
# fr5-ab-layout-cases.txt), 6 rounds each, port $P: each PAIR (LABEL:BASE:HEAD) given, logs
# ab-fr6-layout-LABEL-*
. "$(dirname "$0")/fr6-env.sh"
export AB_DIR=$D/ab-pg AB_PORT=$P
for pair in "$@"; do
	label=${pair%%:*}; rest=${pair#*:}; base=${rest%%:*}; head=${rest#*:}
	pause
	AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr5-ab-layout-cases.txt "$W/bench/pg_ab/ab.sh" fr6-layout-$label 6 base=$base head=$head
	echo "layout $label $base..$head rc=$?"
done
