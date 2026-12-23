#!/bin/sh
# fixes-fr5 Minor 2: heldabort-main.rs against the engine at COMMIT ($2), built as NAME ($1) under
# each panic strategy (release profile, CARGO_PROFILE_RELEASE_PANIC), then run; prints each run's
# output and exit status. The source tree and crate live in the exp folder bitbm25-fr5-bench.
. "$(dirname "$0")/env.sh"
n=${1:?name}; c=${2:?commit}
R=$D/heldabort; mkdir -p $R; cd $R
/bin/rm -rf src-$n; mkdir -p src-$n
git -C $W archive $c Cargo.lock Cargo.toml examples src tests vendor | tar -x -m -C src-$n
echo "# heldabort $n: $(git -C $W rev-parse --short $c), $(rustc --version)"
for p in unwind abort; do
	b=crate-$n-$p; /bin/rm -rf $b; mkdir -p $b/src
	cat > $b/Cargo.toml <<TOML
[package]
name = "heldabort"
version = "0.1.0"
edition = "2021"

[dependencies]
bitbm25 = { path = "../src-$n", default-features = false }

[workspace]

[patch.crates-io]
rust-stemmers = { path = "../src-$n/vendor/rust-stemmers" }
TOML
	cp $X/fr5-tools/heldabort-main.rs $b/src/main.rs; cp src-$n/Cargo.lock $b/Cargo.lock
	(cd $b && /usr/bin/lockf -k $BUILD_LOCK env CARGO_PROFILE_RELEASE_PANIC=$p cargo build --release --offline >build.log 2>&1) || { echo "$n $p: build failed"; tail -20 $b/build.log; continue; }
	echo "## $n built with CARGO_PROFILE_RELEASE_PANIC=$p: $(grep -E 'Compiling bitbm25|Finished' $b/build.log | tr -s ' ' | tr '\n' ';')"
	$b/target/release/heldabort; rc=$?
	echo "## $n $p: exit status $rc$( [ $rc -gt 128 ] && echo " (signal $((rc - 128)))")"
done
