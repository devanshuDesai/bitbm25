#!/bin/sh
# fr6i-recheck.sh: fixes-fr6 phase 2i, after 161484e (the counter's cfg): warnings.sh (engine and pg
# feature sets) and the one planner test again, each under the shared build lock.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=$X/logs
cd $W
echo "# $(git rev-parse --short HEAD) $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T')" >$L/fr6-p2i-recheck-warnings.log
/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "env OUTDIR=$L/warnings-fr6-p2i-recheck sh $X/warnings.sh >>$L/fr6-p2i-recheck-warnings.log 2>&1; echo rc=\$? >>$L/fr6-p2i-recheck-warnings.log"
echo "# $(git rev-parse --short HEAD) $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T')" >$L/fr6-p2i-green2.log
/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c "cd $W/pg && env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 planning_again_reads_no_recovery_state >>$L/fr6-p2i-green2.log 2>&1; echo rc=\$? >>$L/fr6-p2i-green2.log"
