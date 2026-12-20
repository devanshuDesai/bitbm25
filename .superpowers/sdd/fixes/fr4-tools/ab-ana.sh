#!/bin/sh
# fixes-fr4 analysis and engine-highlight A/B, 6 rounds: the default cases and a highlight of dense
# that marks nothing (the cheapest tokens a highlight places: the stop's largest share), HEAD ($1)
# against each BASE named after it; RUN ($2) labels the run.
. "$(dirname "$0")/env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
shift 2
export AB_DIR=$D/ab-analysis
CASES=$(sed -n '/^CASES=\${AB_CASES:-"/,/"}$/p' "$W/bench/analysis_ab/ab.sh" | sed -e 's/^CASES=\${AB_CASES:-"//' -e 's/"}$//' -e 's/\\"/"/g')
export AB_CASES="$CASES
highlight|standard|zz|dense"
for base in "$@"; do
	pause
	"$W/bench/analysis_ab/ab.sh" fr4-analysis-$base-$RUN 6 base=$base head=$HEAD
	echo "analysis $base $RUN rc=$?"
done
