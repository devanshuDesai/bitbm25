#!/bin/sh
# Task 9 follow-up (bulk delete) close: Task 9 close's suites on the committed tree, each step under the build lock (taken and
# released per step, so other agents' builds interleave).
# usage: sh bd-close.sh   (from anywhere; refuses a dirty tracked tree)
set -u
R=/Volumes/ExternalData/exp/bitbm25-wp
W=$R/.superpowers/sdd/2026-12-14-write-path
L="/usr/bin/lockf -k $W/build.lock"
export CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp
export BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"
export PATH=/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin:$CARGO_HOME/bin:$PATH
cd "$R" || exit 1
git diff --quiet HEAD -- . ':!.superpowers' || { echo "tracked changes outside the ledger; not running"; exit 1; }
head=$(git rev-parse --short HEAD)

{ echo "head=$head"; $L cargo test 2>&1; echo "exit=$?"; } >"$W/bd-close-engine.log"
{ echo "head=$head"; $L cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1 2>&1; echo "exit=$?"; } >"$W/bd-close-mm.log"

{
	echo "head=$head"
	for f in "" oracle measure negative_control fail_reservation oracle,fail_reservation,negative_control; do
		out=$($L cargo check --tests ${f:+--features $f} 2>&1); rc=$?
		echo "engine cargo check --tests features=[$f] warning lines=$(echo "$out" | grep -c '^warning') rc=$rc"
	done
	cd pg
	for f in pg18 pg18,measure pg18,pg_test pg18,injection_points pg18,negative_control pg18,diag_skip_input_crc pg18,pg_test,injection_points; do
		out=$($L cargo check --no-default-features --features $f 2>&1); rc=$?
		echo "pg cargo check features=[$f] warning lines=$(echo "$out" | grep -c '^warning') (includes the summary line) rc=$rc"
		echo "$out" | grep -A3 '^warning' | grep -E '^ *--> ' | sed 's/^/    /'
	done
	out=$($L cargo check --tests --no-default-features --features pg18,pg_test 2>&1); rc=$?
	echo "pg cargo check --tests features=[pg18,pg_test] warning lines=$(echo "$out" | grep -c '^warning') (includes the summary line) rc=$rc"
	echo done
} >"$W/bd-close-warnings.log"

cd "$R/pg"
{ echo "head=$head"; $L sh -c 'BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGPORT=29718 ./check.sh 18' 2>&1; echo "exit=$?"; } >"$W/bd-close-check18.log"
{ echo "head=$head"; $L sh -c 'env -u BITBM25_PREV_INSTALL PGPORT=29717 ./check.sh 17' 2>&1; echo "exit=$?"; } >"$W/bd-close-check17.log"

echo "close done at $head"
