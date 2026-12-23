#!/bin/sh
# fixes-fr5 item 1: the engine highlight A/B with the release package's tokenizer features
# (packaging/build.sh: icu jieba chinese-convert lindera-ja lindera-ko), HEAD ($1) against BASE
# ($2), 6 rounds, LABEL ($3); the analysis A/B's default cases and dense `zz`. The harness is
# bench/analysis_ab/ab.sh with one line changed, the bench crate's dependency, made into the exp
# folder at each run. Lindera's dictionaries come from the machine's build cache (no download).
. "$(dirname "$0")/env.sh"
export AB_DIR=$D/ab-analysis LINDERA_BUILD_DICTIONARY_CACHE_DIR=/Volumes/ExternalData/XDG/lindera-cache-an
H=$D/ab-rel; mkdir -p $H
sed -e 's#^HERE=.*#HERE='"$W"'/bench/analysis_ab#' \
    -e 's#bitbm25 = { path = "../$name", default-features = false }#bitbm25 = { path = "../$name", default-features = false, features = ["icu", "jieba", "chinese-convert", "lindera-ja", "lindera-ko"] }#' \
    $W/bench/analysis_ab/ab.sh > $H/ab.sh
diff $W/bench/analysis_ab/ab.sh $H/ab.sh
[ $(diff $W/bench/analysis_ab/ab.sh $H/ab.sh | grep -c '^>') -eq 2 ] || { echo "ab-rel: the harness did not take both changes" >&2; exit 1; }
CASES=$(sed -n '/^CASES=\${AB_CASES:-"/,/"}$/p' "$W/bench/analysis_ab/ab.sh" | sed -e 's/^CASES=\${AB_CASES:-"//' -e 's/"}$//' -e 's/\\"/"/g')
export AB_CASES="$CASES
highlight|standard|zz|dense"
pause
sh $H/ab.sh "${3:?label}" 6 base=${2:?base} head=${1:?head}
echo "rel $3 rc=$?"
