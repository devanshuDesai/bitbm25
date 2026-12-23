#!/bin/sh
# fixes-fr6 (fr5-tools/run-clean.sh): each STAGE named (pg:BASE, mixed:BASE, ana:BASE, rel:BASE,
# stop:BASE, held:BASE, layout:BASE) of HEAD ($1) runs with the build lock held around the whole
# A/B, build and measurement, so no build of any agent runs while it measures; RUN ($2) labels the
# logs (ab-fr6-<kind>-<base>-<run>-*). fr6-loadlog.sh records the machine beside it, and
# fr6-overlap.py checks each log's measuring window against that record. Each stage waits for 8 GB
# free on / first.
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
H=${1:?head}; R=${2:?run label}; shift 2
for s in "$@"; do
	pause
	room
	b=${s#*:}
	case $s in
	pg:*) cmd="sh $T/fr6-ab-pg.sh $H $R $P $b" ;;
	mixed:*) cmd="sh $T/fr6-ab-mixed.sh $H $R $P $b" ;;
	ana:*) cmd="sh $T/fr6-ab-ana.sh $H $R $b" ;;
	rel:*) cmd="sh $T/fr6-ab-rel.sh $H $b fr6-rel-$b-$R" ;;
	stop:*) cmd="sh $T/fr6-ab-stop.sh $H $b $R" ;;
	held:*) cmd="sh $T/fr6-ab-held.sh $H $b $R" ;;
	layout:*) cmd="sh $T/fr6-ab-layout.sh $b-$R:$b:$H" ;;
	*) echo "unknown stage $s"; continue ;;
	esac
	echo "stage $s: waiting for the build lock $(date '+%T')"
	/usr/bin/lockf -k $FR6_BUILD_LOCK env FR6_LOCK_HELD=1 sh -c "$cmd"
	echo "stage $s rc=$? $(date '+%T')"
done
echo "clean done $(date)"
