#!/bin/sh
# fr6i-r2b.sh WAITPID HEAD: fixes-fr6 phase 2i, r2 again (r2b: fr6-plan-cells.txt, K=8, epochs 8,
# seed 61226, HEAD against 98eb1cb), by the coordinator's ruling of 12-22: once WAITPID (chain2 and
# its close3) has exited, start only while the 5-minute load average is under 4 and no build-lock job
# runs (lockf -t 0 gets the lock); measuring waits again for that load, the lock held, up to 20
# minutes (m5-paired.sh M5_QUIET_LOAD), and a run refused there is retried from the start gate. No
# start more than 4 hours after WAITPID exits: then it stops with the load history and the busiest
# processes, by name. r2's measurement phase ran at a load average near 15 and its windows' tails
# were 5 to 20 times r1's; r2b decides by the same pre-registered estimator. The heartbeat
# (logs/fr6-p2i-heartbeat.log) records the load throughout. Log: logs/fr6-p2i-r2b.log.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=$X/logs
LOG=$L/fr6-p2i-r2b.log
say() { echo "$(date '+%F %T') $*" >>$LOG; }
busiest() { ps -A -o %cpu=,comm= -r | head -6 | awk '{ n = $2; sub(/.*\//, "", n); printf "%s %s%%; ", n, $1 }'; }
quiet() { sysctl -n vm.loadavg | awk '{ print ($3 < 4) }'; }
while kill -0 "$1" 2>/dev/null; do sleep 30; done
END=$(date +%s)
DEADLINE=$((END + 4 * 3600))
say "process $1 has exited; no start after $(date -r $DEADLINE '+%F %T')"
n=0
while :; do
	if [ "$(date +%s)" -gt "$DEADLINE" ]; then
		say "STOPPED: no quiet start within 4 hours of close3's end; load $(sysctl -n vm.loadavg); busiest: $(busiest)"
		exit 3
	fi
	if [ "$(quiet)" = 1 ] && /usr/bin/lockf -k -s -t 0 $FR6_BUILD_LOCK true; then
		n=$((n + 1))
		say "start $n at load $(sysctl -n vm.loadavg)"
		M5_QUIET_LOAD=4 M5_QUIET_WAIT=1200 sh $T/fr6i-plan.sh r2b 8 8 61226 "$2" >$L/fr6-p2i-ab2b-driver.log 2>&1
		rc=$?
		f=$(tail -1 $L/fr6-p2i-ab2b-driver.log | sed 's/^diagnostics kept in //')
		if [ "$rc" = 2 ] && grep -q '^# refused: quiet gate' "$f" 2>/dev/null; then
			say "start $n refused at the quiet gate ($f): $(grep '^# refused' "$f" | cut -c1-300)"
			continue
		fi
		say "planner-only A/B r2b rc=$rc ($f): $(grep 'M5 VERDICT' $L/fr6-p2i-ab2b-driver.log | cut -c1-200)"
		exit 0
	fi
	[ $(( ($(date +%s) - END) / 120 % 5 )) = 0 ] && say "waiting: load $(sysctl -n vm.loadavg); busiest: $(busiest)"
	sleep 120
done
