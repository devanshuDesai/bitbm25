#!/bin/sh
# The warning lines of every check the write path's baseline counts (t9-fr2-final-warnings.log):
# `grep -c '^warning'` of each cargo check's output, the summary line included, and its error
# lines (a check that fails counts nothing). Run under the build lock from the worktree; each
# check's output goes to $OUTDIR (default: a warnings/ directory beside this script).
set -u
W=$(git rev-parse --show-toplevel)
OUTDIR=${OUTDIR:-$(cd "$(dirname "$0")" && pwd)/logs/warnings}
mkdir -p "$OUTDIR"
export PGRX_HOME=${PGRX_HOME:-/Volumes/ExternalData/XDG/pgrx-wp}
echo "head=$(git -C "$W" rev-parse --short HEAD)"
count() { # LABEL LOG
	echo "$1 warning lines=$(grep -c '^warning' "$2") error lines=$(grep -c '^error' "$2")"
}
cd "$W"
for f in "" oracle measure negative_control fail_reservation oracle,fail_reservation,negative_control; do
	log=$OUTDIR/engine-$(echo "x$f" | tr , -).log
	cargo check --offline --tests --features "$f" >"$log" 2>&1
	count "engine cargo check --tests features=[$f]" "$log"
done
cd "$W/pg"
for f in pg18 pg18,measure pg18,pg_test pg18,injection_points pg18,negative_control pg18,diag_skip_input_crc pg18,pg_test,injection_points; do
	log=$OUTDIR/pg-$(echo "$f" | tr , -).log
	cargo check --offline --features "$f" >"$log" 2>&1
	count "pg cargo check features=[$f]" "$log"
done
log=$OUTDIR/pg-tests-pg18-pg_test.log
cargo check --offline --tests --features "pg18,pg_test" >"$log" 2>&1
count "pg cargo check --tests features=[pg18,pg_test]" "$log"
echo done
