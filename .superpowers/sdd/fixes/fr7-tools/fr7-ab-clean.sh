#!/bin/sh
# fixes-fr7 A/Bs against a base: round 6's queue (fr6-tools/fr6-run-queue.sh), its drivers unchanged,
# with fr7's own port (29776/29777: r2b's paired runs may take round 6's 29766) and bench folder
# (bitbm25-fr7-bench, FR6_D), and stricter gates: the controller's r2b (fr6i-r2b.sh, M5), which
# waits for the same quiet window, goes first; each stage starts only when the 5-minute load
# average is under 4 (checked once a minute) and 8 GB are free on /, and holds the build lock
# around its whole A/B, builds and measurement, so no build of any agent runs while it measures.
#   HEAD RUN STAGE...: logs ab-fr6-<kind>-<base>-fr7<RUN>-* (the drivers' labels)
#   pg:BASE (fr3 highlight workloads) i12:BASE (I1's arrays, I2's pending rows) cjkpg:BASE (CJK
#   in Postgres, the packaged features) cjkeng:BASE (round 6's CJK engine cases) eng:BASE (fr7's
#   engine cases, fr7-ab-engine-cases.txt: OpenCC, Jieba both modes, ngram, dense) ana:BASE
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr6-tools
export FR6_D=/Volumes/ExternalData/exp/bitbm25-fr7-bench
. $T/fr6-env.sh
export FR7_PORT=29776
F7=$X/fr7-tools
H=${1:?head}; R=fr7${2:?run label}; shift 2
quiet() { sysctl -n vm.loadavg | awk '{ print ($3 < 4) }'; }
while pgrep -f fr6i-r2b.sh > /dev/null; do sleep 60; done
for s in "$@"; do
	pause
	room
	until [ "$(quiet)" = 1 ]; do sleep 60; done
	b=${s#*:}
	case $s in
	pg:*) cmd="sh $T/fr6-ab-pg.sh $H $R $FR7_PORT $b" ;;
	i12:*) cmd="env FR6_SETUP=$X/fr6-ab-i12-setup.sql FR6_CASES=$X/fr6-ab-i12-cases.txt FR6_KIND=i12 sh $T/fr6-ab-pg.sh $H $R $FR7_PORT $b" ;;
	cjkpg:*) cmd="env FR6_SETUP=$X/fr6-ab-cjk-setup.sql FR6_CASES=$X/fr6-ab-cjk-cases.txt sh $F7/fr7-ab-pgrel.sh $H $b fr6-cjkpg-$b-$R" ;;
	cjkeng:*) cmd="env FR6_FEATURES='$FEATURES' FR6_CASES=$X/fr6-ab-cjk-engine-cases.txt sh $T/fr6-ab-rel.sh $H $b fr6-cjkeng-$b-$R" ;;
	eng:*) cmd="env FR6_FEATURES='$FEATURES' FR6_CASES=$F7/fr7-ab-engine-cases.txt sh $T/fr6-ab-rel.sh $H $b fr6-fr7eng-$b-$R" ;;
	ana:*) cmd="sh $T/fr6-ab-ana.sh $H $R $b" ;;
	*) echo "unknown stage $s"; continue ;;
	esac
	echo "stage $s: load $(sysctl -n vm.loadavg), waiting for the build lock $(date '+%T')"
	/usr/bin/lockf -k $FR6_BUILD_LOCK env FR6_LOCK_HELD=1 sh -c "$cmd"
	echo "stage $s rc=$? load $(sysctl -n vm.loadavg) $(date '+%T')"
done
echo "clean done $(date)"
