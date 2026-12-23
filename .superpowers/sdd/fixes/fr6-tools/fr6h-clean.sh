#!/bin/sh
# fr6h-clean.sh HEAD: fixes-fr6 phase 2h, every clean A/B stage of round 5's set and this round's new
# cases, HEAD (the code head) against 98eb1cb, in the exp folder bitbm25-fr6h-bench (FR6_D), run
# label `final` (logs ab-fr6-<kind>-98eb1cb-final-*), the Postgres stages first. Each stage holds
# the build lock around its whole A/B (fr6-run-queue.sh). The new cases' corpora (fr6-corpora.py,
# deterministic) are made first, under the build lock, and their digests printed.
T=$(cd "$(dirname "$0")" && pwd)
export FR6_D=${FR6_D:-/Volumes/ExternalData/exp/bitbm25-fr6h-bench}
. $T/fr6-env.sh
room
/usr/bin/lockf -k $FR6_BUILD_LOCK python3 $T/fr6-corpora.py $D/ab-analysis $D/corpora || exit 1
exec sh $T/fr6-run-queue.sh "${1:?head}" final pg:98eb1cb mixed:98eb1cb held:98eb1cb layout:98eb1cb \
	i12:98eb1cb cjkpg:98eb1cb ana:98eb1cb rel:98eb1cb stop:98eb1cb c1:98eb1cb cjkeng:98eb1cb
