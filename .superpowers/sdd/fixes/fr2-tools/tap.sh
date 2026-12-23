#!/bin/sh
# tap.sh <log> <t/file.pl>...: the extension installed with injection points into pgrx-wp 18, then those TAP files
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr2-tools/env.sh
log=$(cd "$(dirname "$1")" && pwd)/$(basename "$1"); shift
pc=$PGRX_HOME/18.7/pgrx-install/bin/pg_config
cd $W/pg
{ echo "# $(date '+%F %T') HEAD $(git rev-parse --short HEAD), tracked changes: $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')"; echo "# TAP $*"; } > "$log"
/usr/bin/lockf -k $LOCK cargo pgrx install --features "pg18 injection_points" --no-default-features --pg-config "$pc" >> "$log" 2>&1 || { echo "rc=install-failed" >> "$log"; exit 1; }
/usr/bin/lockf -k $LOCK make installcheck PG_CONFIG="$pc" ISOLATION= PROVE_TESTS="$*" PGHOST=localhost PROVE_FLAGS= >> "$log" 2>&1
echo "rc=$?" >> "$log"
