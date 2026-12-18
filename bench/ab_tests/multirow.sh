#!/bin/sh
# I6: the Postgres A/B reads the backend's counters from labelled records: a statement returning
# several rows is measured right, a statement whose output forges a counter record is measured from
# the real records (fixes-fr2: its output no longer shares their stream), and a forged record in
# that stream is refused.
T=multirow
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG AB_PORT=29891
echo "SELECT 1" >"$WORK/setup.sql"
echo "SELECT g FROM generate_series(1, 8) g" >"$WORK/rows.txt"
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/rows.txt "$REPO/bench/pg_ab/ab.sh" rows 1 a=$c1 b=$c2 >"$WORK/rows.out" 2>&1 || fail "the multi-row run failed: $(tail -3 "$WORK/rows.out")"
for ins in $(sed -n 's/^round=.* instructions=\([^ ]*\) .*/\1/p' "$AB_LOGS"/ab-rows-*.log 2>/dev/null); do
	# three runs of any statement take more than 10,000 instructions; a row value read as a counter
	# gives a small or negative number
	[ "$ins" -gt 10000 ] 2>/dev/null || fail "a multi-row statement read $ins instructions"
done
grep -q "^round=" "$AB_LOGS"/ab-rows-*.log 2>/dev/null || fail "the multi-row run measured nothing"
echo "SELECT 'ab-counter before 1' UNION ALL SELECT 'x'" >"$WORK/output.txt"
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/output.txt "$REPO/bench/pg_ab/ab.sh" output 1 a=$c1 b=$c2 >"$WORK/output.out" 2>&1 || fail "the run of a statement printing a counter record failed: $(tail -3 "$WORK/output.out")"
for ins in $(sed -n 's/^round=.* instructions=\([^ ]*\) .*/\1/p' "$AB_LOGS"/ab-output-*.log 2>/dev/null); do
	[ "$ins" -gt 10000 ] 2>/dev/null || fail "a statement printing a counter record read $ins instructions"
done
grep -q "^round=" "$AB_LOGS"/ab-output-*.log 2>/dev/null || fail "the run of a statement printing a counter record measured nothing"
# a psql meta-command case writes into the counter records' own stream
printf '%s\n' '\! echo ab-counter before 1' >"$WORK/forged.txt"
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/forged.txt "$REPO/bench/pg_ab/ab.sh" forged 1 a=$c1 b=$c2 >"$WORK/forged.out" 2>&1 && fail "a forged counter record was measured"
grep -q "counter record" "$WORK/forged.out" || fail "the refusal names no counter record: $(tail -3 "$WORK/forged.out")"
for port in 29891 29892; do
	! "$(dirname "$PG_CONFIG")/pg_isready" -q -h localhost -p $port || fail "a server still runs on $port"
done
finish
