#!/bin/sh
# Postgres A/B: a backend's instructions running SQL statements, for two commits' release builds
# of pg_bitbm25, each built fresh as bench/engine_ab/ab.sh builds (read its header: tar -m, and a
# side measured only if its build compiled pg_bitbm25 and left a library newer than the extraction).
#
#   AB_DIR=<dir> AB_SETUP=<sql file> AB_CASES=<file of statements, one a line> \
#     bench/pg_ab/ab.sh LABEL ROUNDS NAME=COMMIT NAME=COMMIT
#
# Each side is packaged (`cargo pgrx package`) into $AB_DIR/pkg-NAME, never installed, and runs in a
# cluster of its own ($AB_DIR/data-NAME, from PG_CONFIG's initdb, ports AB_PORT and AB_PORT + 1)
# that finds it through extension_control_path, its control file naming its own library. AB_SETUP
# runs once in each. A round runs both sides in alternating order; each statement runs once to
# warm, then 3 times between two reads of the backend's retired instructions (instructions.py,
# from psql's \!). BUILD_LOCK and BENCH_LOCK as engine_ab's. The clusters are stopped on exit.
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
STAMP=$(date +%Y%m%d-%H%M%S)
OUT=$AB_LOGS/ab-$LABEL-$STAMP.log
mkdir -p "$AB_DIR" "$AB_LOGS"
A=${3%%=*}
B=${4%%=*}
[ "$A" != "$B" ] || { echo "the two sides need different names" >&2; exit 2; }

stop_all() {
	for v in "$A" "$B"; do
		[ -f "$AB_DIR/data-$v/postmaster.pid" ] && "$BIN/pg_ctl" -D "$AB_DIR/data-$v" -m fast stop >/dev/null 2>&1 || true
	done
}
trap stop_all EXIT

build_side() {
	name=$1
	commit=$(git -C "$REPO" rev-parse --short "$2^{commit}")
	tree=$AB_DIR/$name
	pkg=$AB_DIR/pkg-$name
	rm -rf "${tree:?}" "${pkg:?}"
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
	data=$AB_DIR/data-$name
	rm -rf "${data:?}"
	"$BIN/initdb" -D "$data" -A trust >/dev/null
	{
		echo "port = $3"
		echo "extension_control_path = '$(dirname "$(dirname "$control")"):\$system'"
		echo "shared_buffers = 256MB"
		echo "fsync = off"
		echo "max_parallel_workers_per_gather = 0"
	} >>"$data/postgresql.conf"
	"$BIN/pg_ctl" -D "$data" -l "$data/log" -w start >/dev/null
	"$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p "$3" -d postgres -c "CREATE EXTENSION pg_bitbm25" -f "$AB_SETUP" >/dev/null
	echo "# $name=$commit: $(grep -E 'Compiling pg_bitbm25|Finished' "$tree/build.log" | tr -s ' ' | tr '\n' ';') library $lib $(stat -f '%Sm' "$lib")" >>"$OUT"
}

echo "# Postgres A/B $LABEL: $3 vs $4, $ROUNDS rounds, from $REPO (bench/pg_ab/ab.sh)" >"$OUT"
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
			r=$(printf '%s\n' "SELECT pg_backend_pid() AS pid \\gset" "\\setenv PID :pid" "$stmt;" "\\! python3 $HERE/instructions.py \$PID" "$stmt;" "$stmt;" "$stmt;" "\\! python3 $HERE/instructions.py \$PID" "$stmt;" |
				"$BIN/psql" -X -q -t -A -v ON_ERROR_STOP=1 -h localhost -p "$port" -d postgres)
			ins=$(echo "$r" | awk 'NR == 2 {a = $1} NR == 6 {print $1 - a}')
			result=$(echo "$r" | sed -n 1p)
			echo "round=$round variant=$v case=$n instructions=$ins result=$result" >>"$OUT"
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
