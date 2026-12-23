#!/bin/sh
# fixes-fr8: the short-title cases (titles/) for two commits under callgrind, on Linux with no perf.
# They reach what the engine harness's cases don't: a field highlighter's remembered bounds and its
# short slots (item 2) and a snippet's engine part. Instructions a call, one line a case, and the
# head's change. Compare commits that have FieldHighlighter as it is now (4c01169 or later).
# usage, from a checkout of the repository: sh fr8-titles-linux.sh BASE HEAD WORKDIR
set -eu
base=$1 head=$2 work=$3
repo=$(git rev-parse --show-toplevel)
tools=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work"
work=$(cd "$work" && pwd)
for side in base head; do
	eval "sha=\$$side"
	rm -rf "$work/$side"
	mkdir -p "$work/$side/engine"
	git -C "$repo" archive "$sha" | tar -x -m -C "$work/$side/engine"
	cp -R "$tools/titles" "$work/$side/titles"
	sed "s|ENGINE|$work/$side/engine|" "$tools/titles/Cargo.toml" >"$work/$side/titles/Cargo.toml"
	cp "$work/$side/engine/Cargo.lock" "$work/$side/titles/Cargo.lock" # each side the versions its commit pins
	(cd "$work/$side/titles" && CARGO_TARGET_DIR="$work/$side/target" cargo build --release --offline)
done
for case in 0 1 2 3 4 5; do
	for side in base head; do
		valgrind --tool=callgrind --collect-atstart=no --toggle-collect=ab_phase --callgrind-out-file="$work/$side/cg.$case" "$work/$side/target/release/titles" "$case" >"$work/$side/out.$case" 2>"$work/$side/err.$case"
	done
	what=$(sed 's/: .*//' "$work/head/out.$case")
	out() { sed 's/.*output \([0-9]*\).*/\1/' "$work/$1/out.$case"; }
	[ "$(out base)" = "$(out head)" ] || { echo "$what: the outputs differ: $(out base) and $(out head)" >&2; exit 1; }
	# 1,600 titles, 20 passes
	awk -v what="$what" -v b="$(awk '/^summary:/ { print $2 }' "$work/base/cg.$case")" -v h="$(awk '/^summary:/ { print $2 }' "$work/head/cg.$case")" 'BEGIN { printf "%s: base %.0f, head %.0f instructions a call, head vs base %+.3f%%\n", what, b / 32000, h / 32000, (h / b - 1) * 100 }'
done
