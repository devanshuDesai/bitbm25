#!/bin/sh
# fixes-fr7: runs a command in a copy of commit SHA's tree (git archive into fr7-red/SHA, kept
# until the round ends), so a RED run of a test commit leaves the worktree free for the fix.
# The copies build into target directories of their own (fr7-red/target, fr7-red/pg-target), and
# every file of the copy is touched first: cargo names a path package's build by its path within
# its workspace and fingerprints it by the mtimes of its sources, so copies of other commits (and
# the worktree) sharing a target directory took each other's builds as fresh where their sources
# were older (12-22: a bisect ran one commit's binary for three; check18 and check17 would have
# tested two copies' builds). usage: sh fr7-at.sh SHA SUBDIR COMMAND...
# (SUBDIR . or pg; run it through fr7-run.sh, which takes the build lock and the load gate)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
sha=$(git -C $W rev-parse --short "$1^{commit}") || exit 2
dir=$X/fr7-red/$sha
if [ ! -d "$dir" ]; then
	mkdir -p "$dir.part" && git -C $W archive "$sha" | tar -x -m -C "$dir.part" && /bin/mv "$dir.part" "$dir" || exit 2
fi
find "$dir" -type f -exec touch {} +
sub=$2; shift 2
if [ "$sub" = pg ]; then export CARGO_TARGET_DIR=$X/fr7-red/pg-target; else export CARGO_TARGET_DIR=$X/fr7-red/target; fi
echo "# in $dir/$sub (commit $sha), CARGO_TARGET_DIR=$CARGO_TARGET_DIR"
cd "$dir/$sub" && exec "$@"
