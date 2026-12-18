#!/bin/sh
# Engine A/B: W0's build and merge (main.rs, binary t9bench) for two commits, each built fresh.
#
#   AB_DIR=<dir> bench/engine_ab/ab.sh LABEL ROUNDS NAME=COMMIT NAME=COMMIT
#
# Each side's engine tree goes to $RUN/NAME and its bench crate, with its own target directory,
# to $RUN/bench-NAME, where RUN ($AB_DIR/run-LABEL-<time>-<pid>) is this run's alone and is
# removed when it ends. The bench crate's Cargo.lock is the engine tree's, cargo builds offline, and
# a side is measured only if every registry package it built is a version that lock pins (Task 9
# build: a bench directory made on another day linked newer crates and moved W0's build). The log is
# $AB_LOGS/ab-LABEL-<time>.log (AB_LOGS defaults to $AB_DIR), each side's build output beside it in
# ab-LABEL-<time>-build-NAME.log. BUILD_LOCK, if set, is a lockf(1) file each build holds.
# BENCH_LOCK (default /Volumes/ExternalData/bench.lock) is a directory lock, with owner.txt
# inside, that the timed rounds hold. cargo comes from the caller's environment. Do not run the
# script itself under BUILD_LOCK: its builds take that lock.
#
# Builds must not be reused. git archive stamps every file with its commit's time, and a plain tar
# extraction keeps those times, so cargo can judge the sources older than the last build and keep
# the old binary (Task 9 fix round 1: a bisect measured stale binaries). So each tree is extracted
# with tar -m, and a side is measured only if its build compiled bitbm25 and left a binary newer than
# the extraction. Nothing a run extracts, builds or measures is shared with another run, so a run
# started beside it on the same AB_DIR and side name can't replace its sources or its binary (Task
# 9 fix round 3); the commit a side extracted is written beside its binary, and the log names it
# from there. Each run compiles its bench's dependencies afresh.
#
# Each round runs both sides in alternating order on: build 300000 rows; merge of 8 segments,
# 600,000 rows, 1 and 4 threads. A line per run gives the phase's seconds and instructions (all
# threads, around the timed call), the process's instructions and its peak RSS; the medians follow.
set -eu
[ $# -eq 4 ] || { echo "usage: AB_DIR=<dir> $0 LABEL ROUNDS NAME=COMMIT NAME=COMMIT" >&2; exit 2; }
LABEL=$1
ROUNDS=$2
: "${AB_DIR:?set AB_DIR}"
AB_LOGS=${AB_LOGS:-$AB_DIR}
BENCH_LOCK=${BENCH_LOCK:-/Volumes/ExternalData/bench.lock}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(git -C "$HERE" rev-parse --show-toplevel)
STAMP=$(date +%Y%m%d-%H%M%S)
OUT=$AB_LOGS/ab-$LABEL-$STAMP.log
RUN=$AB_DIR/run-$LABEL-$STAMP-$$
mkdir -p "$AB_DIR" "$AB_LOGS" "$RUN"
trap 'rm -rf "${RUN:?}"' EXIT

# NAME COMMIT: extract, build and check in $RUN; the binary measured is $RUN/bench-NAME's
build_side() {
	name=$1
	tree=$RUN/$name
	bench=$RUN/bench-$name
	log=${OUT%.log}-build-$name.log
	mkdir -p "$tree" "$bench/src"
	commit=$(git -C "$REPO" rev-parse "$2^{commit}")
	git -C "$REPO" archive "$commit" Cargo.lock Cargo.toml examples src tests | tar -x -m -C "$tree"
	cp "$tree/Cargo.lock" "$bench/Cargo.lock"
	cat >"$bench/Cargo.toml" <<EOF
[package]
name = "t9bench"
version = "0.1.0"
edition = "2021"

[dependencies]
bitbm25 = { path = "../$name", default-features = false }

[workspace]

[profile.release]
panic = "unwind"
lto = true
codegen-units = 1
EOF
	cp "$HERE/main.rs" "$bench/src/main.rs"
	echo "$commit" >"$bench/extracted" # the commit this side measures, beside its binary
	sleep 1 # so a binary built from this extraction is newer by any clock granularity
	if [ -n "${BUILD_LOCK:-}" ]; then
		(cd "$bench" && CARGO_TARGET_DIR="$bench/target" /usr/bin/lockf -k "$BUILD_LOCK" cargo build --release --offline) >"$log" 2>&1
	else
		(cd "$bench" && CARGO_TARGET_DIR="$bench/target" cargo build --release --offline) >"$log" 2>&1
	fi || { tail -20 "$log" >&2; exit 1; }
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
		echo "$name ($2): built $pinned by its Cargo.lock; not measuring" >&2
		exit 1
		;;
	esac
	bin=$bench/target/release/t9bench
	if ! grep -q "Compiling bitbm25 v" "$log"; then
		echo "$name ($2): the build did not compile bitbm25, so its binary may be an earlier one; not measuring (see $log)" >&2
		exit 1
	fi
	if [ ! "$bin" -nt "$bench/extracted" ]; then
		echo "$name ($2): $bin is not newer than the extraction; not measuring" >&2
		exit 1
	fi
	echo "# $name=$(cat "$bench/extracted"): $(grep -E 'Compiling bitbm25|Finished' "$log" | tr -s ' ' | tr '\n' ';') binary $(stat -f '%Sm' "$bin"); $pinned registry packages, each as its Cargo.lock pins" >>"$OUT"
}

A=${3%%=*}
B=${4%%=*}
[ "$A" != "$B" ] || { echo "the two sides need different names" >&2; exit 2; }
echo "# engine A/B $LABEL: $3 vs $4, $ROUNDS rounds, from $REPO (bench/engine_ab/ab.sh); $(rustc --version 2>&1)" >"$OUT"
build_side "$A" "${3#*=}"
build_side "$B" "${4#*=}"

release() {
	rm -f "$BENCH_LOCK/owner.txt"
	rmdir "$BENCH_LOCK" 2>/dev/null || true
	rm -rf "${RUN:?}"
}
until mkdir "$BENCH_LOCK" 2>/dev/null; do sleep 5; done
trap release EXIT
trap 'exit 130' INT TERM
echo "engine A/B $LABEL ($REPO, pid $$) $(date)" >"$BENCH_LOCK/owner.txt"
echo "# load at start: $(uptime)" >>"$OUT"
round=1
while [ "$round" -le "$ROUNDS" ]; do
	if [ $((round % 2)) -eq 1 ]; then order="$A $B"; else order="$B $A"; fi
	for mode in "build 300000" "merge 600000 8 1" "merge 600000 8 4"; do
		for v in $order; do
			# shellcheck disable=SC2086 # $mode is the bench's arguments
			r=$({ /usr/bin/time -l "$RUN/bench-$v/target/release/t9bench" $mode; } 2>&1)
			secs=$(echo "$r" | awk -F'\t' '/_seconds/{print $2}')
			phase=$(echo "$r" | awk -F'\t' '/_seconds/{print $NF}')
			ins=$(echo "$r" | awk '/instructions retired/{print $1}')
			rss=$(echo "$r" | awk '/maximum resident set size/{print $1}')
			[ -n "$phase" ] || { echo "$v $mode printed no phase: $r" >&2; exit 1; }
			echo "round=$round variant=$v mode=$(echo "$mode" | tr ' ' '_') seconds=$secs phase_instructions=$phase instructions=$ins maxrss=$rss" >>"$OUT"
		done
	done
	round=$((round + 1))
done
echo "# load at end: $(uptime)" >>"$OUT"
python3 - "$OUT" "$A" "$B" >>"$OUT" <<'EOF'
import statistics as st, sys
path, a, b = sys.argv[1:4]
runs = {}
for line in open(path):
    if line.startswith("round="):
        kv = dict(x.split("=", 1) for x in line.split())
        runs.setdefault((kv["variant"], kv["mode"]), []).append(kv)
for mode in ("build_300000", "merge_600000_8_1", "merge_600000_8_4"):
    row = []
    for key, unit in (("phase_instructions", 1e9), ("seconds", 1)):
        x = [float(r[key]) for r in runs[(a, mode)]]
        y = [float(r[key]) for r in runs[(b, mode)]]
        row.append(f"{key} {st.median(x) / unit:.4f} [{min(x) / unit:.4f}-{max(x) / unit:.4f}] vs {st.median(y) / unit:.4f} [{min(y) / unit:.4f}-{max(y) / unit:.4f}] ({(st.median(y) / st.median(x) - 1) * 100:+.2f}%)")
    print(f"# median {mode} {b} vs {a}: " + "; ".join(row))
EOF
echo "$OUT"
