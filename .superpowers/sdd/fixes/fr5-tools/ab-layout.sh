#!/bin/sh
# fixes-fr5 item 4: how far a build's code layout alone moves round 3's cases 23, 28 and 29
# (numbered 1 to 3 here: fr5-ab-layout-cases.txt), 6 rounds each, port 29895: each PAIR
# (LABEL:BASE:HEAD) given, an A/A pair (one commit both sides, built at two paths) included
. "$(dirname "$0")/env.sh"
export AB_DIR=$D/ab-pg AB_PORT=${AB_PORT:-29895}
for pair in "$@"; do
	label=${pair%%:*}; rest=${pair#*:}; base=${rest%%:*}; head=${rest#*:}
	pause
	AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr5-ab-layout-cases.txt "$W/bench/pg_ab/ab.sh" fr5-layout-$label 6 base=$base head=$head
	echo "layout $label $base..$head rc=$?"
done
echo "layout done $(date)"
