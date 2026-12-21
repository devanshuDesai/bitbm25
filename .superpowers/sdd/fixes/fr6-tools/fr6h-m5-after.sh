#!/bin/sh
# fr6h-m5-after.sh PID: fixes-fr6 phase 2h, the rest of M5 under the coordinator's ruling (it replaces
# the three-run design of e6ebb6e; fr6h-m5-decide.py holds the rules): waits for PID (the running r1b:
# fr6h-m5.sh r1b 8 8 61221, started 15:53 by fr6h-m5chain.sh, whose r2 and r3 were disabled by stopping
# that chain), applies the ruling to r1b; only under (c) runs r2 (seed 61222) and r3 (61223), K=8,
# epochs 8, and applies it to the three runs pooled. Then the reruns of the highlight and held stages
# (label final2), as planned. Prints its record to standard output (logs/fr6-p2h-m5-r1b-driver.log).
cd /Volumes/ExternalData/exp/bitbm25-fixes || exit 1
T=.superpowers/sdd/fixes/fr6-tools
L=.superpowers/sdd/fixes/logs
export FR6_D=/Volumes/ExternalData/exp/bitbm25-fr6h-bench
echo "# ruling (coordinator, via fr6, received 15:55 while r1b built, before it measured): run in sequence and"
echo "# stop at the first conclusive answer; r1b decides case 17 alone when conclusive either way. Precedence"
echo "# (b), (a), (c): (b) regression, interval excludes 0 with the head slower: stop, report at once;"
echo "# (a) artifact, interval includes 0 and spread (max - min of the 8 D_k) >= 0.96%: stop; (c) inconclusive,"
echo "# interval includes 0, spread < 0.96% and upper end >= +0.5%: only then r2 and r3, decided pooled by the"
echo "# same rules; interval includes 0, spread < 0.96%, upper end < +0.5%: no slowdown of 0.5% or more, stop."
echo "# Beside the verdict: sd, the pre-registered +0.1% decision, mixed case 2's D and interval (same run)."
echo "waiting for r1b (pid ${1:?pid}) $(date '+%T')"
while kill -0 "$1" 2>/dev/null; do sleep 20; done
r1b=$(/bin/ls -t $L/m5-fr6-p2h-r1b-*.log | head -1)
echo "r1b ended $(date '+%T'): $r1b"
python3 $T/fr6h-m5-decide.py "$r1b"
rc=$?
echo "ruling on r1b rc=$rc"
if [ $rc -eq 10 ]; then
	for r in "r2 61222" "r3 61223"; do
		set -- $r
		echo "M5 $1: K=8 epochs=8 seed $2 $(date '+%T')"
		sh $T/fr6h-m5.sh $1 8 8 $2
		echo "m5 $1 rc=$? $(date '+%T')"
	done
	python3 $T/fr6h-m5-decide.py "$r1b" "$(/bin/ls -t $L/m5-fr6-p2h-r2-*.log | head -1)" "$(/bin/ls -t $L/m5-fr6-p2h-r3-*.log | head -1)"
	echo "ruling on r1b, r2, r3 pooled rc=$?"
fi
echo "rerun of highlight (OVERLAPPED: a prove sample at the minute-rounded start) and held (UNRECORDED) $(date '+%T')"
sh $T/fr6-run-queue.sh 4019f6f final2 pg:98eb1cb held:98eb1cb
echo "after done $(date '+%T')"
