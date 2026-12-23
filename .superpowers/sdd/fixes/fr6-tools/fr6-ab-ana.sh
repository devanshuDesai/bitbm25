#!/bin/sh
# fixes-fr6 analysis and engine-highlight A/B (fr5-tools/ab-ana.sh), 6 rounds: the harness's
# default cases and a highlight of dense that marks nothing, HEAD ($1) against each BASE named after
# it; RUN ($2) labels the run. FR6_CASES (a file of case lines) replaces the cases, FR6_KIND the
# label's kind (the new cases of step 2: their corpora are fr6-corpora.py's, in $D/ab-analysis).
. "$(dirname "$0")/fr6-env.sh"
HEAD=${1:?head commit}
RUN=${2:?run label}
shift 2
export AB_DIR=$D/ab-analysis
if [ -n "${FR6_CASES:-}" ]; then
	AB_CASES=$(grep -v '^#' "$FR6_CASES")
else
	CASES=$(sed -n '/^CASES=\${AB_CASES:-"/,/"}$/p' "$W/bench/analysis_ab/ab.sh" | sed -e 's/^CASES=\${AB_CASES:-"//' -e 's/"}$//' -e 's/\\"/"/g')
	AB_CASES="$CASES
highlight|standard|zz|dense"
fi
export AB_CASES
for base in "$@"; do
	pause
	"$W/bench/analysis_ab/ab.sh" fr6-${FR6_KIND:-analysis}-$base-$RUN 6 base=$base head=$HEAD
	echo "${FR6_KIND:-analysis} $base $RUN rc=$?"
done
