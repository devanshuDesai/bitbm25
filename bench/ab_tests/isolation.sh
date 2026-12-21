#!/bin/sh
# fixes-fr2 finding 6: A/B runs at once never share sources, a workspace or a log. Two engine runs
# at once, under one AB_DIR with the same side names and the same label, started in the same
# second, each measure their own commits' builds into a log of their own; so do two analysis runs
# and two Postgres runs that share a label and a second.
T=isolation
. "$(dirname "$0")/common.sh"
# these runs overlap on purpose, building and measuring at once; the default scope would hold each
# one behind the previous run's whole run (lock.sh tests the default)
export AB_LOCK_SCOPE=measure
c1=e1f98c7 c2=8c2905c c3=fc557f3 c4=0ea9334
# every run starts in the same second, by date(1)'s word
mkdir "$WORK/bin"
cat >"$WORK/bin/date" <<'EOF'
#!/bin/sh
if [ "$*" = "+%Y%m%d-%H%M%S" ]; then echo 20261218-120000; else exec /bin/date "$@"; fi
EOF
chmod +x "$WORK/bin/date"
PATH=$WORK/bin:$PATH
# the phase instructions a stand-in build of COMMIT reports
ins() { printf '%d' "0x$(blob "$1" | cut -c1-7)"; }
# KIND LABEL CA CB ROUNDLINES: the one log naming the run a=CA b=CB holds that run alone, and (but
# for Postgres, whose stand-in measures no build) each side measured its own commit's build
check_run() {
	kind=$1 label=$2 ca=$3 cb=$4 lines=$5
	logs=$(grep -l "^# $kind A/B $label: a=$ca vs b=$cb," "$AB_LOGS"/ab-"$label"-*.log 2>/dev/null || true)
	if [ "$(echo "$logs" | grep -c .)" != 1 ]; then
		fail "$kind run a=$ca b=$cb: $(echo "$logs" | grep -c .) logs name it, not one"
		return
	fi
	n=$(grep -c "^# $kind A/B $label:" "$logs" || true)
	[ "$n" = 1 ] || fail "$kind run a=$ca b=$cb: its log holds $n runs' headers"
	n=$(grep -c "^round=" "$logs" || true)
	[ "$n" = "$lines" ] || fail "$kind run a=$ca b=$cb: its log holds $n measurements, not $lines"
	[ "$kind" != Postgres ] || return 0
	for side in "a $ca" "b $cb"; do
		# shellcheck disable=SC2086 # NAME COMMIT
		set -- $side
		got=$(sed -n "s/^round=.* variant=$1 .*phase_instructions=\([0-9]*\).*/\1/p" "$logs" | sort -u | tr '\n' ' ')
		[ "$got" = "$(ins "$2") " ] || fail "$kind run a=$ca b=$cb: side $1 measured builds $got, not $2's ($(ins "$2"))"
	done
}
# LABEL N: N logs of LABEL
count_logs() {
	n=$(/bin/ls "$AB_LOGS"/ab-"$1"-*.log 2>/dev/null | grep -c . || true)
	[ "$n" = "$2" ] || fail "$n logs of label $1, not $2 (one a run)"
}

# engine: the second run extracts its sides into the same names while the first one's builds read
# theirs
FAKE_CARGO_SLEEP=3 "$REPO/bench/engine_ab/ab.sh" eng 1 a=$c1 b=$c2 >"$WORK/eng1.out" 2>&1 &
p1=$!
sleep 1
FAKE_CARGO_SLEEP=3 "$REPO/bench/engine_ab/ab.sh" eng 1 a=$c3 b=$c4 >"$WORK/eng2.out" 2>&1 &
p2=$!
wait $p1 || fail "engine run one: $(tail -3 "$WORK/eng1.out")"
wait $p2 || fail "engine run two: $(tail -3 "$WORK/eng2.out")"
count_logs eng 2
check_run engine eng $c1 $c2 6
check_run engine eng $c3 $c4 6

# analysis: one label, one second
export AB_CASES="analyze|standard|en"
FAKE_CARGO_SLEEP=2 "$REPO/bench/analysis_ab/ab.sh" ana 1 a=$c1 b=$c2 >"$WORK/ana1.out" 2>&1 &
p1=$!
FAKE_CARGO_SLEEP=2 "$REPO/bench/analysis_ab/ab.sh" ana 1 a=$c3 b=$c4 >"$WORK/ana2.out" 2>&1 &
p2=$!
wait $p1 || fail "analysis run one: $(tail -3 "$WORK/ana1.out")"
wait $p2 || fail "analysis run two: $(tail -3 "$WORK/ana2.out")"
unset AB_CASES
count_logs ana 2
check_run analysis ana $c1 $c2 2
check_run analysis ana $c3 $c4 2

# Postgres: one label, one second, a case of each run's own
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG
echo "SELECT 1" >"$WORK/setup.sql"
echo "SELECT 'run one'" >"$WORK/one.txt"
echo "SELECT 'run two'" >"$WORK/two.txt"
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/one.txt AB_PORT=29951 "$REPO/bench/pg_ab/ab.sh" pgs 1 a=$c1 b=$c2 >"$WORK/pg1.out" 2>&1 &
p1=$!
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/two.txt AB_PORT=29953 "$REPO/bench/pg_ab/ab.sh" pgs 1 a=$c3 b=$c4 >"$WORK/pg2.out" 2>&1 &
p2=$!
wait $p1 || fail "Postgres run one: $(tail -3 "$WORK/pg1.out")"
wait $p2 || fail "Postgres run two: $(tail -3 "$WORK/pg2.out")"
count_logs pgs 2
check_run Postgres pgs $c1 $c2 2
check_run Postgres pgs $c3 $c4 2
for run in "$c1 one" "$c3 two"; do
	# shellcheck disable=SC2086 # COMMIT NAME
	set -- $run
	log=$(grep -l "^# Postgres A/B pgs: a=$1 " "$AB_LOGS"/ab-pgs-*.log 2>/dev/null | head -1)
	[ -z "$log" ] || [ "$(grep '^# case ' "$log")" = "# case 1: SELECT 'run $2'" ] || fail "the log of Postgres run $2 names cases $(grep '^# case ' "$log" | tr '\n' ' ')"
done
for port in 29951 29952 29953 29954; do
	! "$(dirname "$PG_CONFIG")/pg_isready" -q -h localhost -p $port || fail "a server still runs on $port"
done
finish
