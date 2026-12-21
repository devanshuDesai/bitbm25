#!/bin/sh
# fr6-benchbin.sh COMMIT...: fixes-fr6, the analysis A/B's bench binary (bench/analysis_ab/main.rs,
# its Cargo profile and offline lock rule) built for each COMMIT at one fixed path, so two commits'
# binaries differ only by their code (fixes-fr5b: a fresh path renames the crates' symbols and moves
# the code). Each binary is kept as $D/benchbin/bin-<sha>, with `nm` sizes of its functions in
# $D/benchbin/nm-<sha>.txt. Run with the build lock held (lockf on $BUILD_LOCK around this script).
# Then: fr6-benchrun.py runs the binaries alternately on cases and prints their counts.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
B=$D/benchbin; mkdir -p $B
for c in "$@"; do
	room
	sha=$(git -C $W rev-parse --short "$c^{commit}")
	/bin/rm -rf $B/src $B/bench
	mkdir -p $B/src $B/bench/src
	paths="Cargo.lock Cargo.toml examples src tests"
	patch=
	if git -C $W cat-file -e "$sha:vendor/rust-stemmers" 2>/dev/null; then
		paths="$paths vendor"
		patch='[patch.crates-io]
rust-stemmers = { path = "../src/vendor/rust-stemmers" }'
	fi
	# shellcheck disable=SC2086
	git -C $W archive $sha $paths | tar -x -m -C $B/src
	cat > $B/bench/Cargo.toml <<TOML
[package]
name = "abench"
version = "0.1.0"
edition = "2021"

[dependencies]
bitbm25 = { path = "../src", default-features = false${FR6_BIN_FEATURES:+, features = [$FR6_BIN_FEATURES]} }

[workspace]

[profile.release]
panic = "unwind"
lto = true
codegen-units = 1

$patch
TOML
	cp $W/bench/analysis_ab/main.rs $B/bench/src/main.rs
	cp $B/src/Cargo.lock $B/bench/Cargo.lock
	(cd $B/bench && cargo build --release --offline) > $B/build-$sha.log 2>&1 || { echo "$sha: build failed, see $B/build-$sha.log"; exit 1; }
	cp $B/bench/target/release/abench $B/bin-$sha
	nm -U --size-sort -S $B/bin-$sha 2>/dev/null | c++filt > $B/nm-$sha.txt || true
	echo "$sha: $B/bin-$sha __text $(size -m $B/bin-$sha | awk '/Section __text:/ { print $3; exit }') text_sha256 $(otool -t $B/bin-$sha | tail -n +3 | shasum -a 256 | cut -c1-16)"
done
