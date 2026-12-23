#!/bin/sh
# pgt.sh <log> <pg major> <test name>...: those pgrx tests (exact names), as `cargo pgrx test` runs them
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr2-tools/env.sh
log=$(cd "$(dirname "$1")" && pwd)/$(basename "$1"); v=$2; shift 2
export CARGO_TARGET_DIR=$W/pg/target PGRX_ALL_FEATURES=false PGRX_BUILD_PROFILE=dev PGRX_FEATURES="pg$v pg_test" PGRX_MANIFEST_PATH=$W/pg/Cargo.toml PGRX_NO_DEFAULT_FEATURES=true PGRX_NO_SCHEMA=false
cd $W/pg
{ echo "# $(date '+%F %T') HEAD $(git rev-parse --short HEAD), tracked changes: $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')"; echo "# cargo test --features 'pg$v pg_test' --no-default-features -- $*"; } > "$log"
/usr/bin/lockf -k $LOCK cargo test --manifest-path $W/pg/Cargo.toml --features "pg$v pg_test" --no-default-features -- "$@" >> "$log" 2>&1
echo "rc=$?" >> "$log"
