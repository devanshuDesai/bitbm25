#!/bin/sh
# fixes-fr2: CHECK18 again on the committed head once checks.sh ($1, its pid) is done, into
# logs/final-fr2-check18-rerun.log (the first run's isolation spec facet_stale failed)
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr2-tools/env.sh
L=$W/.superpowers/sdd/fixes/logs
while kill -0 "$1" 2>/dev/null; do sleep 20; done
cd $W/pg
echo "# $(date '+%F %T') head=$(git rev-parse --short HEAD) tracked changes: $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ')" >$L/final-fr2-check18-rerun.log
/usr/bin/lockf -k $LOCK sh -c "BITBM25_PREV_INSTALL=/Volumes/ExternalData/exp/gate-wp/pgrx-prev PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp PGPORT=29718 ./check.sh 18 >>$L/final-fr2-check18-rerun.log 2>&1; echo rc=\$? >>$L/final-fr2-check18-rerun.log"
