#!/bin/sh
# Postgres A/B: a backend's instructions running SQL statements, for two commits' release builds
# of pg_bitbm25, each built fresh as bench/engine_ab/ab.sh builds (read its header: tar -m, and a
# side measured only if its build compiled pg_bitbm25 and left a library newer than the extraction).
#
#   AB_DIR=<dir> AB_SETUP=<sql file> AB_CASES=<file of statements, one a line> \
#     bench/pg_ab/ab.sh LABEL ROUNDS NAME=COMMIT NAME=COMMIT
#
# Each side is packaged (`cargo pgrx package`) into pkg-NAME, never installed, and runs in a
# cluster of its own (data-NAME, from PG_CONFIG's initdb, ports AB_PORT and AB_PORT + 1) that finds
# it through extension_control_path, its control file naming its own library. Sources, packages
# and clusters are the run's own ($AB_DIR/run-<id>, removed at exit), so runs at once under one
# AB_DIR, with the same side names, never build, measure or remove each other's; at exit a run
# stops only the servers it started. <id> is the run's start time and a suffix mktemp(1) makes
# unique; the log is $AB_LOGS/ab-LABEL-<id>.log, which the run creates, never writing into another
# run's. A port already in use fails the run. AB_SETUP runs once in
# each cluster. A round runs both sides in alternating order; each statement runs once to warm,
# then 3 times between two reads of the backend's retired instructions (instructions.py, from
# psql's \!), which print labelled records: a side is measured only from exactly one record before
# and one after, each a count, the second larger, so a statement's own output is never read as a
# count. The result compared is the warm run's output (a digest when it is more than one word).
# BUILD_LOCK and BENCH_LOCK as engine_ab's.
set -eu
[ $# -eq 4 ] || { echo "usage: AB_DIR=<dir> AB_SETUP=<sql> AB_CASES=<file> $0 LABEL ROUNDS NAME=COMMIT NAME=COMMIT" >&2; exit 2; }
LABEL=$1
ROUNDS=$2
: "${AB_DIR:?set AB_DIR}" "${AB_SETUP:?set AB_SETUP}" "${AB_CASES:?set AB_CASES}" "${PG_CONFIG:?set PG_CONFIG}"
AB_PORT=${AB_PORT:-29891}
AB_LOGS=${AB_LOGS:-$AB_DIR}
BENCH_LOCK=${BENCH_LOCK:-/Volumes/ExternalData/bench.lock}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(git -C "$HERE" rev-parse --show-toplevel)
BIN=$("$PG_CONFIG" --bindir)
A=${3%%=*}
B=${4%%=*}
[ "$A" != "$B" ] || { echo "the two sides need different names" >&2; exit 2; }
mkdir -p "$AB_DIR" "$AB_LOGS"
RUN=$(mktemp -d "$AB_DIR/run-$(date +%Y%m%d-%H%M%S)-XXXXXX")
trap 'rm -rf "${RUN:?}"' EXIT
OUT=$AB_LOGS/ab-$LABEL-${RUN##*/run-}.log
(set -C && : >"$OUT") || { echo "$OUT already exists: not writing into another run's log" >&2; exit 1; }

# the data directories of the servers this run started
STARTED=
stop_all() {
	for data in $STARTED; do
		"$BIN/pg_ctl" -D "$data" -m fast stop >/dev/null 2>&1 || true
	done
	STARTED=
	rm -rf "${RUN:?}"
}
trap stop_all EXIT

build_side() {
	name=$1
	commit=$(git -C "$REPO" rev-parse --short "$2^{commit}")
	tree=$RUN/$name
	pkg=$RUN/pkg-$name
	mkdir -p "$tree"
	paths="Cargo.lock Cargo.toml examples src tests pg"
	if git -C "$REPO" cat-file -e "$commit:vendor" 2>/dev/null; then paths="$paths vendor"; fi
	# shellcheck disable=SC2086 # the paths are words
	git -C "$REPO" archive "$commit" $paths | tar -x -m -C "$tree"
	touch "$tree/extracted"
	sleep 1
	run="cargo pgrx package --pg-config $PG_CONFIG --out-dir $pkg"
	if [ -n "${BUILD_LOCK:-}" ]; then
		(cd "$tree/pg" && /usr/bin/lockf -k "$BUILD_LOCK" $run) >"$tree/build.log" 2>&1
	else
		(cd "$tree/pg" && $run) >"$tree/build.log" 2>&1
	fi || { tail -20 "$tree/build.log" >&2; exit 1; }
	grep -q "Compiling pg_bitbm25 v" "$tree/build.log" || { echo "$name ($commit): the build did not compile pg_bitbm25; not measuring" >&2; exit 1; }
	lib=$(find "$pkg" -name 'pg_bitbm25.dylib' -o -name 'pg_bitbm25.so' | head -1)
	[ -n "$lib" ] && [ "$lib" -nt "$tree/extracted" ] || { echo "$name ($commit): no library newer than the extraction; not measuring" >&2; exit 1; }
	control=$(find "$pkg" -name pg_bitbm25.control | head -1)
	sed -i '' "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control"
	data=$RUN/data-$name
	"$BIN/initdb" -D "$data" -A trust >/dev/null
	{
		echo "port = $3"
		echo "extension_control_path = '$(dirname "$(dirname "$control")"):\$system'"
		echo "shared_buffers = 256MB"
		echo "fsync = off"
		echo "max_parallel_workers_per_gather = 0"
	} >>"$data/postgresql.conf"
	if "$BIN/pg_isready" -q -h localhost -p "$3"; then
		echo "$name: a server already answers on port $3; not measuring" >&2
		exit 1
	fi
	STARTED="$STARTED $data"
	"$BIN/pg_ctl" -D "$data" -l "$data/log" -w start >/dev/null || { echo "$name: its server did not start on port $3 (see $data/log)" >&2; tail -3 "$data/log" >&2; exit 1; }
	"$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p "$3" -d postgres -c "CREATE EXTENSION pg_bitbm25" -f "$AB_SETUP" >/dev/null
	echo "# $name=$commit: $(grep -E 'Compiling pg_bitbm25|Finished' "$tree/build.log" | tr -s ' ' | tr '\n' ';') library $lib $(stat -f '%Sm' "$lib")" >>"$OUT"
}

echo "# Postgres A/B $LABEL: $3 vs $4, $ROUNDS rounds, from $REPO (bench/pg_ab/ab.sh)" >>"$OUT"
build_side "$A" "${3#*=}" "$AB_PORT"
build_side "$B" "${4#*=}" "$((AB_PORT + 1))"

release() {
	rm -f "$BENCH_LOCK/owner.txt"
	rmdir "$BENCH_LOCK" 2>/dev/null || true
	stop_all
}
until mkdir "$BENCH_LOCK" 2>/dev/null; do sleep 5; done
trap release EXIT
trap 'exit 130' INT TERM
echo "Postgres A/B $LABEL ($REPO, pid $$) $(date)" >"$BENCH_LOCK/owner.txt"
echo "# load at start: $(uptime)" >>"$OUT"
round=1
while [ "$round" -le "$ROUNDS" ]; do
	if [ $((round % 2)) -eq 1 ]; then order="$A $B"; else order="$B $A"; fi
	n=0
	while IFS= read -r stmt; do
		n=$((n + 1))
		for v in $order; do
			if [ "$v" = "$A" ]; then port=$AB_PORT; else port=$((AB_PORT + 1)); fi
			printf '%s\n' "SELECT pg_backend_pid() AS pid \\gset" "\\setenv PID :pid" "$stmt;" "\\! python3 $HERE/instructions.py \$PID before" "$stmt;" "$stmt;" "$stmt;" "\\! python3 $HERE/instructions.py \$PID after" "$stmt;" |
				"$BIN/psql" -X -q -t -A -v ON_ERROR_STOP=1 -h localhost -p "$port" -d postgres >"$RUN/out"
			reading=$(python3 "$HERE/instructions.py" --read <"$RUN/out") || { echo "round $round, $v, case $n ($stmt): not measured" >&2; exit 1; }
			echo "round=$round variant=$v case=$n $reading" >>"$OUT"
		done
	done <"$AB_CASES"
	round=$((round + 1))
done
echo "# load at end: $(uptime)" >>"$OUT"
n=0
while IFS= read -r stmt; do n=$((n + 1)); echo "# case $n: $stmt" >>"$OUT"; done <"$AB_CASES"
python3 - "$OUT" "$A" "$B" >>"$OUT" <<'PY'
import statistics as st, sys
path, a, b = sys.argv[1:4]
runs, cases = {}, []
for line in open(path):
    if line.startswith("round="):
        kv = dict(x.split("=", 1) for x in line.split())
        runs.setdefault((kv["variant"], kv["case"]), []).append(kv)
        if kv["case"] not in cases:
            cases.append(kv["case"])
for case in cases:
    x = [float(r["instructions"]) for r in runs[(a, case)]]
    y = [float(r["instructions"]) for r in runs[(b, case)]]
    same = {r["result"] for r in runs[(a, case)]} == {r["result"] for r in runs[(b, case)]}
    print(f"# median case {case} {b} vs {a}: instructions {st.median(x) / 1e6:.2f}M [{min(x) / 1e6:.2f}-{max(x) / 1e6:.2f}] vs {st.median(y) / 1e6:.2f}M [{min(y) / 1e6:.2f}-{max(y) / 1e6:.2f}] ({(st.median(y) / st.median(x) - 1) * 100:+.3f}%); results {'equal' if same else 'DIFFER'}")
PY
echo "$OUT"
