#!/bin/sh
# fixes-fr4: the final head's Postgres slowdown, bisected on five cases (fr4-ab-bisect-cases.txt:
# round 3's cases 11, 26, 27, 30 and 31, numbered 1 to 5 here), 6 rounds each: each PAIR
# (LABEL:BASE:HEAD) given
. "$(dirname "$0")/env.sh"
export AB_DIR=$D/ab-pg AB_PORT=29891
for pair in "$@"; do
	label=${pair%%:*}; rest=${pair#*:}; base=${rest%%:*}; head=${rest#*:}
	pause
	AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr4-ab-bisect-cases.txt "$W/bench/pg_ab/ab.sh" fr4-bisect-$label 6 base=$base head=$head
	echo "bisect $label $base..$head rc=$?"
done
echo "bisect done $(date)"
