#!/bin/sh
# fixes-fr7: run one heavy step: wait for 8 GB free on / and a 1-minute load average under 8
# (checked once a minute; the controller's rule of 12-22 for correctness steps: the 5-minute one
# stays high for ten minutes after a spike), then run the command under the shared build lock in
# the worktree (the load checked before the lock, no sleep while holding it),
# its output in logs/fr7-<name>.log with a header (head, tracked changes, time, command).
# usage: sh fr7-run.sh <name> <command...>
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
name=$1; shift
log=$X/logs/fr7-$name.log
room
while :; do
	l=$(sysctl -n vm.loadavg | awk '{print $2}')
	awk -v l="$l" 'BEGIN { exit !(l < 8) }' && break
	sleep 60
done
cd $W
{
	echo "# $(git rev-parse --short HEAD) $(git status --porcelain --untracked-files=no | wc -l | tr -d ' ') tracked changes; $(date '+%F %T'); load1 $l; $*"
} > "$log"
/usr/bin/lockf -k "$FR6_BUILD_LOCK" sh -c 'echo "# lock taken $(date +%T)"; "$@"; rc=$?; echo "# rc=$rc $(date +%T)"; exit $rc' sh "$@" >> "$log" 2>&1
