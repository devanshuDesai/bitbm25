#!/bin/sh
# fr6-m5bis.sh LABEL BASE HEAD: fixes-fr6 phase 2, a bisect step for mixed case 2 on M5's protocol
# (m5-paired.sh, workload mixed2: full, plan_only, exec_only): K=3 builds a side at one path, 2 server
# starts a build, 3 paired blocks a start, seed 60612, port 29766. The shared build lock is held around
# the whole run here (m5-paired.sh's own re-exec runs "$0", which needs an executable bit the committed
# file does not have). Log: logs/m5-LABEL-<time>.log.
T=$(cd "$(dirname "$0")" && pwd)
L=${1:?label}; B=${2:?base}; H=${3:?head}
SH=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
while [ "$(/bin/df -g / | awk 'NR == 2 { print $4 }')" -lt 8 ]; do sleep 60; done
M5_HEAD=$H M5_BASE=$B M5_K=${FR6_K:-3} M5_EPOCHS=2 M5_BLOCKS=3 M5_SEED=60612 M5_PORT=29766 M5_LIMIT=0.10 M5_CONF=0.95 \
M5_WORKLOADS=mixed2 M5_DIR=/Volumes/ExternalData/exp/bitbm25-fr6-bench M5_BUILD_LOCK=$SH \
	/usr/bin/lockf -k $SH env M5_LOCK_HELD=1 sh $T/m5-paired.sh $L
