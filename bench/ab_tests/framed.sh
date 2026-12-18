#!/bin/sh
# fixes-fr2 finding 8: the Postgres A/B compares results exactly, round by round. Zero rows and one
# empty row, NULL and an empty string, and a value with a newline and two rows differ; so do
# results that change between rounds, and sides whose results swap between rounds (equal as sets).
# A run whose results differ says which cases and fails.
T=framed
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
b1=$(blob $c1)
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG
echo "CREATE SEQUENCE ab_s1; CREATE SEQUENCE ab_s2;" >"$WORK/setup.sql"
# side a is c1's build (ab_build() = b1), side b c2's
cat >"$WORK/cases.txt" <<EOF
SELECT 1
SELECT '' WHERE ab_build() = '$b1'
SELECT CASE WHEN ab_build() = '$b1' THEN NULL ELSE '' END
SELECT x FROM unnest(CASE WHEN ab_build() = '$b1' THEN ARRAY[E'p\\nq'] ELSE ARRAY['p', 'q'] END) x
SELECT nextval('ab_s1') % 2
SELECT (nextval('ab_s2') + (ab_build() = '$b1')::int) % 2
EOF
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29955 "$REPO/bench/pg_ab/ab.sh" framed 2 a=$c1 b=$c2 >"$WORK/framed.out" 2>&1 && fail "a run whose results differ succeeded"
log=$(/bin/ls "$AB_LOGS"/ab-framed-*.log 2>/dev/null | head -1)
grep -q "^# median case 1 .*results equal" "$log" 2>/dev/null || fail "case 1 (SELECT 1) is not reported equal: $(grep '^# median case 1 ' "$log" 2>/dev/null) $(tail -3 "$WORK/framed.out")"
for n in 2 3 4 5 6; do
	grep -q "^# median case $n .*results DIFFER" "$log" 2>/dev/null || fail "case $n ($(sed -n ${n}p "$WORK/cases.txt")) is not reported different: $(grep "^# median case $n " "$log" 2>/dev/null)"
done
for port in 29955 29956; do
	! "$(dirname "$PG_CONFIG")/pg_isready" -q -h localhost -p $port || fail "a server still runs on $port"
done
finish
