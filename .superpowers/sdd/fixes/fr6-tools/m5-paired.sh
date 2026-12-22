#!/bin/sh
# m5-paired.sh LABEL: fixes-fr6 finding M5. Case 17 (EXPLAIN of four bound highlight calls) and mixed
# case 2 (a bound snippet over jsonb short titles) measured again, base against head, in randomized
# paired blocks on independent rebuilds, with the planner pieces of case 17 isolated in cells of their
# own (m5-cells.txt says what each isolates). The metric is the backend's retired instructions
# (bench/pg_ab/instructions.py, as bench/pg_ab/ab.sh reads it).
#
# Written before any measurement, at the top of the log: the decision rule (pass iff the upper end of
# the two-sided CONF interval of the mean over the K build pairs of (head build mean / base build
# mean - 1) is at or below LIMIT percent), every parameter, the seed, the whole schedule, and the
# hashes of this script, m5-ci.py and m5-cells.txt. m5-ci.py reads LIMIT and CONF back from that line.
#
# Protocol
#  * One build path a pair, a fresh one for each pair. Both builds of pair k are extracted to the
#    same directory, $RUN/path-XXXXXX/build (mktemp(1) makes the directory for that pair alone, so
#    every pair's path has the same length and its own random name), and built with the same
#    command, with the same --out-dir (path-XXXXXX/pkgout), after both are removed. So within a pair
#    the two builds' source paths, panic-location strings and symbol hashes are the same bytes and
#    the builds differ only by their code. Across pairs the path differs, and with it the crates'
#    symbol hashes and where the linker places the code (fixes-fr5b), which moves a backend's
#    instructions by tenths of a percent. A path's effect on the head-against-base difference is
#    thus drawn afresh for each pair: it varies across pairs and enters the build-pair interval.
#    (Before, every build of a run shared one path, so the whole run measured at one draw of that
#    effect, outside the interval: phase 2f's three runs of one contrast for mixed case 2 gave D
#    from -0.34% to +0.32%, each interval narrow.) The package is then moved to pkg-<side>-<k> (the
#    side names are four letters each, as are the data directories' names, so no path differs in
#    length between the sides of a pair). What can still differ within a pair is the library's load
#    path (pkg-base-1 against pkg-head-1), which no code reads.
#  * Independent rebuilds. Each side is built from clean K times; each build is one unit. The build
#    order within a pair is random (seed), and all builds run before any measurement. Each build's
#    directory, library hash, __text hash and size are logged (m5-ci.py checks that each pair's two
#    builds share a directory and that no two pairs do, and counts the distinct __text hashes a side).
#  * Balanced server starts. For each build pair and workload, two clusters (base, head) are made
#    once, then EPOCHS epochs run. Each epoch restarts both servers (the side restarted first
#    alternates by epoch), runs every cell's statements once in an unmeasured backend (warm buffers
#    and catalog files, as round 5's restart run), then runs BLOCKS paired blocks. So each build is
#    measured after exactly EPOCHS fresh server starts, as the other side's is.
#  * Randomized paired blocks. In a block each timed cell runs once on each side, a fresh backend
#    each (the statement once to warm, then three times between two counter reads, as ab.sh), in an
#    order drawn from the seed and balanced over each (pair, cell). The cell order of a block is
#    shuffled too.
#  * Build-level uncertainty. m5-ci.py analyze: the unit is the build pair (see its header).
#  * No tail is discarded. A failed statement or an unreadable counter refuses the run and keeps the
#    log. m5-ci.py uses every measurement; --exclude takes a row with a recorded cause, and prints
#    the adjusted result beneath the decision, never in place of it.
#
# Environment (all but M5_HEAD and M5_DIR have defaults):
#   M5_HEAD     the head commit (required)             M5_BASE     base commit, default 98eb1cb
#   M5_DIR      a drive folder made by tools/exp/exp new; this run's files live in $M5_DIR/run-* and
#               are removed at exit (M5_KEEP_RUN=1 keeps them) (required)
#   M5_K        builds per side, at least 2, default 4
#   M5_EPOCHS   server starts per build, default 4     M5_BLOCKS  paired blocks per epoch, default 3
#   M5_SEED     the schedule's seed, default random, always logged
#   M5_PORT     the base server's port, default 29766; the head's is M5_PORT + 1
#   M5_LIMIT    the upper confidence limit, in percent, default 0.10
#   M5_CONF     the two-sided confidence level of the interval, default 0.95
#   M5_WORKLOADS  default "c17 mixed2"
#   M5_CELLS    the cells file, default m5-cells.txt beside this script (phase 2i: fr6-plan-cells.txt)
#   M5_LOGS     where the log goes, default $X/logs (X and the cargo/pgrx environment: fr5-tools/env.sh)
#   M5_BUILD_LOCK  a file for lockf(1) to hold around the whole run (round 5 used the write-path
#               build.lock, env.sh's BUILD_LOCK); unset: no lock is taken. This script never takes
#               /Volumes/ExternalData/bench.lock and uses no port but M5_PORT and M5_PORT + 1.
# Log: $M5_LOGS/m5-LABEL-<time>.log. Exit: 0 passed, 1 not cleared, 2 invalid data or a refusal.
set -eu
[ $# -eq 1 ] || { echo "usage: M5_HEAD=<commit> M5_DIR=<dir> $0 LABEL" >&2; exit 2; }
T=$(cd "$(dirname "$0")" && pwd)
if [ -n "${M5_BUILD_LOCK:-}" ] && [ -z "${M5_LOCK_HELD:-}" ]; then
	exec /usr/bin/lockf -k "$M5_BUILD_LOCK" env M5_LOCK_HELD=1 "$0" "$@"
fi
# the build environment of this machine (cargo, pgrx, PG_CONFIG, W, X, pause)
. "$T/../fr5-tools/env.sh"
LABEL=$1
HEAD_REV=${M5_HEAD:?set M5_HEAD}
BASE_REV=${M5_BASE:-98eb1cb}
M5_DIR=${M5_DIR:?set M5_DIR}
K=${M5_K:-4}
EPOCHS=${M5_EPOCHS:-4}
BLOCKS=${M5_BLOCKS:-3}
PORT=${M5_PORT:-29766}
CELLS=${M5_CELLS:-$T/m5-cells.txt}
LIMIT=${M5_LIMIT:-0.10}
CONF=${M5_CONF:-0.95}
WORKLOADS=${M5_WORKLOADS:-"c17 mixed2"}
LOGS=${M5_LOGS:-$X/logs}
SEED=${M5_SEED:-$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')}
for v in K EPOCHS BLOCKS PORT SEED; do
	eval "val=\$$v"
	case $val in '' | *[!0-9]*) echo "$v must be a whole number, not '$val'" >&2; exit 2 ;; esac
done
[ "$K" -ge 2 ] || { echo "M5_K must be at least 2: the interval's unit is the build" >&2; exit 2; }
[ "$EPOCHS" -ge 1 ] && [ "$BLOCKS" -ge 1 ] || { echo "M5_EPOCHS and M5_BLOCKS must be at least 1" >&2; exit 2; }
for p in "$PORT" $((PORT + 1)); do
	case $p in 5432 | 28900 | 29317 | 29318 | 28818 | 29706 | 29891) echo "port $p belongs to another run" >&2; exit 2 ;; esac
done
REPO=$W
BIN=$("$PG_CONFIG" --bindir)
INSTR=$REPO/bench/pg_ab/instructions.py
BASE_SHA=$(git -C "$REPO" rev-parse "$BASE_REV^{commit}")
HEAD_SHA=$(git -C "$REPO" rev-parse "$HEAD_REV^{commit}")
[ "$BASE_SHA" != "$HEAD_SHA" ] || { echo "base and head are one commit" >&2; exit 2; }
mkdir -p "$M5_DIR" "$LOGS"
RUN=$(mktemp -d "$M5_DIR/run-XXXXXX")
# the build directory of the pair being built (new_pair), its source tree and package out-dir
PAIR=
SRC=
PKGOUT=

DATAS=
CUR=
stop_all() {
	for d in $DATAS; do
		"$BIN/pg_ctl" -D "$d" -m fast stop >/dev/null 2>&1 </dev/null || true
	done
}
finish() {
	stop_all
	[ -n "${M5_KEEP_RUN:-}" ] || /bin/rm -rf "${RUN:?}"
}
trap finish EXIT
trap 'exit 130' INT TERM
OUT=$LOGS/m5-$LABEL-$(date +%Y%m%d-%H%M%S).log
(set -C && : >"$OUT") || { echo "$OUT already exists" >&2; exit 1; }

refuse() {
	echo "$1" >&2
	{
		echo "# refused: $1"
		if [ -n "${2:-}" ] && [ -f "$2" ]; then
			echo "# last 40 lines of ${2##*/}, kept here because the run directory is removed at exit:"
			tail -40 "$2" | sed 's/^/# | /'
		fi
	} >>"$OUT"
	echo "diagnostics kept in $OUT" >&2
	exit 2
}
other() { if [ "$1" = base ]; then echo head; else echo base; fi; }
port_of() { if [ "$1" = base ]; then echo "$PORT"; else echo $((PORT + 1)); fi; }
commit_of() { if [ "$1" = base ]; then echo "$BASE_SHA"; else echo "$HEAD_SHA"; fi; }

# ---- the cells: a statement file and a prologue file each, one warm-up script a workload
prep_cells() {
	for w in $WORKLOADS; do : >"$RUN/warm-$w.sql"; done
	while IFS= read -r line <&4; do
		case $line in '' | '#'*) continue ;; esac
		w=${line%%^^*}
		r=${line#*^^}
		n=${r%%^^*}
		r=${r#*^^}
		fl=${r%%^^*}
		r=${r#*^^}
		pre=${r%%^^*}
		stmt=${r#*^^}
		case " $WORKLOADS " in *" $w "*) ;; *) continue ;; esac
		case $stmt in
		@*)
			spec=${stmt#@}
			stmt=$(sed -n "${spec#*:}p" "$X/${spec%%:*}")
			;;
		esac
		[ -n "$stmt" ] || refuse "cell $w $n: an empty statement"
		case "$w $n" in
		"c17 full") case $stmt in "EXPLAIN (COSTS OFF) SELECT bitbm25.highlight(title), bitbm25.highlight(body), bitbm25.snippet(body), bitbm25.highlight_info(body) FROM hs WHERE title ==> 't3' AND body ==> 'apple' AND tag = 'k2'") ;; *) refuse "cell c17 full is not case 17 of fr3-ab-highlight-cases.txt: $stmt" ;; esac ;;
		"mixed2 full") case $stmt in "SELECT id, bitbm25.snippet(meta->>'title', max_num_chars => 30) FROM jk WHERE meta->>'title' ==> 'apple' ORDER BY id") ;; *) refuse "cell mixed2 full is not case 2 of fr3-ab-mixed-cases.txt: $stmt" ;; esac ;;
		esac
		printf '%s' "$stmt" >"$RUN/stmt-$w-$n"
		printf '%s' "$pre" >"$RUN/pre-$w-$n"
		[ -z "$pre" ] || printf '%s\n' "$pre" >>"$RUN/warm-$w.sql"
		printf '%s;\n' "$stmt" >>"$RUN/warm-$w.sql"
		echo "# cell $w $n $fl" >>"$OUT"
		echo "# cell-sql $w $n: $stmt" >>"$OUT"
		[ -z "$pre" ] || echo "# cell-pre $w $n: $pre" >>"$OUT"
	done 4<"$CELLS"
}

# ---- builds: one path a pair, a fresh path for each pair, from clean
new_pair() {
	[ -z "$PAIR" ] || /bin/rm -rf "${PAIR:?}"
	PAIR=$(mktemp -d "$RUN/path-XXXXXX")
	SRC=$PAIR/build
	PKGOUT=$PAIR/pkgout
}
build_one() { # side k
	side=$1 k=$2
	commit=$(commit_of "$side")
	pause
	while [ "$(/bin/df -g / | awk 'NR == 2 { print $4 }')" -lt 8 ]; do echo "under 8 GB free on /: waiting $(date '+%T')"; sleep 60; done
	/bin/rm -rf "$SRC" "$PKGOUT"
	mkdir -p "$SRC"
	paths="Cargo.lock Cargo.toml examples src tests pg"
	if git -C "$REPO" cat-file -e "$commit:vendor" 2>/dev/null; then paths="$paths vendor"; fi
	# shellcheck disable=SC2086 # the paths are words
	git -C "$REPO" archive "$commit" $paths | tar -x -m -C "$SRC"
	touch "$SRC/extracted"
	sleep 1
	t0=$(date +%s)
	(cd "$SRC/pg" && cargo pgrx package --pg-config "$PG_CONFIG" --out-dir "$PKGOUT") >"$RUN/build-$side-$k.log" 2>&1 </dev/null ||
		refuse "build $side-$k ($commit) failed; not measuring" "$RUN/build-$side-$k.log"
	grep -q "Compiling pg_bitbm25 v" "$RUN/build-$side-$k.log" || refuse "build $side-$k ($commit) did not compile pg_bitbm25" "$RUN/build-$side-$k.log"
	lib=$(find "$PKGOUT" -name 'pg_bitbm25.dylib' -o -name 'pg_bitbm25.so' | head -1)
	[ -n "$lib" ] && [ "$lib" -nt "$SRC/extracted" ] || refuse "build $side-$k ($commit): no library newer than the extraction" "$RUN/build-$side-$k.log"
	secs=$(($(date +%s) - t0))
	/bin/mv "$PKGOUT" "$RUN/pkg-$side-$k"
	lib=$(find "$RUN/pkg-$side-$k" -name 'pg_bitbm25.dylib' -o -name 'pg_bitbm25.so' | head -1)
	control=$(find "$RUN/pkg-$side-$k" -name pg_bitbm25.control | head -1)
	sed -i '' "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control"
	whole=$(shasum -a 256 "$lib" | cut -c1-16)
	text=$(otool -t "$lib" | tail -n +3 | shasum -a 256 | cut -c1-16)
	size=$(size -m "$lib" | awk '/Section __text:/ { print $3; exit }')
	echo "# build side=$side k=$k commit=$commit dir=${PAIR##*/} seconds=$secs library_sha256=$whole text_sha256=$text text_bytes=$size" >>"$OUT"
}

# ---- clusters, one pair of servers (base on PORT, head on PORT + 1) for one workload and build pair
restart_srv() {
	d=$RUN/data-$1
	"$BIN/pg_ctl" -D "$d" -m fast -w stop >/dev/null 2>&1 </dev/null || true
	"$BIN/pg_ctl" -D "$d" -l "$d/log" -w start >/dev/null </dev/null || refuse "$1: its server did not start on port $(port_of "$1")" "$d/log"
}
make_cluster() { # side w k
	s=$1 w=$2 k=$3
	d=$RUN/data-$s
	p=$(port_of "$s")
	ctl=$(find "$RUN/pkg-$s-$k" -name pg_bitbm25.control | head -1)
	case $w in
	c17) setup=$X/fr3-ab-highlight-setup.sql ;;
	mixed2) setup=$X/fr3-ab-mixed-setup.sql ;;
	*) refuse "no setup for workload $w" ;;
	esac
	if "$BIN/pg_isready" -q -h localhost -p "$p"; then refuse "a server already answers on port $p"; fi
	"$BIN/initdb" -D "$d" -A trust -E UTF8 --locale=C >/dev/null </dev/null
	{
		echo "port = $p"
		echo "extension_control_path = '$(dirname "$(dirname "$ctl")"):\$system'"
		echo "shared_buffers = 256MB"
		echo "fsync = off"
		echo "max_parallel_workers_per_gather = 0"
	} >>"$d/postgresql.conf"
	DATAS="$DATAS $d"
	restart_srv "$s"
	"$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p "$p" -d postgres -c "CREATE EXTENSION pg_bitbm25" -f "$setup" >/dev/null 2>"$d/setup.err" </dev/null || {
		cat "$d/log" "$d/setup.err" >"$d/setup.diag" 2>/dev/null
		refuse "$s: CREATE EXTENSION or $setup failed on port $p" "$d/setup.diag"
	}
	"$BIN/pg_ctl" -D "$d" -m fast -w stop >/dev/null </dev/null
}
drop_pair() {
	stop_all
	/bin/rm -rf "$RUN/data-base" "$RUN/data-head"
	DATAS=
	CUR=
}
ensure_pair() { # w k
	[ "$CUR" != "$1:$2" ] || return 0
	drop_pair
	pause
	for s in base head; do make_cluster "$s" "$1" "$2"; done
	CUR="$1:$2"
	echo "# pair w=$1 k=$2: clusters made $(date '+%T')" >>"$OUT"
}
warm() { # side w: every statement of the workload once, in one backend, output unread
	"$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p "$(port_of "$1")" -d postgres -f "$RUN/warm-$2.sql" >/dev/null 2>"$RUN/warm.err" </dev/null ||
		refuse "the warm-up of $1, workload $2, failed" "$RUN/warm.err"
}
# before the other builds are spent: the first pair's clusters take every workload's statements once
preflight() {
	for w in $WORKLOADS; do
		ensure_pair "$w" 1
		for s in base head; do
			restart_srv "$s"
			warm "$s" "$w"
		done
		echo "# preflight $w: every statement ran on both sides" >>"$OUT"
	done
	drop_pair
}

# ---- one measurement: a fresh backend, the statement once to warm, three times between two counter
# reads; sets MEAS to `instructions=N result=<digest>`
measure() { # w cell side
	pre=$(cat "$RUN/pre-$1-$2")
	stmt=$(cat "$RUN/stmt-$1-$2")
	{
		printf '%s\n' "SELECT pg_backend_pid() AS pid \\gset" "\\setenv PID :pid" \
			"\\pset title '\\374'" "\\pset recordsep '\\376'" "\\pset fieldsep '\\377'" "\\pset null '$NULL'" "\\o /dev/null"
		[ -z "$pre" ] || printf '%s\n' "$pre"
		printf '%s\n' "\\o '$RUN/result'" "$stmt;" "\\o /dev/null" \
			"\\! python3 $INSTR \$PID before" "$stmt;" "$stmt;" "$stmt;" "\\! python3 $INSTR \$PID after" "$stmt;"
	} | "$BIN/psql" -X -q -A -v ON_ERROR_STOP=1 -h localhost -p "$(port_of "$3")" -d postgres >"$RUN/out" 2>"$RUN/err" ||
		refuse "measuring $1 $2 on $3: psql failed" "$RUN/err"
	MEAS=$(python3 "$INSTR" --read "$RUN/result" "$NULL" <"$RUN/out" 2>"$RUN/err2") ||
		refuse "measuring $1 $2 on $3: not read: $(cat "$RUN/err2")" "$RUN/out"
}
do_m() { # w k epoch block cell first
	second=$(other "$6")
	pos=1
	for s in "$6" "$second"; do
		measure "$1" "$5" "$s"
		echo "m w=$1 cell=$5 k=$2 epoch=$3 block=$4 side=$s order=$pos $MEAS" >>"$OUT"
		pos=2
	done
}
# the cell under bitbm25.debug_timing: four plans in one backend, each one NOTICE of stage instructions
do_s() { # w k epoch first cell
	for s in "$4" "$(other "$4")"; do
		pre=$(cat "$RUN/pre-$1-$5")
		stmt=$(cat "$RUN/stmt-$1-$5")
		{
			printf '%s\n' "SET bitbm25.debug_timing = on;"
			[ -z "$pre" ] || printf '%s\n' "$pre"
			printf '%s\n' "$stmt;" "$stmt;" "$stmt;" "$stmt;"
		} | "$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p "$(port_of "$s")" -d postgres >/dev/null 2>"$RUN/stage.err" ||
			refuse "stage run of $1 $5 on $s failed" "$RUN/stage.err"
		[ "$(grep -c 'bitbm25 planning' "$RUN/stage.err")" -eq 4 ] || refuse "stage run of $1 $5 on $s: not four planning notices" "$RUN/stage.err"
		awk -v p="n w=$1 cell=$5 k=$2 epoch=$3 side=$s" '/bitbm25 planning/ { sub(/^.*instructions since the first\): /, ""); n++; print p " seq=" n " stages=" $0 }' "$RUN/stage.err" >>"$OUT"
	done
}
epoch_start() { # w k epoch startfirst
	pause
	ensure_pair "$1" "$2"
	for s in "$4" "$(other "$4")"; do restart_srv "$s"; done
	for s in "$4" "$(other "$4")"; do warm "$s" "$1"; done
	echo "# epoch w=$1 k=$2 epoch=$3 restarted $4 first, $(date '+%T'), $(uptime | sed 's/.*load/load/')" >>"$OUT"
}

# ---- the header, before any measurement
{
	echo "# M5 paired measurement $LABEL: base $BASE_SHA, head $HEAD_SHA (from $REPO), started $(date)"
	echo "# decision limit_pct=$LIMIT conf=$CONF unit=build statistic=mean-over-pairs-of-build-mean-ratio; pass iff the upper end of the two-sided interval of that mean is at or below limit_pct; fixed here, before any measurement"
	echo "# params K=$K epochs=$EPOCHS blocks=$BLOCKS seed=$SEED port=$PORT/$((PORT + 1)) workloads=\"$WORKLOADS\" limit_pct=$LIMIT conf=$CONF"
	echo "# files m5-paired.sh $(shasum -a 256 "$T/m5-paired.sh" | cut -c1-16), m5-ci.py $(shasum -a 256 "$T/m5-ci.py" | cut -c1-16), cells $(basename "$CELLS") $(shasum -a 256 "$CELLS" | cut -c1-16), instructions.py $(shasum -a 256 "$INSTR" | cut -c1-16)"
	echo "# measurements per build and cell: $((EPOCHS * BLOCKS)); no measurement is discarded; a refusal ends the run"
	echo "# ports $PORT and $((PORT + 1)); bench.lock is not taken"
} >>"$OUT"
NULL=m5-null-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
prep_cells
# shellcheck disable=SC2086 # the workloads are words
python3 "$T/m5-ci.py" plan --seed "$SEED" --k "$K" --epochs "$EPOCHS" --blocks "$BLOCKS" --workloads "$WORKLOADS" --cells "$CELLS" >"$RUN/sched"
sed 's/^/# sched /' "$RUN/sched" >>"$OUT"
grep '^B ' "$RUN/sched" >"$RUN/sched-B"
grep -E '^[ESM] ' "$RUN/sched" >"$RUN/sched-rest"

# ---- every build first (the first pair's clusters are tried as soon as that pair is built)
while read -r _ k first <&3; do
	new_pair
	build_one "$first" "$k"
	build_one "$(other "$first")" "$k"
	[ "$k" != 1 ] || preflight
done 3<"$RUN/sched-B"
# the last pair's build tree (each earlier one went when the next pair's path was made)
/bin/rm -rf "${PAIR:?}"

# ---- the measurements
# M5_QUIET_LOAD (phase 2i r2b): measuring waits, the lock held, until the 5-minute load average is
# under it, at most M5_QUIET_WAIT seconds (default 1200), else the run is refused (exit 2, "quiet
# gate"): r2 measured at a load average near 15 and its windows' tails were 5 to 20 times r1's
if [ -n "${M5_QUIET_LOAD:-}" ]; then
	waited=0
	while [ "$(sysctl -n vm.loadavg | awk -v q="$M5_QUIET_LOAD" '{ print ($3 < q) }')" != 1 ]; do
		[ "$waited" -lt "${M5_QUIET_WAIT:-1200}" ] || refuse "quiet gate: the 5-minute load average stayed at or over $M5_QUIET_LOAD for ${waited} s ($(sysctl -n vm.loadavg)): busiest $(ps -A -o %cpu=,comm= -r | head -5 | awk '{ n = $2; sub(/.*\//, "", n); printf "%s %s%%; ", n, $1 }')" /dev/null
		echo "# quiet gate: waiting, load $(sysctl -n vm.loadavg) $(date '+%T')" >>"$OUT"
		sleep 60
		waited=$((waited + 60))
	done
fi
echo "# load at start of measuring: $(uptime)" >>"$OUT"
while read -r kind w k e f1 f2 f3 <&3; do
	case $kind in
	E) epoch_start "$w" "$k" "$e" "$f1" ;;
	M) do_m "$w" "$k" "$e" "$f1" "$f2" "$f3" ;;
	S) do_s "$w" "$k" "$e" "$f1" "$f2" ;;
	esac
done 3<"$RUN/sched-rest"
drop_pair
echo "# load at end: $(uptime)" >>"$OUT"

# ---- the verdict
rc=0
python3 "$T/m5-ci.py" analyze "$OUT" >"$RUN/report" || rc=$?
sed 's/^/# report: /' "$RUN/report" >>"$OUT"
cat "$RUN/report"
echo "$OUT"
exit "$rc"
