#!/bin/sh
# fixes-fr7 (the controller's question, second form): t/053 as a whole file, the case that failed on
# piece-fixes (close3b's check17, close18) where the block alone passed. Builds commit SHA ($1) for
# Postgres $2 with injection points in a copy of its tree (fr7-at.sh's rules: its own target
# directory, every file touched), installs it into pgrx-wp's install as check.sh does, and runs that
# commit's own t/053 alone with the default timer, while fr7-053-mon.sh records every process of the
# cluster each 5 s and samples a SELECT's stacks 30 s and 90 s into it. Logs in logs/fr7-053/TAG ($3).
# Run it through fr7-run.sh (the 1-minute load gate, the build lock).
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
export PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5
sha=$(git -C $W rev-parse --short "${1:?commit}^{commit}") || exit 2
v=${2:?version} out=$X/logs/fr7-053/${3:?tag}
dir=$X/fr7-red/$sha
if [ ! -d "$dir" ]; then
	mkdir -p "$dir.part" && git -C $W archive "$sha" | tar -x -m -C "$dir.part" && /bin/mv "$dir.part" "$dir" || exit 2
fi
find "$dir" -type f -exec touch {} +
pc=$(ls -d "$PGRX_HOME"/$v.*/pgrx-install/bin/pg_config)
mkdir -p $out
echo "# $sha for pg$v in $dir/pg"
cd $dir/pg && env -u PG_CONFIG CARGO_TARGET_DIR=$X/fr7-red/pg-target cargo pgrx install --features "pg$v injection_points" --no-default-features --pg-config "$pc" || exit 1
sh $X/fr7-tools/fr7-053-mon.sh $out &
mon=$!
make installcheck ISOLATION= PG_CONFIG="$pc" PROVE_TESTS=t/053_pending_parts.pl PROVE_FLAGS=-v
rc=$?
kill $mon; wait $mon 2>/dev/null
/bin/cp tmp_check/log/regress_log_053_pending_parts tmp_check/log/053_pending_parts_parts.log $out/
python3 $X/fr7-tools/fr7-053-times.py $out/053_pending_parts_parts.log
exit $rc
