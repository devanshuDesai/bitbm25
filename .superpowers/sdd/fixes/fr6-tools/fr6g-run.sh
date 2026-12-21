#!/bin/sh
# fr6g-run.sh LABEL ROUNDS COMMIT...: fixes-fr6 phase 2g, a same-path floor run (fr6-bisect.sh with
# FR6_AA=1) in the exp folder bitbm25-fr6g-bench, logs logs/fr6-p2g-bisect-LABEL-*.log; cases
# fr6g-cases.txt unless FR6_BISECT_CASES names others. COMMIT may be a stash commit (a variant).
T=$(cd "$(dirname "$0")" && pwd)
export FR6_D=/Volumes/ExternalData/exp/bitbm25-fr6g-bench FR6_TAG=p2g FR6_AA=1
export AB_DIR=$FR6_D/ab-analysis
export FR6_BISECT_CASES=${FR6_BISECT_CASES:-$T/fr6g-cases.txt}
exec sh $T/fr6-bisect.sh "$@"
