#!/bin/sh
# fr6h-m5.sh LABEL K EPOCHS SEED [WORKLOADS]: fixes-fr6 phase 2h, M5's protocol (m5-paired.sh: a fresh
# build path a pair) for the code head (FR6H_HEAD, default 4019f6f) against 98eb1cb: K build pairs,
# EPOCHS server starts a build, 3 paired blocks a start, the schedule's SEED, ports 29766 and 29767,
# WORKLOADS default "c17 mixed2". The run directory is in the exp folder bitbm25-fr6h-bench (FR6_D).
# The shared build lock is held around the whole run here, builds and measurement (as fr6-m5bis.sh:
# m5-paired.sh's own re-exec needs an executable bit the committed file lacks). Each build waits for
# 8 GB free on / (m5-paired.sh). Log: logs/m5-fr6-p2h-LABEL-<time>.log.
T=$(cd "$(dirname "$0")" && pwd)
SH=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
while [ "$(/bin/df -g / | awk 'NR == 2 { print $4 }')" -lt 8 ]; do sleep 60; done
M5_HEAD=${FR6H_HEAD:-4019f6f} M5_BASE=98eb1cb M5_K=${2:?K} M5_EPOCHS=${3:?epochs} M5_BLOCKS=3 M5_SEED=${4:?seed} \
M5_PORT=29766 M5_LIMIT=0.10 M5_CONF=0.95 M5_WORKLOADS="${5:-c17 mixed2}" \
M5_DIR=${FR6_D:-/Volumes/ExternalData/exp/bitbm25-fr6h-bench} M5_BUILD_LOCK=$SH \
	/usr/bin/lockf -k $SH env M5_LOCK_HELD=1 sh $T/m5-paired.sh fr6-p2h-${1:?label}
