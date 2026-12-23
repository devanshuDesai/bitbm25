#!/bin/sh
# fixes-fr6: fr6-run-clean.sh with this round's new stages. Each STAGE runs with the build lock
# held around the whole A/B, build and measurement (FR6_LOCK_HELD=1: the harnesses build without
# taking it again); RUN ($2) labels the logs; each stage waits for 8 GB free on / first.
#   HEAD|STAGE...  a stage's head is $1 unless the stage names one after `@` (ana:8e03ccc@df29bc6)
#   pg:BASE mixed:BASE ana:BASE rel:BASE stop:BASE held:BASE layout:BASE   as fr6-run-clean.sh
#   c1:BASE      (b) accented text, fr6-ab-c1-cases.txt, the analysis A/B (logs ab-fr6-c1-*)
#   cjkeng:BASE  (a, c) converted Chinese and long Lindera values in the engine,
#                fr6-ab-cjk-engine-cases.txt, the analysis A/B with $FEATURES (ab-fr6-cjkeng-*)
#   cjkpg:BASE   (a, c) the same in Postgres, fr6-ab-cjk-setup.sql and -cases.txt, the Postgres
#                A/B with $FEATURES (ab-fr6-cjkpg-*)
#   i12:BASE     (d) I1's NULLs and I2's pending rows, fr6-ab-i12-setup.sql and -cases.txt, the
#                Postgres A/B (ab-fr6-i12-*)
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
H0=${1:?head}; R=${2:?run label}; shift 2
for s in "$@"; do
	pause
	room
	H=$H0
	case $s in *@*) H=${s#*@}; s=${s%@*} ;; esac
	b=${s#*:}
	case $s in
	pg:*) cmd="sh $T/fr6-ab-pg.sh $H $R $P $b" ;;
	mixed:*) cmd="sh $T/fr6-ab-mixed.sh $H $R $P $b" ;;
	ana:*) cmd="sh $T/fr6-ab-ana.sh $H $R $b" ;;
	rel:*) cmd="sh $T/fr6-ab-rel.sh $H $b fr6-rel-$b-$R" ;;
	stop:*) cmd="sh $T/fr6-ab-stop.sh $H $b $R" ;;
	held:*) cmd="sh $T/fr6-ab-held.sh $H $b $R" ;;
	layout:*) cmd="sh $T/fr6-ab-layout.sh $b-$R:$b:$H" ;;
	c1:*) cmd="env FR6_CASES=$X/fr6-ab-c1-cases.txt FR6_KIND=c1 sh $T/fr6-ab-ana.sh $H $R $b" ;;
	cjkeng:*) cmd="env FR6_FEATURES='$FEATURES' FR6_CASES=$X/fr6-ab-cjk-engine-cases.txt sh $T/fr6-ab-rel.sh $H $b fr6-cjkeng-$b-$R" ;;
	cjkpg:*) cmd="env FR6_SETUP=$X/fr6-ab-cjk-setup.sql FR6_CASES=$X/fr6-ab-cjk-cases.txt sh $T/fr6-ab-pgrel.sh $H $b fr6-cjkpg-$b-$R" ;;
	i12:*) cmd="env FR6_SETUP=$X/fr6-ab-i12-setup.sql FR6_CASES=$X/fr6-ab-i12-cases.txt FR6_KIND=i12 sh $T/fr6-ab-pg.sh $H $R $P $b" ;;
	*) echo "unknown stage $s"; continue ;;
	esac
	echo "stage $s (head $H): waiting for the build lock $(date '+%T')"
	/usr/bin/lockf -k $FR6_BUILD_LOCK env FR6_LOCK_HELD=1 sh -c "$cmd"
	echo "stage $s (head $H) rc=$? $(date '+%T')"
done
echo "queue done $(date)"
