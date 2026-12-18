#!/bin/sh
# draft.sh up|down|run SETUP|case FILE: two scratch clusters (36812b9 on 29957, 98eb1cb on 29958)
# with $W/target/pkg-COMMIT's pg_bitbm25, as bench/pg_ab sets them up, for drafting its cases
. "$(dirname "$0")/env.sh"
BIN=$("$PG_CONFIG" --bindir)
sides=${SIDES:-"36812b9:29957 98eb1cb:29958"}
case $1 in
up)
	for s in $sides; do
		c=${s%%:*} port=${s#*:} data=$W/target/draft-$c
		lib=$(find "$W/target/pkg-$c" -name pg_bitbm25.dylib | head -1)
		control=$(find "$W/target/pkg-$c" -name pg_bitbm25.control | head -1)
		sed -i '' "s|^module_pathname = .*|module_pathname = '${lib%.*}'|" "$control"
		/bin/rm -rf "$data"
		"$BIN/initdb" -D "$data" -A trust -E UTF8 --locale=C >/dev/null
		printf "port = %s\nextension_control_path = '%s:\$system'\nshared_buffers = 256MB\nfsync = off\nmax_parallel_workers_per_gather = 0\n" "$port" "$(dirname "$(dirname "$control")")" >>"$data/postgresql.conf"
		"$BIN/pg_ctl" -D "$data" -l "$data/log" -w start >/dev/null
		"$BIN/psql" -X -q -h localhost -p "$port" -d postgres -c "CREATE EXTENSION pg_bitbm25"
	done ;;
down)
	for s in $sides; do "$BIN/pg_ctl" -D "$W/target/draft-${s%%:*}" -m fast stop; done ;;
run)
	for s in $sides; do echo "== ${s%%:*}"; "$BIN/psql" -X -q -v ON_ERROR_STOP=1 -h localhost -p "${s#*:}" -d postgres -f "$2" 2>&1 | tail -5; done ;;
case)
	# each line of FILE on both sides: backend milliseconds of one run (after one warm run), and an
	# md5 of the output; the md5s must match
	n=0
	while IFS= read -r stmt; do
		n=$((n + 1))
		for s in $sides; do
			out=$(printf '%s\n' "\\o /dev/null" "$stmt;" "\\o" "\\timing on" "\\o $W/target/draft-out-${s%%:*}" "$stmt;" | "$BIN/psql" -X -q -A -h localhost -p "${s#*:}" -d postgres 2>&1 | grep -E 'Time:|ERROR|FATAL|server closed' | tr '\n' ' ')
			printf "case %s %s %s lines=%s %s\n" "$n" "${s%%:*}" "$(md5 -q "$W/target/draft-out-${s%%:*}")" "$(wc -l <"$W/target/draft-out-${s%%:*}" | tr -d " ")" "$out"
		done
	done <"$2" ;;
esac
