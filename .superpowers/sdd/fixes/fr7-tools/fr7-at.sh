#!/bin/sh
# fixes-fr7: runs a command in a copy of commit SHA's tree (git archive into fr7-red/SHA, kept
# until the round ends), the worktree's target directories shared (cargo builds the copy's
# bitbm25 under its own path; registry packages are reused), so a RED run of a test commit
# leaves the worktree free for the fix. usage: sh fr7-at.sh SHA SUBDIR COMMAND...
# (SUBDIR . or pg; run it through fr7-run.sh, which takes the build lock and the load gate)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
sha=$(git -C $W rev-parse --short "$1^{commit}") || exit 2
dir=$X/fr7-red/$sha
if [ ! -d "$dir" ]; then
	mkdir -p "$dir.part" && git -C $W archive "$sha" | tar -x -m -C "$dir.part" && /bin/mv "$dir.part" "$dir" || exit 2
fi
sub=$2; shift 2
if [ "$sub" = pg ]; then export CARGO_TARGET_DIR=$W/pg/target; else export CARGO_TARGET_DIR=$W/target; fi
echo "# in $dir/$sub (commit $sha), CARGO_TARGET_DIR=$CARGO_TARGET_DIR"
cd "$dir/$sub" && exec "$@"
