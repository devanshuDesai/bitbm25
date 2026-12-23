#!/bin/sh
# fixes-fr7 (a copy of fr6-tools/fr6-ab-pgrel.sh, its port FR7_PORT): the Postgres A/B (bench/pg_ab/ab.sh) with tokenizer features, for this round's new CJK
# cases: HEAD ($1) against BASE ($2), 6 rounds, LABEL ($3, the log is ab-LABEL-*), port $P. The
# harness is bench/pg_ab/ab.sh with one line changed, `cargo pgrx package` given FR6_FEATURES
# (default fr6-env.sh's FEATURES: the release package's and lindera-zh), made into the exp folder
# at each run. Setup and cases: FR6_SETUP and FR6_CASES (required).
. /Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr6-tools/fr6-env.sh
export AB_DIR=$D/ab-pg AB_PORT=${FR7_PORT:-$P}
F=$(printf '%s' "${FR6_FEATURES:-$FEATURES}" | tr ' ' ',')
H=$D/ab-pgrel-$$; mkdir -p $H
sed -e 's#^HERE=.*#HERE='"$W"'/bench/pg_ab#' \
    -e 's#^	run="cargo pgrx package --pg-config $PG_CONFIG --out-dir $pkg"#	run="cargo pgrx package --pg-config $PG_CONFIG --features '"$F"' --out-dir $pkg"#' \
    $W/bench/pg_ab/ab.sh > $H/ab.sh
diff $W/bench/pg_ab/ab.sh $H/ab.sh
[ $(diff $W/bench/pg_ab/ab.sh $H/ab.sh | grep -c '^>') -eq 2 ] || { echo "fr6-ab-pgrel: the harness did not take both changes" >&2; exit 1; }
pause
AB_SETUP=${FR6_SETUP:?setup} AB_CASES=${FR6_CASES:?cases} sh $H/ab.sh "${3:?label}" 6 base=${2:?base} head=${1:?head}
rc=$?
/bin/rm -rf $H
echo "pgrel $3 rc=$rc"
