#!/bin/sh
# Task 10 fix 2 close (t10-fix2-brief.md step 5; a copy of t10-fix1-close.sh): on the committed tree, each step under the build
# lock (taken and released per step, so other agents' builds interleave). Engine cargo test, cargo test --features measure,
# merge_memory, the warnings in every set bd-close.sh counts (compared with Task 10's close, t10-close-warnings.log), the
# Step 0 link check, CHECK18, CHECK17. It refuses a tree with tracked changes, and checks there are none at its end.
# usage: sh t10-fix2-close.sh   (from anywhere)
set -u
R=/Volumes/ExternalData/exp/bitbm25-wp
W=$R/.superpowers/sdd/2026-12-14-write-path
L="/usr/bin/lockf -k $W/build.lock"
export CARGO_HOME=/Volumes/ExternalData/XDG/cargo RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp
export PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5
export BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"
export PATH=/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin:$CARGO_HOME/bin:$PATH
cd "$R" || exit 1
git diff --quiet HEAD || { echo "tracked changes; not running"; exit 1; }
[ -z "$(git ls-files --others --exclude-standard -- pg src tests)" ] || { echo "untracked files in pg, src or tests; not running"; exit 1; }
head=$(git rev-parse --short HEAD)

{ echo "head=$head"; $L cargo test 2>&1; echo "exit=$?"; } >"$W/t10-fix2-close-engine.log"
{ echo "head=$head"; $L cargo test --features measure 2>&1; echo "exit=$?"; } >"$W/t10-fix2-close-engine-measure.log"
{ echo "head=$head"; $L cargo test --test merge_memory --features oracle,fail_reservation,negative_control -- --test-threads=1 2>&1; echo "exit=$?"; } >"$W/t10-fix2-close-mm.log"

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
} >"$W/t10-fix2-close-warnings.log"
# the counts beside Task 10's close, set by set
python3 - "$W/t10-close-warnings.log" "$W/t10-fix2-close-warnings.log" >"$W/t10-fix2-close-warnings-compare.log" <<'EOF'
import re, sys
def counts(p):
    return {m.group(1): int(m.group(2)) for m in re.finditer(r'^(.*cargo check.*features=\[[^\]]*\]) warning lines=(\d+)', open(p).read(), re.M)}
base, head = counts(sys.argv[1]), counts(sys.argv[2])
bad = 0
for k in base:
    ok = head.get(k) == base[k]
    bad += not ok
    print(f"{'equal' if ok else 'DIFFERENT'}: {k}: Task 10 {base[k]}, fix 2 {head.get(k)}")
print("all equal" if bad == 0 else f"{bad} sets differ")
EOF

cd "$R/pg"
# Step 0: the lib test binary links with no Postgres symbol (no dynamic_lookup), in its own target dir
{ echo "head=$head"; $L sh -c 'RUSTFLAGS= CARGO_TARGET_DIR=target/link-check cargo test --lib --no-run --no-default-features --features "pg18 pg_test"' 2>&1; echo "exit=$?"; } >"$W/t10-fix2-close-linkcheck.log"
{ echo "head=$head"; $L sh -c 'BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGPORT=29718 ./check.sh 18' 2>&1; echo "exit=$?"; } >"$W/t10-fix2-close-check18.log"
{ echo "head=$head"; $L sh -c 'env -u BITBM25_PREV_INSTALL PGPORT=29717 ./check.sh 17' 2>&1; echo "exit=$?"; } >"$W/t10-fix2-close-check17.log"

cd "$R"
if git diff --quiet HEAD; then echo "no tracked changes at the end" >>"$W/t10-fix2-close-check17.log"; else { echo "TRACKED CHANGES AT THE END:"; git status --short --untracked-files=no; } >>"$W/t10-fix2-close-check17.log"; fi
echo "close done at $head"
