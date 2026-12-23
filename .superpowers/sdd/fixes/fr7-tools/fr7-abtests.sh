#!/bin/sh
# fixes-fr7: the A/B harness tests named (bench/ab_tests/NAME.sh), under the build environment
# (analysis_ab reads CARGO_HOME), their work directories in fr7-tmp inside this worktree
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
export TMPDIR=$X/fr7-tmp
mkdir -p "$TMPDIR"
cd $W
rc=0
for t in "$@"; do
	sh bench/ab_tests/$t.sh || rc=1
done
exit $rc
