#!/bin/sh
# fr6-ab-floor.sh [N] [HEAD]: fixes-fr6, round 5's floor measurement (fr5-tools/ab-floor.sh) of round
# 6's head. N pairs of runs (default 5), interleaved: A/A (98eb1cb on both sides), then A/B (base
# 98eb1cb, head HEAD, default 9095dd3). Each run builds both sides fresh and measures
# fr5-ab-floor-cases.txt for 6 rounds: cases 17, 23, 25 and 28 of fr3-ab-highlight-cases.txt,
# numbered 1 to 4 (23, DDL, is the control). The build lock is held around each whole run, build and
# measurement, as fr6-run-clean.sh holds it. The harness is bench/pg_ab/ab.sh with three lines
# added, made into the exp folder at each start: HERE points at the repo's harness, each side's
# package is copied to $D/keep/<label>-<side> once built when FR6_KEEP is set, and after the rounds
# each cluster's page and statistics digests are logged (fr6-digests.sh). Port $P (fr6-env.sh).
# Logs: logs/ab-fr6-floor-{aa,ab}-<i>-*.log
# Phase 2h: FR6_FLOOR_SETUP and FR6_FLOOR_CASES replace the setup and the cases (the cases an A/B put
# over +0.1%), FR6_FLOOR_KIND the logs' kind (ab-fr6-KIND-{aa,ab}-<i>-*), FR6_FLOOR_FROM the first i.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
N=${1:-5}
HEADC=${2:-9095dd3}
H=$D/ab-floor; mkdir -p $H
sed -e 's#^HERE=.*#HERE='"$W"'/bench/pg_ab#' \
    -e '/^	control=\$(find "\$pkg" -name pg_bitbm25.control/a\
	[ -z "${AB_KEEP:-}" ] || { mkdir -p "$AB_KEEP" \&\& cp -R "$pkg" "$AB_KEEP/$LABEL-$name"; }
' \
    -e '/^echo "# load at end: \$(uptime)" >>"\$OUT"/a\
[ -z "${AB_DIGESTS:-}" ] || sh "$AB_DIGESTS" "$BIN" "$AB_PORT:$A" "$((AB_PORT + 1)):$B" >>"$OUT" || true
' \
    $W/bench/pg_ab/ab.sh > $H/ab.sh
diff $W/bench/pg_ab/ab.sh $H/ab.sh
[ $(diff $W/bench/pg_ab/ab.sh $H/ab.sh | grep -c '^>') -eq 3 ] || { echo "fr6-ab-floor: the harness did not take all three changes" >&2; exit 1; }
K=${FR6_FLOOR_KIND:-floor}
i=${FR6_FLOOR_FROM:-1}
N=$((i + N - 1))
while [ $i -le $N ]; do
	for kind in aa ab; do
		pause
		room
		case $kind in aa) head=98eb1cb ;; ab) head=$HEADC ;; esac
		echo "run $kind-$i: waiting for the build lock $(date '+%T')"
		/usr/bin/lockf -k $FR6_BUILD_LOCK env BUILD_LOCK= AB_DIR=$D/ab-pg AB_PORT=$P AB_KEEP=${FR6_KEEP:+$D/keep} AB_DIGESTS=$T/fr6-digests.sh \
			AB_SETUP=${FR6_FLOOR_SETUP:-$X/fr3-ab-highlight-setup.sql} AB_CASES=${FR6_FLOOR_CASES:-$X/fr5-ab-floor-cases.txt} \
			sh $H/ab.sh fr6-$K-$kind-$i 6 base=98eb1cb head=$head
		echo "run $kind-$i rc=$? $(date '+%T')"
	done
	i=$((i + 1))
done
echo "floor done $(date)"
