#!/bin/sh
# pgdylib.sh COMMIT...: each COMMIT's pg_bitbm25 release library (pg18, default features, the
# pg_ab harness's build) built in turn at one path ($D/pgdy/src, one target dir), copied to
# $D/pgdy/<commit>.dylib; the caller holds the build lock
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
P=$D/pgdy; mkdir -p $P
for c in "$@"; do
	/bin/rm -rf $P/src/src $P/src/pg/src $P/src/tests $P/src/examples
	mkdir -p $P/src
	git -C $W archive $c Cargo.lock Cargo.toml examples src tests pg vendor | tar -x -m -C $P/src
	(cd $P/src/pg && CARGO_TARGET_DIR=$P/target cargo build --release --offline --lib --features pg18 > $P/build-$c.log 2>&1); echo "$c rc=$?"
	cp $P/target/release/libpg_bitbm25.dylib $P/$c.dylib
done
