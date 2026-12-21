#!/bin/sh
# fr6g-build.sh LABEL COMMIT...: fixes-fr6 phase 2g, each COMMIT's bench binary built at the one path
# of bitbm25-fr6g-bench (fr6-benchbin.sh) with the build lock held; then fr6g-run.sh with
# FR6_NOBUILD=1 measures any of the binaries built so far. Log: logs/fr6-p2g-build-LABEL-<time>.log
T=$(cd "$(dirname "$0")" && pwd)
export FR6_D=/Volumes/ExternalData/exp/bitbm25-fr6g-bench
. $T/fr6-env.sh
OUT=$X/logs/fr6-p2g-build-${1:?label}-$(date +%Y%m%d-%H%M%S).log; shift
room
/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c 'sh "$@"' sh $T/fr6-benchbin.sh "$@" > $OUT 2>&1
echo "build rc=$? $OUT"
