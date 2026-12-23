#!/bin/sh
# fixes-fr6 (fr5-tools/ab-stop.sh): the engine highlight's per-token stop, HEAD ($1) against BASE
# ($2): the dense highlight and a dense highlight that marks nothing, 6 rounds; RUN ($3) labels the
# run (logs ab-fr6-stop-<base>-<run>-*)
. "$(dirname "$0")/fr6-env.sh"
export AB_DIR=$D/ab-analysis
export AB_CASES='highlight|standard|a OR q|dense
highlight|standard|zz|dense'
pause
"$W/bench/analysis_ab/ab.sh" fr6-stop-${2:?base}-${3:?run} 6 base=$2 head=${1:?head}
echo "stop $2 $3 rc=$?"
