#!/bin/sh
# fixes-fr7 (the controller's question): close3b's check17 lost t/053_pending_parts.pl to its 180 s
# timer in the last block. Builds commit SHA ($1, default c3e913b, close3b's code) for pg17 with
# injection points into pgrx-wp's 17 install, as check.sh does, then runs fr7_053_block.pl (the
# block FR7_REPS times, timed, the count's backend CPU read, a stack sample past FR7_STALL s) with
# PG_TEST_TIMEOUT_DEFAULT 900, so a slow count finishes and is timed where a hung one is sampled.
# Its server and regress logs go to logs/fr7-053/. Run it through fr7-run.sh: the build lock keeps
# the install this build's while it runs.
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
export PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5
sha=$(git -C $W rev-parse --short "${1:-c3e913b}^{commit}") || exit 2
dir=$X/fr7-red/$sha
if [ ! -d "$dir" ]; then
	mkdir -p "$dir.part" && git -C $W archive "$sha" | tar -x -m -C "$dir.part" && /bin/mv "$dir.part" "$dir" || exit 2
fi
/bin/cp $X/fr7-tools/fr7_053_block.pl $dir/pg/t/fr7_053_block.pl || exit 2
# the copy's own target directory, every file touched: see fr7-at.sh
find "$dir" -type f -exec touch {} +
pc=$(ls -d "$PGRX_HOME"/17.*/pgrx-install/bin/pg_config)
echo "# $sha in $dir/pg, pg_config $pc"
cd $dir/pg && env -u PG_CONFIG CARGO_TARGET_DIR=$X/fr7-red/pg-target cargo pgrx install --features "pg17 injection_points" --no-default-features --pg-config "$pc" || exit 1
export FR7_OUT=$X/logs/fr7-053 FR7_TAG=$sha FR7_REPS=${FR7_REPS:-5} FR7_STALL=${FR7_STALL:-240} PG_TEST_TIMEOUT_DEFAULT=${PG_TEST_TIMEOUT_DEFAULT:-900}
mkdir -p $FR7_OUT
# installcheck with no isolation specs runs the TAP step alone (prove_installcheck is its recipe,
# not a target)
make installcheck ISOLATION= PG_CONFIG="$pc" PROVE_TESTS=t/fr7_053_block.pl PROVE_FLAGS=-v
rc=$?
/bin/cp tmp_check/log/regress_log_fr7_053_block $FR7_OUT/regress_log_fr7_053_block-$sha 2>/dev/null
/bin/cp tmp_check/log/fr7_053_block_parts.log $FR7_OUT/fr7_053_block_parts-$sha.log 2>/dev/null
grep "fr7-053 rep" $FR7_OUT/regress_log_fr7_053_block-$sha
exit $rc
