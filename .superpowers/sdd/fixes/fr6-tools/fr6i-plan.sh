#!/bin/sh
# fr6i-plan.sh LABEL K EPOCHS SEED HEAD: fixes-fr6 phase 2i, the planner-only A/B (m5-paired.sh, a
# fresh build path a pair, cells ${FR6I_CELLS:-fr6-plan-cells.txt}, workload c17) of HEAD against 98eb1cb: K build
# pairs, EPOCHS server starts a build, 3 paired blocks a start, the schedule's SEED, ports 29766
# and 29767. The shared build lock is held around the whole run, builds and measurement. Run
# directory in the exp folder bitbm25-fr6i-bench. Log: logs/m5-fr6-p2i-LABEL-<time>.log.
T=$(cd "$(dirname "$0")" && pwd)
SH=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
while [ "$(/bin/df -g / | awk 'NR == 2 { print $4 }')" -lt 8 ]; do sleep 60; done
M5_HEAD=${5:?head} M5_BASE=98eb1cb M5_K=${2:?K} M5_EPOCHS=${3:?epochs} M5_BLOCKS=3 M5_SEED=${4:?seed} \
M5_PORT=29766 M5_LIMIT=0.10 M5_CONF=0.95 M5_WORKLOADS=c17 M5_CELLS=$T/${FR6I_CELLS:-fr6-plan-cells.txt} \
M5_DIR=/Volumes/ExternalData/exp/bitbm25-fr6i-bench M5_BUILD_LOCK=$SH \
	/usr/bin/lockf -k $SH env M5_LOCK_HELD=1 sh $T/m5-paired.sh fr6-p2i-${1:?label}
