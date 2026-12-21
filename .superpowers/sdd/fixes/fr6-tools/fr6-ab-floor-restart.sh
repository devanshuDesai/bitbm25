#!/bin/sh
# fr6-ab-floor-restart.sh [N] [HEAD]: fixes-fr6, round 5's floor with every round on a fresh server
# start (fr5-tools/ab-floor-restart.sh) of round 6's head. Before each round, each side's postmaster
# restarts, and one unmeasured backend runs the round's statements once, so the measured backends
# find warm shared buffers and catalog files. A run's 12 rounds sample 12 server starts per side.
# Cases 17 and 28 only (fr5-ab-floorr-cases.txt). N pairs (default 5) of A/A (98eb1cb both sides)
# and A/B (base 98eb1cb, head HEAD, default 9095dd3) runs, interleaved, each building both sides
# fresh with the build lock held around the whole run. Port $P. Logs: logs/ab-fr6-floorp-*.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
N=${1:-5}
HEADC=${2:-9095dd3}
H=$D/ab-floor-restart; mkdir -p $H
sed -e 's#^HERE=.*#HERE='"$W"'/bench/pg_ab#' \
    -e '/^	control=\$(find "\$pkg" -name pg_bitbm25.control/a\
	[ -z "${AB_KEEP:-}" ] || { mkdir -p "$AB_KEEP" \&\& cp -R "$pkg" "$AB_KEEP/$LABEL-$name"; }
' \
    -e '/^echo "# load at end: \$(uptime)" >>"\$OUT"/a\
[ -z "${AB_DIGESTS:-}" ] || sh "$AB_DIGESTS" "$BIN" "$AB_PORT:$A" "$((AB_PORT + 1)):$B" >>"$OUT" || true
' \
    -e '/^while \[ "\$round" -le "\$ROUNDS" \]; do/a\
	for data in $STARTED; do "$BIN/pg_ctl" -D "$data" -l "$data/log" -m fast -w restart >/dev/null; done; for p in $AB_PORT $((AB_PORT + 1)); do sed "s/$/;/" "$AB_CASES" | "$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p $p -d postgres >/dev/null; done
' \
    $W/bench/pg_ab/ab.sh > $H/ab.sh
diff $W/bench/pg_ab/ab.sh $H/ab.sh
[ $(diff $W/bench/pg_ab/ab.sh $H/ab.sh | grep -c '^>') -eq 4 ] || { echo "fr6-ab-floor-restart: the harness did not take all four changes" >&2; exit 1; }
i=1
while [ $i -le $N ]; do
	for kind in aa ab; do
		pause
		room
		case $kind in aa) head=98eb1cb ;; ab) head=$HEADC ;; esac
		echo "run $kind-$i: waiting for the build lock $(date '+%T')"
		/usr/bin/lockf -k $FR6_BUILD_LOCK env BUILD_LOCK= AB_DIR=$D/ab-pg AB_PORT=$P AB_KEEP=${FR6_KEEP:+$D/keep} AB_DIGESTS=$T/fr6-digests.sh \
			AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr5-ab-floorr-cases.txt \
			sh $H/ab.sh fr6-floorp-$kind-$i 12 base=98eb1cb head=$head
		echo "run $kind-$i rc=$? $(date '+%T')"
	done
	i=$((i + 1))
done
echo "floor-restart done $(date)"
