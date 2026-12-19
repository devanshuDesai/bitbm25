#!/bin/sh
# fixes-fr2: the A/B runs ab-pg.sh and ab-eng.sh had left on HEAD ($1) when their chains were
# stopped (the runs they finished stand): KIND pg or eng
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
KIND=${2:?pg or eng}
X=$W/../bitbm25-fixes/.superpowers/sdd/fixes
export BUILD_LOCK=$LOCK AB_LOGS=$X/logs
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
pg() { # label setup cases base
	pause
	AB_DIR=$W/target/ab-pg AB_PORT=29951 AB_SETUP=$X/fr2-ab-$2-setup.sql AB_CASES=$X/fr2-ab-$2-cases.txt "$W/bench/pg_ab/ab.sh" "$1" 6 base=$3 head=$HEAD
	echo "$1 rc=$?"
}
eng() { # label kind base
	pause
	AB_DIR=$W/target/ab-$2 "$W/bench/${2}_ab/ab.sh" "$1" 6 base=$3 head=$HEAD
	echo "$1 rc=$?"
}
case $KIND in
pg)
	pg fr2-highlight-36812b9-2 highlight 36812b9
	pg fr2-highlight-98eb1cb-2 highlight 98eb1cb
	pg fr2-mixed-98eb1cb-2 mixed 98eb1cb
	;;
eng)
	eng fr2-engine-98eb1cb-1 engine 98eb1cb
	eng fr2-analysis-36812b9-2 analysis 36812b9
	eng fr2-engine-36812b9-2 engine 36812b9
	eng fr2-analysis-98eb1cb-2 analysis 98eb1cb
	eng fr2-engine-98eb1cb-2 engine 98eb1cb
	;;
esac
