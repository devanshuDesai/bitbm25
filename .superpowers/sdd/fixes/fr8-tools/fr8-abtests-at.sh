#!/bin/sh
# fixes-fr8 item 9: the A/B harness tests named, from the checkout DIR (the experiment folder
# bitbm25-fr8-red at a test commit: the tests read the repository's history, so a copy of the tree
# won't do), as fr7-abtests.sh runs them. Run it through fr7-run.sh.
# usage: sh fr8-abtests-at.sh DIR TEST...
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
# fr7-run.sh holds the build lock: digest.sh takes BUILD_LOCK for its build where it is set, and
# would wait for this very run (12-23: it did, for 17 minutes)
export FR6_LOCK_HELD=1
. $X/fr6-tools/fr6-env.sh
export TMPDIR=$X/fr7-tmp
mkdir -p "$TMPDIR"
d=$1 rc=0
shift
echo "# in $d at $(git -C "$d" rev-parse --short HEAD)"
for t in "$@"; do sh "$d/bench/ab_tests/$t.sh" || rc=1; done
exit $rc
