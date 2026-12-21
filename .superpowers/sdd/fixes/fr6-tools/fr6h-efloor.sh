#!/bin/sh
# fr6h-efloor.sh LABEL ROUNDS CASEFILE COMMIT...: fixes-fr6 phase 2h, a same-path engine floor
# (fr6-bisect.sh with FR6_AA=1: each COMMIT's bench binary built at one path, and a byte-identical
# copy of each run beside it as the A/A) in the exp folder bitbm25-fr6h-bench, on CASEFILE's analysis
# case lines; log logs/fr6-p2h-bisect-LABEL-*.log; fr6-efloor.py LOG BASE HEAD reads it. Set
# FR6_BIN_FEATURES (TOML strings, e.g. '"icu", "jieba"') for the tokenizer stages' cases (rel, cjkeng).
T=$(cd "$(dirname "$0")" && pwd)
export FR6_D=${FR6_D:-/Volumes/ExternalData/exp/bitbm25-fr6h-bench} FR6_TAG=p2h FR6_AA=1
export AB_DIR=$FR6_D/ab-analysis FR6_BISECT_CASES=${3:?case file}
L=${1:?label}; N=${2:?rounds}; shift 3
exec sh $T/fr6-bisect.sh "$L" "$N" "$@"
