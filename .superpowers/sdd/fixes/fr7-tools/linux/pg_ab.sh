#!/bin/sh
# Postgres A/B: a backend's instructions running SQL statements, for two commits' release builds
# of pg_bitbm25, each built fresh as bench/engine_ab/ab.sh builds (read its header: tar -m, and a
# side measured only if its build compiled pg_bitbm25 and left a library newer than the extraction).
#
#   AB_DIR=<dir> AB_SETUP=<sql file> AB_CASES=<file of statements, one a line> \
#     bench/pg_ab/ab.sh LABEL ROUNDS BASE_NAME=COMMIT HEAD_NAME=COMMIT
#
# The first side is the base, the second the head. Every median line says so, with each side's
# name and commit (`base a=<sha> <value>, head b=<sha> <value>, head vs base <signed %>`), and a
# percentage is always the head's change from the base.
#
# Each side is packaged (`cargo pgrx package`) into pkg-NAME, never installed, and runs in a
# cluster of its own (data-NAME, from PG_CONFIG's initdb) that finds it through
# extension_control_path, its control file naming its own library. The clusters trust every
# connection, so they listen on no TCP port: each is reached through a Unix socket in a directory
# only this user can enter (/tmp/ab-pg-XXXXXX, short, as a socket's path holds about 100 bytes;
# removed at exit), its name ending in AB_PORT or AB_PORT + 1. (Before fixes-fr8 psql connected by
# TCP. A statement's instructions can differ between the two, so compare only sides that one
# version of this script measured, as every run's two are.) Sources, packages
# and clusters are the run's own ($AB_DIR/run-<id>, removed at exit), so runs at once under one
# AB_DIR, with the same side names, never build, measure or remove each other's; at exit a run
# stops only the servers it started. Where one doesn't stop, the run keeps its directory and the
# bench lock, names that server, and exits nonzero. <id> is the run's start time and a suffix mktemp(1) makes
# unique; the log is $AB_LOGS/ab-LABEL-<id>.log, which the run creates, never writing into another
# run's. Each cluster is UTF8 (`initdb -E UTF8 --locale=C`), so
# no value holds the bytes that frame results (below). AB_SETUP runs once in each cluster.
#
# A round runs both sides in alternating order; each statement runs once to warm, then 3 times
# between two reads of the backend's retired instructions (instructions.py, from psql's \!), which
# print labelled records on psql's standard output. The statements' output goes elsewhere (psql's
# \o), so it is never read as a count: a side is measured only from exactly one record before and
# one after, each a count, the second larger. The warm run's output goes to a file, framed so that
# result sets, rows, values and NULL can each be told apart, and its digest is the case's result
# (instructions.py). Results compare round by round: each round's on one side against the same
# round's on the other, and every round's against the side's first. A run whose results differ
# writes its medians, names those cases and rounds, and fails. BUILD_LOCK, BENCH_LOCK and
# AB_LOCK_SCOPE as engine_ab's: by default one lock around the whole run, the builds, the clusters'
# start and AB_SETUP included.
#
# A refusal (a failed build, a server that did not start, a setup that failed, a statement not
# measured) copies the last lines of the build, server or psql log into the run log before the run
# directory, which holds them, is removed at exit, and says so.
set -eu
[ $# -eq 4 ] || { echo "usage: AB_DIR=<dir> AB_SETUP=<sql> AB_CASES=<file> $0 LABEL ROUNDS BASE_NAME=COMMIT HEAD_NAME=COMMIT" >&2; exit 2; }
LABEL=$1
ROUNDS=$2
: "${AB_DIR:?set AB_DIR}" "${AB_SETUP:?set AB_SETUP}" "${AB_CASES:?set AB_CASES}" "${PG_CONFIG:?set PG_CONFIG}"
AB_PORT=${AB_PORT:-29891}
AB_LOGS=${AB_LOGS:-$AB_DIR}
BENCH_LOCK=${BENCH_LOCK:-/Volumes/ExternalData/bench.lock}
HERE=${AB_HARNESS:?set AB_HARNESS to bench/pg_ab in the repo}
. "$HERE/../ab_lib.sh"
check_lock_scope
hold_build_lock "$0" "$@"
REPO=$(git -C "$HERE" rev-parse --show-toplevel)
BIN=$("$PG_CONFIG" --bindir)
A=${3%%=*}
B=${4%%=*}
[ "$A" != "$B" ] || { echo "the two sides need different names" >&2; exit 2; }
mkdir -p "$AB_DIR" "$AB_LOGS"
RUN=$(mktemp -d "$AB_DIR/run-$(date +%Y%m%d-%H%M%S)-XXXXXX")
SOCK=$(mktemp -d /tmp/ab-pg-XXXXXX) || { rmdir "$RUN"; exit 1; }
trap 'rm -rf "${RUN:?}" "${SOCK:?}"' EXIT
# instructions.py's files: in the run's own directory, which mktemp makes 0700
export AB_PERF_DIR="$RUN"
OUT=$AB_LOGS/ab-$LABEL-${RUN##*/run-}.log
(set -C && : >"$OUT") || { echo "$OUT already exists: not writing into another run's log" >&2; exit 1; }

# the data directories of the servers this run started
STARTED=
# says MESSAGE on standard error and in the run log
warn() {
	echo "$1" | tee -a "$OUT" >&2
}
# stops them, then removes the run directory; fails, keeping it, where one still runs (pg_ctl
# status gives 3 where none does: it never started)
stop_all() {
	left=0
	for data in $STARTED; do
		if ! "$BIN/pg_ctl" -D "$data" -m fast stop >"$data/stop.out" 2>&1; then
			rc=0
			"$BIN/pg_ctl" -D "$data" status >/dev/null 2>&1 || rc=$?
			if [ "$rc" -ne 3 ]; then
				left=1
				warn "server ${data##*/data-} still runs (pid $(head -1 "$data/postmaster.pid" 2>/dev/null)), its data directory $data: $(cat "$data/stop.out")"
			fi
		fi
	done
	STARTED=
	if [ "$left" -eq 1 ]; then
		warn "kept $RUN and its socket's directory $SOCK: stop the server, then remove them"
		return 1
	fi
	rm -rf "${RUN:?}" "${SOCK:?}"
}
# the servers stop before the lock is released: a run waiting for it measures beside none of them
release() {
	stop_all || {
		warn "kept the bench lock $BENCH_LOCK: remove it once the server has stopped"
		exit 1
	}
	rm -f "$BENCH_LOCK/owner.txt"
	rmdir "$BENCH_LOCK" 2>/dev/null || true
}
trap 'stop_all || exit 1' EXIT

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
	run="cargo pgrx package --pg-config $PG_CONFIG ${AB_PGRX_FEATURES:+--features $AB_PGRX_FEATURES} --out-dir $pkg"
	if [ -n "${BUILD_LOCK:-}" ]; then
		(cd "$tree/pg" && /usr/bin/lockf -k "$BUILD_LOCK" $run) >"$tree/build.log" 2>&1
	else
		(cd "$tree/pg" && $run) >"$tree/build.log" 2>&1
	fi || refuse "$name ($commit): its build failed; not measuring" "$tree/build.log"
	grep -q "Compiling pg_bitbm25 v" "$tree/build.log" || refuse "$name ($commit): the build did not compile pg_bitbm25; not measuring" "$tree/build.log"
	lib=$(find "$pkg" -name 'pg_bitbm25.dylib' -o -name 'pg_bitbm25.so' | head -1)
	[ -n "$lib" ] && [ "$lib" -nt "$tree/extracted" ] || refuse "$name ($commit): no library newer than the extraction; not measuring" "$tree/build.log"
	control=$(find "$pkg" -name pg_bitbm25.control | head -1)
	sed "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control" >"$control.new" && mv "$control.new" "$control"
	data=$RUN/data-$name
	"$BIN/initdb" -D "$data" -A trust -E UTF8 --locale=C >/dev/null
	{
		echo "port = $3"
		echo "listen_addresses = ''"
		echo "unix_socket_directories = '$SOCK'"
		echo "extension_control_path = '$(dirname "$(dirname "$control")"):\$system'"
		echo "shared_buffers = 256MB"
		echo "fsync = off"
		echo "max_parallel_workers_per_gather = 0"
	} >>"$data/postgresql.conf"
	if "$BIN/pg_isready" -q -h "$SOCK" -p "$3"; then
		refuse "$name: a server already answers at $SOCK, port $3; not measuring"
	fi
	STARTED="$STARTED $data"
	"$BIN/pg_ctl" -D "$data" -l "$data/log" -w start >/dev/null || refuse "$name: its server did not start (port $3)" "$data/log"
	"$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h "$SOCK" -p "$3" -d postgres -c "CREATE EXTENSION pg_bitbm25" -f "$AB_SETUP" >/dev/null 2>"$data/setup.err" || {
		cat "$data/log" "$data/setup.err" >"$data/setup.diag" 2>/dev/null
		refuse "$name: CREATE EXTENSION or $AB_SETUP failed (psql's error, after the server log's end, below)" "$data/setup.diag"
	}
	echo "# $name=$commit: $(grep -E 'Compiling pg_bitbm25|Finished' "$tree/build.log" | tr -s ' ' | tr '\n' ';') library $lib $(date -r "$lib")" >>"$OUT"
}

echo "# Postgres A/B $LABEL: $3 vs $4, base $A, head $B, $ROUNDS rounds, from $REPO (bench/pg_ab/ab.sh)" >>"$OUT"
[ "$SCOPE" != run ] || take_bench_lock "Postgres A/B $LABEL"
build_side "$A" "${3#*=}" "$AB_PORT"
build_side "$B" "${4#*=}" "$((AB_PORT + 1))"
[ "$SCOPE" != measure ] || take_bench_lock "Postgres A/B $LABEL"
echo "# load at start: $(uptime)" >>"$OUT"
# psql's NULL in the framed results: no statement's value equals it
NULL=ab-null-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
round=1
while [ "$round" -le "$ROUNDS" ]; do
	if [ $((round % 2)) -eq 1 ]; then order="$A $B"; else order="$B $A"; fi
	n=0
	while IFS= read -r stmt; do
		n=$((n + 1))
		for v in $order; do
			if [ "$v" = "$A" ]; then port=$AB_PORT; else port=$((AB_PORT + 1)); fi
			printf '%s\n' "SELECT pg_backend_pid() AS pid \\gset" "\\setenv PID :pid" \
				"\\pset title '\\374'" "\\pset recordsep '\\376'" "\\pset fieldsep '\\377'" "\\pset null '$NULL'" \
				"\\o '$RUN/result'" "$stmt;" "\\o /dev/null" \
				"\\! python3 ${AB_INSTRUCTIONS:-$HERE/instructions.py} \$PID before" "$stmt;" "$stmt;" "$stmt;" "\\! python3 ${AB_INSTRUCTIONS:-$HERE/instructions.py} \$PID after" "$stmt;" |
				"$BIN/psql" -X -q -A -v ON_ERROR_STOP=1 -h "$SOCK" -p "$port" -d postgres >"$RUN/out" 2>"$RUN/err" ||
				refuse "round $round, $v, case $n ($stmt): psql failed" "$RUN/err"
			reading=$(python3 "$HERE/instructions.py" --read "$RUN/result" "$NULL" <"$RUN/out" 2>"$RUN/err") || refuse "round $round, $v, case $n ($stmt): not measured: $(cat "$RUN/err")" "$RUN/out"
			echo "round=$round variant=$v case=$n $reading" >>"$OUT"
		done
	done <"$AB_CASES"
	round=$((round + 1))
done
echo "# load at end: $(uptime)" >>"$OUT"
n=0
while IFS= read -r stmt; do n=$((n + 1)); printf '# case %s: %s\n' "$n" "$stmt" >>"$OUT"; done <"$AB_CASES"
python3 - "$OUT" "$A" "$B" "$(git -C "$REPO" rev-parse --short "${3#*=}^{commit}")" "$(git -C "$REPO" rev-parse --short "${4#*=}^{commit}")" >>"$OUT" <<'PY' || { echo "results differ between the sides or rounds named in $OUT" >&2; exit 1; }
import statistics as st, sys
path, a, b, a_sha, b_sha = sys.argv[1:6]
runs, cases = {}, []
for line in open(path):
    if line.startswith("round="):
        kv = dict(x.split("=", 1) for x in line.split())
        runs.setdefault((kv["variant"], kv["case"]), []).append(kv)
        if kv["case"] not in cases:
            cases.append(kv["case"])
differ = False
for case in cases:
    x = [float(r["instructions"]) for r in runs[(a, case)]]
    y = [float(r["instructions"]) for r in runs[(b, case)]]
    result = {}
    for v in (a, b):
        for r in runs[(v, case)]:
            if (v, int(r["round"])) in result:
                sys.exit(f"two results of round {r['round']}, {v}, case {case}")
            result[(v, int(r["round"]))] = r["result"]
    rounds = sorted({rd for _, rd in result})
    bad = [f"round {rd}: {a} and {b}" for rd in rounds if result.get((a, rd)) != result.get((b, rd))]
    bad += [f"round {rd}: {v} and its round {rounds[0]}" for v in (a, b) for rd in rounds[1:] if result.get((v, rd)) != result.get((v, rounds[0]))]
    differ = differ or bool(bad)
    print(f"# median case {case} instructions: base {a}={a_sha} {st.median(x) / 1e6:.2f}M [{min(x) / 1e6:.2f}-{max(x) / 1e6:.2f}], head {b}={b_sha} {st.median(y) / 1e6:.2f}M [{min(y) / 1e6:.2f}-{max(y) / 1e6:.2f}], head vs base {(st.median(y) / st.median(x) - 1) * 100:+.3f}%; results {'DIFFER (' + '; '.join(bad) + ')' if bad else 'equal'}")
sys.exit(1 if differ else 0)
PY
echo "$OUT"
