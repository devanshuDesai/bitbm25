#!/bin/sh
# ent.sh <log> <cargo test args>...: the engine's cargo test at the repository root
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr2-tools/env.sh
log=$(cd "$(dirname "$1")" && pwd)/$(basename "$1"); shift
cd $W
{ echo "# $(date '+%F %T') HEAD $(git rev-parse --short HEAD), tracked changes: $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')"; echo "# cargo test $*"; } > "$log"
/usr/bin/lockf -k $LOCK cargo test "$@" >> "$log" 2>&1
echo "rc=$?" >> "$log"
