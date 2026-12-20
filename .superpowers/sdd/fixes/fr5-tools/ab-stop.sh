#!/bin/sh
# fixes-fr5 I2: the engine highlight's per-token stop, HEAD ($1) against BASE ($2): the dense
# highlight and a dense highlight that marks nothing (the cheapest tokens a highlight places),
# 6 rounds; LABEL ($3)
. "$(dirname "$0")/env.sh"
export AB_DIR=$D/ab-analysis
export AB_CASES='highlight|standard|a OR q|dense
highlight|standard|zz|dense'
pause
"$W/bench/analysis_ab/ab.sh" "${3:?label}" 6 base=${2:?base} head=${1:?head}
echo "stop $3 rc=$?"
