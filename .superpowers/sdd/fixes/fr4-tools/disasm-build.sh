#!/bin/sh
# builds the analysis A/B bench binary (bench/analysis_ab, release, LTO) for NAME COMMIT pairs
D=$(cd "$(dirname "$0")" && pwd); W=/Volumes/ExternalData/exp/bitbm25-fixes
. $W/.superpowers/sdd/fixes/fr4-tools/env.sh
cd $(dirname "$0")
while [ $# -ge 2 ]; do
	n=$1; c=$2; shift 2
	/bin/rm -rf $n bench-$n; mkdir -p $n bench-$n/src
	git -C $W archive $c Cargo.lock Cargo.toml examples src tests vendor | tar -x -m -C $n
	cat > bench-$n/Cargo.toml <<TOML
[package]
name = "abench"
version = "0.1.0"
edition = "2021"

[dependencies]
bitbm25 = { path = "../$n", default-features = false }

[workspace]

[profile.release]
panic = "unwind"
lto = true
codegen-units = 1

[patch.crates-io]
rust-stemmers = { path = "../$n/vendor/rust-stemmers" }
TOML
	cp $W/bench/analysis_ab/main.rs bench-$n/src/main.rs; cp $n/Cargo.lock bench-$n/Cargo.lock
	(cd bench-$n && /usr/bin/lockf -k $BUILD_LOCK cargo build --release --offline > build.log 2>&1; echo $n rc=$?)
done
