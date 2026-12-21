#!/bin/sh
# phase 2h after the Claude Code restart (ruling from fr6): r1b (r1 in full, seed 61221), r2, r3 as
# pre-registered in e6ebb6e, then the reruns of the two stages the overlap check could not clear
# Stopped (pid 49697) at 15:56 while r1b built, by the coordinator's ruling (fr6h-m5-decide.py): r2 and
# r3 run only under its (c), from fr6h-m5-after.sh, which also runs the reruns.
cd /Volumes/ExternalData/exp/bitbm25-fixes
T=.superpowers/sdd/fixes/fr6-tools
export FR6_D=/Volumes/ExternalData/exp/bitbm25-fr6h-bench
for r in "r1b 61221" "r2 61222" "r3 61223"; do
	set -- $r
	echo "M5 $1: K=8 epochs=8 seed $2, waiting for the build lock $(date '+%T')"
	sh $T/fr6h-m5.sh $1 8 8 $2
	echo "m5 $1 rc=$? $(date '+%T')"
done
echo "rerun of highlight (OVERLAPPED: a prove sample at the minute-rounded start) and held (UNRECORDED) $(date '+%T')"
sh $T/fr6-run-queue.sh 4019f6f final2 pg:98eb1cb held:98eb1cb
echo "chain done $(date '+%T')"
