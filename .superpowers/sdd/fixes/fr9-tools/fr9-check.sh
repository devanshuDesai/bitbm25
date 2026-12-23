#!/bin/sh
# fixes-fr9: type checks only (no test runs on this Mac but what macOS or Lindera needs): the engine
# with no feature and with the packaged ones, its tests included; the extension; and the analysis
# A/B's program, this Mac's and the Linux copy, each in a bench crate against the worktree
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
rc=0
cd $W && cargo check --offline --tests || rc=1
sh $X/fr7-tools/fr7-check.sh || rc=1
for main in $W/bench/analysis_ab/main.rs $X/fr7-tools/linux/analysis_main.rs; do
	d=$X/fr7-red/abench-check
	/bin/rm -rf "$d" && mkdir -p "$d/src" && cp "$main" "$d/src/main.rs" && cp $W/Cargo.lock "$d/Cargo.lock"
	printf '[package]\nname = "abench"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nbitbm25 = { path = "%s", default-features = false }\n\n[workspace]\n\n[patch.crates-io]\nrust-stemmers = { path = "%s/vendor/rust-stemmers" }\n' "$W" "$W" >"$d/Cargo.toml"
	(cd "$d" && CARGO_TARGET_DIR=$X/fr7-red/target-abench cargo check --offline) || { echo "$main: failed"; rc=1; }
done
exit $rc
