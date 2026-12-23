#!/bin/sh
# chk.sh <log>: cargo check of the engine (lib and tests) and of pg (pg18 with pg_test, its tests),
# under one hold of the build lock
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr2-tools/env.sh
log=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
cd $W
{ echo "# $(date '+%F %T') HEAD $(git rev-parse --short HEAD), tracked changes: $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')"; echo "# cargo check --lib --tests; pg: cargo check --features 'pg18 pg_test' --no-default-features --tests"; } > "$log"
/usr/bin/lockf -k $LOCK sh -c "cargo check --offline --lib --tests && cd pg && cargo check --offline --features 'pg18 pg_test' --no-default-features --tests" >> "$log" 2>&1
echo "rc=$?" >> "$log"
