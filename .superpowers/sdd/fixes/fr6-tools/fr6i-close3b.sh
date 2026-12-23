#!/bin/sh
# fr6i-close3b.sh: fixes-fr6 phase 2i, close3 again from the start after the 12-22 02:51 reboot
# killed it (logs/fr6-close3-*: invalid): the Postgres part (check18, check17) and the warnings on
# the committed head, each step waiting for a 5-minute load average under 8 (FR6_LOAD_GATE) before
# it starts. Logs: logs/fr6-close3b-*; driver: logs/fr6-close3b-driver.log. r2b (fr6i-r2b.sh) waits
# for this script's pid.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=$X/logs
FR6_LOAD_GATE=8 FR6_CLOSE_TAG=3b PART=pg sh $T/fr6-close.sh >$L/fr6-close3b-driver.log 2>&1
FR6_LOAD_GATE=8 FR6_CLOSE_TAG=3b PART=engine FR6_CLOSE_SKIP="engine-test merge-memory pkg-memory pkg-lib" sh $T/fr6-close.sh >>$L/fr6-close3b-driver.log 2>&1
echo "done $(date '+%F %T')" >>$L/fr6-close3b-driver.log
