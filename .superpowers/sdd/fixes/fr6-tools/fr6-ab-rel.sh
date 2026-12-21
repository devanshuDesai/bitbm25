#!/bin/sh
# fixes-fr6 (fr5-tools/ab-rel.sh): the engine A/B with tokenizer features, HEAD ($1) against BASE
# ($2), 6 rounds, LABEL ($3, the log is ab-LABEL-*). Features: FR6_FEATURES, default the release
# package's (packaging/build.sh: icu jieba chinese-convert lindera-ja lindera-ko). Cases: the
# analysis A/B's default cases and dense `zz`, or FR6_CASES (a file of case lines). The harness is
# bench/analysis_ab/ab.sh with one line changed, the bench crate's dependency, made into the exp
# folder at each run. Lindera's dictionaries come from the machine's build cache (no download).
. "$(dirname "$0")/fr6-env.sh"
export AB_DIR=$D/ab-analysis
F=${FR6_FEATURES:-icu jieba chinese-convert lindera-ja lindera-ko}
list=$(printf '%s' "$F" | awk '{ for (i = 1; i <= NF; i++) printf "%s\"%s\"", (i > 1 ? ", " : ""), $i }')
H=$D/ab-rel-$$; mkdir -p $H
sed -e 's#^HERE=.*#HERE='"$W"'/bench/analysis_ab#' \
    -e 's#bitbm25 = { path = "../$name", default-features = false }#bitbm25 = { path = "../$name", default-features = false, features = ['"$list"'] }#' \
    $W/bench/analysis_ab/ab.sh > $H/ab.sh
diff $W/bench/analysis_ab/ab.sh $H/ab.sh
[ $(diff $W/bench/analysis_ab/ab.sh $H/ab.sh | grep -c '^>') -eq 2 ] || { echo "fr6-ab-rel: the harness did not take both changes" >&2; exit 1; }
if [ -n "${FR6_CASES:-}" ]; then
	AB_CASES=$(grep -v '^#' "$FR6_CASES")
else
	CASES=$(sed -n '/^CASES=\${AB_CASES:-"/,/"}$/p' "$W/bench/analysis_ab/ab.sh" | sed -e 's/^CASES=\${AB_CASES:-"//' -e 's/"}$//' -e 's/\\"/"/g')
	AB_CASES="$CASES
highlight|standard|zz|dense"
fi
export AB_CASES
pause
sh $H/ab.sh "${3:?label}" 6 base=${2:?base} head=${1:?head}
rc=$?
/bin/rm -rf $H
echo "rel $3 rc=$rc"
