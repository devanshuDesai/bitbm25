#!/bin/sh
# fr6g-recheck.sh NAME DIR COMMAND...: fixes-fr6 phase 2g, one check of fr6g-checks.sh run again
# (logs/fr6-p2g-NAME.log), the same way: header, build lock, rc=
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
log=$X/logs/fr6-p2g-$1.log; dir=$2; shift 2
echo "# $(git -C $W rev-parse --short HEAD) $(git -C $W status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T'); $*" > $log
/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $dir && $* >>$log 2>&1; echo rc=\$? >>$log"
echo "$(basename $log): $(tail -1 $log)"
