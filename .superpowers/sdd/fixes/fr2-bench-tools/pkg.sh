#!/bin/sh
# pkg.sh COMMIT...: each commit's release package of pg_bitbm25 in $W/target/pkg-COMMIT (as
# bench/pg_ab builds one), for drafting the A/B's SQL workloads by hand
. "$(dirname "$0")/env.sh"
for c in "$@"; do
	t=$W/target/pkgsrc-$c
	/bin/rm -rf "$t" "$W/target/pkg-$c"
	mkdir -p "$t"
	git -C "$W" archive "$c" Cargo.lock Cargo.toml examples src tests pg vendor | tar -x -m -C "$t"
	(cd "$t/pg" && /usr/bin/lockf -k "$LOCK" cargo pgrx package --pg-config "$PG_CONFIG" --out-dir "$W/target/pkg-$c") >"$t/build.log" 2>&1
	echo "$c rc=$? $(tail -1 "$t/build.log")"
done
