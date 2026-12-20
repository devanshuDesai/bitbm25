#!/bin/sh
# fixes-fr5 item 4, the clean reruns: each STAGE named (pg:BASE, mixed:BASE, ana:BASE, rel) of HEAD
# ($1) runs with the build lock held around the whole A/B, build and measurement, so no build of
# any agent runs while it measures; RUN ($2) labels the logs. loadlog.sh records the machine
# beside it, and overlap.py checks each log's measuring window against that record.
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
H=${1:?head}; R=${2:?run label}; shift 2
for s in "$@"; do
	pause
	b=${s#*:}
	case $s in
	pg:*) cmd="sh $T/ab-pg.sh $H $R 29891 $b" ;;
	mixed:*) cmd="sh $T/ab-mixed.sh $H $R 29891 $b" ;;
	ana:*) cmd="sh $T/ab-ana.sh $H $R $b" ;;
	rel) cmd="sh $T/ab-rel.sh $H 98eb1cb fr5-rel-98eb1cb-$R" ;;
	*) echo "unknown stage $s"; continue ;;
	esac
	echo "stage $s: waiting for the build lock $(date '+%T')"
	/usr/bin/lockf -k $FR5_BUILD_LOCK env FR5_LOCK_HELD=1 sh -c "$cmd"
	echo "stage $s rc=$? $(date '+%T')"
done
echo "clean done $(date)"
