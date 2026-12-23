#!/bin/sh
# fixes-fr7: every 5 s, the time, the load and every process of t/053's cluster ("parts": its client
# backends and background processes, with CPU time and state) into OUT/procs.log; a client backend
# seen in SELECT for 30 s and again for 90 s gets a 3 s stack sample (OUT/sample-PID-30.txt, -90).
# Read-only. Runs until killed. usage: sh fr7-053-mon.sh OUT
out=${1:?out}
mkdir -p "$out"
while :; do
	now=$(date +%s)
	{ echo "$(date '+%T') $(sysctl -n vm.loadavg)"; ps -axo pid=,time=,state=,command= | grep 'postgres: parts' | grep -v grep | grep -v 'io worker\|logical replication'; } >> "$out/procs.log"
	ps -axo pid=,command= | grep 'postgres: parts:.* SELECT' | grep -v grep | while read -r pid rest; do
		f=$out/.seen-$pid
		[ -f "$f" ] || echo "$now" > "$f"
		run=$(( now - $(cat "$f") ))
		for at in 30 90; do
			if [ $run -ge $at ] && [ ! -e "$out/sample-$pid-$at.txt" ]; then
				sample "$pid" 3 -file "$out/sample-$pid-$at.txt" >/dev/null 2>&1
			fi
		done
	done
	sleep 5
done
