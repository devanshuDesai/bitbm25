#!/bin/sh
# count.sh LOG ROUNDS BIN...: disasm-count.sh under the machine's bench lock (fr2-tools/benchlock.sh),
# its lines to LOG (in logs/), then each case's median change against the first BIN
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
log=$AB_LOGS/${1:?log}; n=${2:?rounds}; shift 2
pause
echo "# disasm counts $(date), load $(uptime | sed 's/.*load/load/')" > $log
sh $X/fr2-tools/benchlock.sh sh $T/disasm-count.sh $n "$@" >> $log 2>&1
python3 $T/disasm-sum.py $log "$@"
