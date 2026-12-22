#!/bin/sh
# fr6i-r2b.sh WAITPID HEAD: fixes-fr6 phase 2i, r2 again (r2b: fr6-plan-cells.txt, K=8, epochs 8,
# seed 61226, HEAD against 98eb1cb) once WAITPID (chain2, then its close3) has exited and the
# machine's 5-minute load average is under 4. r2's measurement phase ran at a load average near 15
# (another session's iOS Simulator) and its windows' tails were 5 to 20 times r1's; r2b decides by the
# same pre-registered estimator. The heartbeat (logs/fr6-p2i-heartbeat.log) records the load during
# it. Log: logs/fr6-p2i-r2b.log.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=$X/logs
LOG=$L/fr6-p2i-r2b.log
say() { echo "$(date '+%F %T') $*" >>$LOG; }
while kill -0 "$1" 2>/dev/null; do sleep 30; done
say "process $1 has exited"
while [ "$(sysctl -n vm.loadavg | awk '{ print ($3 < 4) }')" != 1 ]; do
	say "waiting for a 5-minute load average under 4: $(sysctl -n vm.loadavg)"
	sleep 120
done
say "start at load $(sysctl -n vm.loadavg)"
sh $T/fr6i-plan.sh r2b 8 8 61226 "$2" >$L/fr6-p2i-ab2b-driver.log 2>&1
say "planner-only A/B r2b rc=$? ($(tail -1 $L/fr6-p2i-ab2b-driver.log)): $(grep 'M5 VERDICT' $L/fr6-p2i-ab2b-driver.log | cut -c1-200)"
