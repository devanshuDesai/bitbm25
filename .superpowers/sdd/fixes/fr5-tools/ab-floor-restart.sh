# ab-floor-restart.sh [N]: ab-floor.sh with every round on a fresh server start (fixes-fr5b step 4's
# remediation). Before each round, each side's postmaster restarts, and one unmeasured backend runs
# the round's statements once, so the measured backends find warm shared buffers and catalog files,
# as they do in ab-floor.sh. A run's 12 rounds then sample 12 server starts per side, and the
# per-start offset (ab-restart.sh) averages out instead of riding on the whole run. It measures
# cases 17 and 28 only (fr5-ab-floorr-cases.txt). Otherwise ab-floor.sh, whose header follows.
# Logs: logs/ab-fr5-floorp-*. (A first form without the unmeasured backend, logs/ab-fr5-floorr-aa-1-*,
# measured each start's first backend: case 17 read 8.33M to 8.57M there, so it was stopped.)
#
# ab-floor.sh [N]: fixes-fr5b steps 2 and 3, the noise floor and the change on one footing. N pairs
# of runs (default 5), interleaved: A/A (98eb1cb on both sides), then A/B (base 98eb1cb, head
# e92ef98). Each run builds both sides fresh and measures fr5-ab-floor-cases.txt for 6 rounds:
# cases 17, 23, 25 and 28 of fr3-ab-highlight-cases.txt, numbered 1 to 4 (23, DDL, is the control).
# The build lock is held around each whole run, build and measurement, as run-clean.sh holds it.
# The harness is bench/pg_ab/ab.sh with three lines added, made into the exp folder at each start:
# HERE points at the repo's harness (instructions.py, the repo), each side's package (its library,
# control file and SQL) is copied to $D/keep/<label>-<side> once built (step 2 compares the
# libraries; the control file is copied before the harness points it at the run's library), and
# after the rounds each cluster's page and statistics digests are logged (digests.sh). Port 29891.
# Logs: logs/ab-fr5-floor-{aa,ab}-<i>-*.log
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
N=${1:-5}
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
[ $(diff $W/bench/pg_ab/ab.sh $H/ab.sh | grep -c '^>') -eq 4 ] || { echo "ab-floor-restart: the harness did not take all four changes" >&2; exit 1; }
i=1
while [ $i -le $N ]; do
	for kind in aa ab; do
		pause
		while [ $(/bin/df -g / | awk 'NR == 2 { print $4 }') -lt 8 ]; do echo "under 8 GB free on /: waiting $(date '+%T')"; sleep 60; done
		case $kind in aa) head=98eb1cb ;; ab) head=e92ef98 ;; esac
		echo "run $kind-$i: waiting for the build lock $(date '+%T')"
		/usr/bin/lockf -k $FR5_BUILD_LOCK env BUILD_LOCK= AB_DIR=$D/ab-pg AB_PORT=29891 AB_KEEP=$D/keep AB_DIGESTS=$T/digests.sh \
			AB_SETUP=$X/fr3-ab-highlight-setup.sql AB_CASES=$X/fr5-ab-floorr-cases.txt \
			sh $H/ab.sh fr5-floorp-$kind-$i 12 base=98eb1cb head=$head
		echo "run $kind-$i rc=$? $(date '+%T')"
	done
	i=$((i + 1))
done
echo "floor-restart done $(date)"
