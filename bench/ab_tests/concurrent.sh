#!/bin/sh
# I4: two A/B runs at once, under one AB_DIR and the same side names, each measure their own
# commits, and a Postgres run stops and removes only the clusters it started.
T=concurrent
. "$(dirname "$0")/common.sh"
# these runs overlap on purpose, building and measuring at once; the default scope would hold each
# one behind the previous run's whole run (lock.sh tests the default)
export AB_LOCK_SCOPE=measure
c1=e1f98c7 c2=8c2905c c3=fc557f3 c4=0ea9334
# analysis: the second run extracts its sides while the first one's builds read theirs
FAKE_CARGO_SLEEP=3 "$REPO/bench/analysis_ab/ab.sh" one 1 a=$c1 b=$c2 >"$WORK/one.out" 2>&1 &
p1=$!
sleep 1
FAKE_CARGO_SLEEP=3 "$REPO/bench/analysis_ab/ab.sh" two 1 a=$c3 b=$c4 >"$WORK/two.out" 2>&1 &
p2=$!
wait $p1 || fail "analysis run one: $(tail -3 "$WORK/one.out")"
wait $p2 || fail "analysis run two: $(tail -3 "$WORK/two.out")"
for run in "one a $c1" "one b $c2" "two a $c3" "two b $c4"; do
	set -- $run
	got=$(grep -h "^round=.* variant=$2 " "$AB_LOGS"/ab-"$1"-*.log | sed 's/.* phase_instructions=\([^ ]*\).*/\1/' | sort -u)
	want=$(printf '%d' "0x$(blob "$3" | cut -c1-7)")
	[ "$got" = "$want" ] || fail "analysis run $1 side $2 measured build $got, not $3's ($want)"
done
# Postgres: a second run, building while the first holds its clusters, then waiting for the lock
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG
echo "SELECT 1" >"$WORK/setup.sql"
for i in $(seq 20); do echo "SELECT count(*) FROM generate_series(1, $i)"; done >"$WORK/cases.txt"
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29891 "$REPO/bench/pg_ab/ab.sh" pgone 3 a=$c1 b=$c2 >"$WORK/pgone.out" 2>&1 &
p1=$!
until grep -q "^round=" "$AB_LOGS"/ab-pgone-*.log 2>/dev/null || ! kill -0 $p1 2>/dev/null; do sleep 1; done
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29893 "$REPO/bench/pg_ab/ab.sh" pgtwo 1 a=$c3 b=$c4 >"$WORK/pgtwo.out" 2>&1 &
p2=$!
wait $p1 || fail "Postgres run one: $(tail -3 "$WORK/pgone.out")"
wait $p2 || fail "Postgres run two: $(tail -3 "$WORK/pgtwo.out")"
for run in "pgone 120" "pgtwo 40"; do
	set -- $run
	n=$(grep -c "^round=.* instructions=[0-9][0-9]* " "$AB_LOGS"/ab-"$1"-*.log || true)
	[ "$n" = "$2" ] || fail "$1 measured $n statements of $2"
done
# every server either run started is stopped
for port in 29891 29892 29893 29894; do
	! "$(dirname "$PG_CONFIG")/pg_isready" -q -h localhost -p $port || fail "a server still runs on $port"
done
finish
