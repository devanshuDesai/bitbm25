#!/bin/sh
# Engine A/B: W0's build and merge (main.rs, binary t9bench) for two commits, each built fresh.
#
#   AB_DIR=<dir> bench/engine_ab/ab.sh LABEL ROUNDS BASE_NAME=COMMIT HEAD_NAME=COMMIT
#
# The first side is the base, the second the head. Every median line says so, with each side's
# name and commit (`base a=<sha> <value>, head b=<sha> <value>, head vs base <signed %>`), and a
# percentage is always the head's change from the base.
#
# Every source tree, bench crate and build of a run is its own ($AB_DIR/run-<id>, removed at exit),
# so runs at once under one AB_DIR, with the same side names, never build or measure each other's
# sources. <id> is the run's start time and a suffix mktemp(1) makes unique; the log is
# $AB_LOGS/ab-LABEL-<id>.log (AB_LOGS defaults to $AB_DIR), which the run creates, never writing
# into another run's, and each side's whole build output is beside it, in
# ab-LABEL-<id>-build-NAME.txt. BENCH_LOCK (default /Volumes/ExternalData/bench.lock) is a directory lock,
# with owner.txt inside. By default (AB_LOCK_SCOPE=run, bench/ab_lib.sh) the run holds it from
# before its first build to its exit and, if BUILD_LOCK (a lockf(1) file) is set, holds that around
# the whole run too, as fixes-fr5's run-clean.sh did: nothing else times while this run builds, and
# no one else's build runs while it measures. AB_LOCK_SCOPE=measure takes BENCH_LOCK only for the
# timed rounds and BUILD_LOCK only around each build, as before; its numbers carry no whole-run
# claim. Do not run the script itself under BUILD_LOCK: it takes that lock itself. cargo comes from
# the caller's environment.
#
# A refusal (a build that failed, left a stale binary or resolved unpinned versions) prints its
# reason and copies the last lines of the build log into the run log before the run directory is
# removed, and says so.
#
# Builds must not be reused. git archive stamps every file with its commit's time, and a plain tar
# extraction keeps those times, so cargo can judge the sources older than the last build and keep
# the old binary (Task 9 fix round 1: a bisect measured stale binaries). So each tree is extracted
# with tar -m, and a side is measured only if its build compiled bitbm25 and left a binary newer than
# the extraction. The commit a side extracted is written beside its binary, and the log names it from
# there. Each run compiles its bench's dependencies afresh, in a target directory of its own whatever
# CARGO_TARGET_DIR the caller has set.
#
# Each side builds against the dependency versions its commit's Cargo.lock pins. The bench crate is
# a workspace of its own, so cargo would otherwise resolve its dependencies afresh when its
# directory is new, to the newest versions then known, and keep them for later runs: a side built
# on another day can link other versions than its partner (Task 9 build: BASE's directory held
# unicode-segmentation 1.13.3, a new one 1.14.0, whose word splitting alone read 0.13-0.19% more
# build instructions). So the commit's Cargo.lock is the bench's, cargo runs offline, and a side
# is measured only if every registry package it built is a version that lock pins. The log names
# the compiler, which the caller's environment chooses. A side whose commit has vendor/rust-stemmers
# builds with it: the engine's [patch.crates-io] names it, but cargo applies [patch] only from the
# root workspace, so the bench crate repeats it (analysis_ab's rule).
#
# Each round runs both sides in alternating order on each of AB_MODES, main.rs's arguments a line:
# by default the builds, merges and queries below. A line per run and phase gives the phase's
# seconds and instructions (all threads, around the timed call), the process's instructions and its
# peak RSS; the medians follow, named by the mode, and by the phase too where a mode has several.
set -eu
[ $# -eq 4 ] || { echo "usage: AB_DIR=<dir> $0 LABEL ROUNDS BASE_NAME=COMMIT HEAD_NAME=COMMIT" >&2; exit 2; }
LABEL=$1
ROUNDS=$2
: "${AB_DIR:?set AB_DIR}"
AB_LOGS=${AB_LOGS:-$AB_DIR}
BENCH_LOCK=${BENCH_LOCK:-/Volumes/ExternalData/bench.lock}
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/../ab_lib.sh"
check_lock_scope
hold_build_lock "$0" "$@"
REPO=$(git -C "$HERE" rev-parse --show-toplevel)
mkdir -p "$AB_DIR" "$AB_LOGS"
RUN=$(mktemp -d "$AB_DIR/run-$(date +%Y%m%d-%H%M%S)-XXXXXX")
trap 'rm -rf "${RUN:?}"' EXIT
OUT=$AB_LOGS/ab-$LABEL-${RUN##*/run-}.log
(set -C && : >"$OUT") || { echo "$OUT already exists: not writing into another run's log" >&2; exit 1; }
release() {
	rm -f "$BENCH_LOCK/owner.txt"
	rmdir "$BENCH_LOCK" 2>/dev/null || true
	rm -rf "${RUN:?}"
}

# NAME COMMIT: export, build, check, copy the binary into $RUN
build_side() {
	name=$1
	commit=$(git -C "$REPO" rev-parse "$2^{commit}")
	tree=$RUN/$name
	bench=$RUN/bench-$name
	mkdir -p "$tree" "$bench/src"
	paths="Cargo.lock Cargo.toml examples src tests"
	patch=
	if git -C "$REPO" cat-file -e "$commit:vendor/rust-stemmers" 2>/dev/null; then
		paths="$paths vendor"
		patch="[patch.crates-io]
rust-stemmers = { path = \"../$name/vendor/rust-stemmers\" }"
	fi
	# shellcheck disable=SC2086 # the paths are words
	git -C "$REPO" archive "$commit" $paths | tar -x -m -C "$tree"
	features=
	if grep -q "pub use build_merge" "$tree/src/lib.rs"; then features='"build_merge"'; fi
	cat >"$bench/Cargo.toml" <<EOF
[package]
name = "t9bench"
version = "0.1.0"
edition = "2021"

[features]
default = [$features]
build_merge = [] # the side has the merge that ends a build in a budget

[dependencies]
bitbm25 = { path = "../$name", default-features = false }

[workspace]

[profile.release]
panic = "unwind"
lto = true
codegen-units = 1

$patch
EOF
	cp "$HERE/main.rs" "$bench/src/main.rs"
	cp "$tree/Cargo.lock" "$bench/Cargo.lock"
	echo "$commit" >"$bench/extracted" # the commit this side measures, beside its binary
	sleep 1 # so a binary built from this extraction is newer by any clock granularity
	built=0
	if [ -n "${BUILD_LOCK:-}" ]; then
		(cd "$bench" && CARGO_TARGET_DIR="$bench/target" /usr/bin/lockf -k "$BUILD_LOCK" cargo build --release --offline) >"$bench/build.log" 2>&1
	else
		(cd "$bench" && CARGO_TARGET_DIR="$bench/target" cargo build --release --offline) >"$bench/build.log" 2>&1
	fi || built=$?
	cp "$bench/build.log" "${OUT%.log}-build-$name.txt"
	[ "$built" = 0 ] || refuse "$name ($commit): its build failed; not measuring" "$bench/build.log"
	pinned=$(python3 - "$tree/Cargo.lock" "$bench/Cargo.lock" <<'EOF'
import re, sys
def registry(path):
    blocks = open(path).read().split("[[package]]")
    return {(re.search(r'name = "(.*)"', b)[1], re.search(r'version = "(.*)"', b)[1]) for b in blocks if 'source = "registry+' in b}
pins, built = registry(sys.argv[1]), registry(sys.argv[2])
extra = sorted(built - pins)
print(len(built) if not extra else "not pinned: " + ", ".join(f"{n} {v}" for n, v in extra))
EOF
)
	case $pinned in
	[0-9]*) ;;
	*)
		refuse "$name ($commit): built $pinned by its Cargo.lock; not measuring" "$bench/build.log"
		;;
	esac
	bin=$bench/target/release/t9bench
	if ! grep -q "Compiling bitbm25 v" "$bench/build.log"; then
		refuse "$name ($commit): the build did not compile bitbm25, so its binary may be an earlier one; not measuring" "$bench/build.log"
	fi
	if [ ! "$bin" -nt "$bench/extracted" ]; then
		refuse "$name ($commit): $bin is not newer than the extraction; not measuring" "$bench/build.log"
	fi
	if [ -n "$patch" ] && ! grep -q "Compiling rust-stemmers v1.2.0 (" "$bench/build.log"; then
		refuse "$name ($commit): the vendored rust-stemmers was not built; not measuring" "$bench/build.log"
	fi
	cp "$bin" "$RUN/$name.bin"
	echo "# $name=$(cat "$bench/extracted"): $(grep -E 'Compiling (bitbm25|rust-stemmers)|Finished' "$bench/build.log" | tr -s ' ' | tr '\n' ';') binary $(stat -f '%Sm' "$bin"); $pinned registry packages, each as its Cargo.lock pins" >>"$OUT"
}

MODES=${AB_MODES:-"build 300000
merge 600000 8 1
merge 600000 8 4
parts 300000 3
flush 100000
prepared 300000 6 1 appended
prepared 300000 6 1 dealt
prepared 300000 6 4 dealt
prepared 300000 6 1 row
build 300000 paths
parts 300000 3 paths
prepared 300000 6 1 dealt paths
build 300000 columns
parts 300000 3 columns
prepared 300000 6 1 dealt columns
runs 300000 4 appended 0
runs 300000 4 dealt 0
runs 300000 4 appended 0 positions
runs 300000 4 appended 0 keywords
query 300000"}
A=${3%%=*}
B=${4%%=*}
[ "$A" != "$B" ] || { echo "the two sides need different names" >&2; exit 2; }
echo "# engine A/B $LABEL: $3 vs $4, base $A, head $B, $ROUNDS rounds, from $REPO (bench/engine_ab/ab.sh), $(rustc --version 2>&1)" >>"$OUT"
[ "$SCOPE" != run ] || take_bench_lock "engine A/B $LABEL"
build_side "$A" "${3#*=}"
build_side "$B" "${4#*=}"
[ "$SCOPE" != measure ] || take_bench_lock "engine A/B $LABEL"
echo "# load at start: $(uptime)" >>"$OUT"
round=1
while [ "$round" -le "$ROUNDS" ]; do
	if [ $((round % 2)) -eq 1 ]; then order="$A $B"; else order="$B $A"; fi
	while IFS= read -r mode; do
		for v in $order; do
			# shellcheck disable=SC2086 # $mode is the bench's arguments
			r=$({ /usr/bin/time -l "$RUN/$v.bin" $mode </dev/null; } 2>&1) || refuse "$v $mode exited with status $?: $r"
			ins=$(echo "$r" | awk '/instructions retired/{print $1}')
			rss=$(echo "$r" | awk '/maximum resident set size/{print $1}')
			phases=$(echo "$r" | awk -F'\t' -v m="$(echo "$mode" | tr ' ' '_')" '/_seconds/ && $NF ~ /^[0-9]+$/ { n++; name[n] = $1; s[n] = $2; i[n] = $NF }
				END { for (k = 1; k <= n; k++) { sub(/_seconds$/, "", name[k]); print "mode=" m (n > 1 ? ":" name[k] : ""), "seconds=" s[k], "phase_instructions=" i[k] } }')
			[ -n "$phases" ] || refuse "$v $mode printed no phase: $r"
			echo "$phases" | sed "s/^/round=$round variant=$v /; s/\$/ instructions=$ins maxrss=$rss/" >>"$OUT"
		done
	done <<EOF
$MODES
EOF
	round=$((round + 1))
done
echo "# load at end: $(uptime)" >>"$OUT"
python3 - "$OUT" "$A" "$B" "$(git -C "$REPO" rev-parse --short "${3#*=}^{commit}")" "$(git -C "$REPO" rev-parse --short "${4#*=}^{commit}")" >>"$OUT" <<'EOF'
import statistics as st, sys
path, a, b, a_sha, b_sha = sys.argv[1:6]
runs = {}
for line in open(path):
    if line.startswith("round="):
        kv = dict(x.split("=", 1) for x in line.split())
        runs.setdefault((kv["variant"], kv["mode"]), []).append(kv)
for mode in dict.fromkeys(mode for _, mode in runs):
    row = []
    for key, unit in (("phase_instructions", 1e9), ("seconds", 1)):
        x = [float(r[key]) for r in runs[(a, mode)]]
        y = [float(r[key]) for r in runs[(b, mode)]]
        row.append(f"{key}: base {a}={a_sha} {st.median(x) / unit:.4f} [{min(x) / unit:.4f}-{max(x) / unit:.4f}], head {b}={b_sha} {st.median(y) / unit:.4f} [{min(y) / unit:.4f}-{max(y) / unit:.4f}], head vs base {(st.median(y) / st.median(x) - 1) * 100:+.2f}%")
    print(f"# median {mode}: " + "; ".join(row))
EOF
echo "$OUT"
