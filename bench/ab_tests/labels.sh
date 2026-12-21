#!/bin/sh
# Recheck 3 M7: every median line names the base and the head, each with its name and commit, and
# gives the head's change from the base (`base a=<sha> <value>, head b=<sha> <value>, head vs base
# <signed %>`), in the order it says. The old lines named `b vs a` and printed a's value first.
# The stand-in builds' instructions are the first seven hex digits of the commit's src/lib.rs blob,
# so the two sides differ and the expected sign and size are known.
T=labels
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
s1=$(git -C "$REPO" rev-parse --short $c1)
s2=$(git -C "$REPO" rev-parse --short $c2)
x=$(printf '%d' "0x$(blob $c1 | cut -c1-7)")
y=$(printf '%d' "0x$(blob $c2 | cut -c1-7)")
[ "$x" != "$y" ] || fail "the stand-in builds of $c1 and $c2 report one count"
# the head's change from the base, in printf format FORMAT, as a grep -E pattern (a sign escaped)
pct() { awk -v x="$x" -v y="$y" -v f="$1" 'BEGIN { printf f, (y / x - 1) * 100 }' | sed 's/^+/\\+/'; }
# a side's median and its [min-max]
num='[0-9.]+'
side="$num \\[$num-$num\\]"

"$REPO/bench/engine_ab/ab.sh" eng 1 a=$c1 b=$c2 >"$WORK/eng.out" 2>&1 || fail "engine run: $(tail -3 "$WORK/eng.out")"
log=$(/bin/ls "$AB_LOGS"/ab-eng-*.log | head -1)
[ "$(grep -c '^# median ' "$log")" = 3 ] || fail "engine: not three median lines: $(grep '^# median ' "$log")"
grep -Eq "^# median build_300000: phase_instructions: base a=$s1 $side, head b=$s2 $side, head vs base $(pct %+.2f)%; seconds: base a=$s1 $side, head b=$s2 $side, head vs base [+-][0-9.]+%\$" "$log" || fail "engine: the build line does not read base a=$s1 ..., head b=$s2 ..., head vs base $(pct %+.2f)%: $(grep '^# median build' "$log")"
grep -q "^# engine A/B eng: a=$c1 vs b=$c2, base a, head b," "$log" || fail "engine: the header does not name the base and the head: $(head -1 "$log")"

export AB_CASES="analyze|standard|en"
"$REPO/bench/analysis_ab/ab.sh" ana 1 a=$c1 b=$c2 >"$WORK/ana.out" 2>&1 || fail "analysis run: $(tail -3 "$WORK/ana.out")"
log=$(/bin/ls "$AB_LOGS"/ab-ana-*.log | head -1)
grep -Eq "^# median .*: instructions base a=$s1 ${num}G \\[$num-$num\\], head b=$s2 ${num}G \\[$num-$num\\], head vs base $(pct %+.3f)%; results equal\$" "$log" || fail "analysis: the median line does not read base a=$s1 ..., head b=$s2 ..., head vs base $(pct %+.3f)%: $(grep '^# median' "$log")"
grep -q "^# analysis A/B ana: a=$c1 vs b=$c2, base a, head b," "$log" || fail "analysis: the header does not name the base and the head: $(head -1 "$log")"
unset AB_CASES

: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG
echo "SELECT 1" >"$WORK/setup.sql"
echo "SELECT count(*) FROM generate_series(1, 1000)" >"$WORK/cases.txt"
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29965 "$REPO/bench/pg_ab/ab.sh" pg 1 a=$c1 b=$c2 >"$WORK/pg.out" 2>&1 || fail "Postgres run: $(tail -3 "$WORK/pg.out")"
log=$(/bin/ls "$AB_LOGS"/ab-pg-*.log | head -1)
grep -Eq "^# median case 1 instructions: base a=$s1 ${num}M \\[$num-$num\\], head b=$s2 ${num}M \\[$num-$num\\], head vs base [+-]$num%; results equal\$" "$log" || fail "Postgres: the median line does not read base a=$s1 ..., head b=$s2 ...: $(grep '^# median' "$log")"
grep -q "^# Postgres A/B pg: a=$c1 vs b=$c2, base a, head b," "$log" || fail "Postgres: the header does not name the base and the head: $(head -1 "$log")"
finish
