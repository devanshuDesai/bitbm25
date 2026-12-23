#!/bin/sh
# fixes-fr8 item 9: bench/ab_tests/exit.sh at its test commit (RED) and at the fix (GREEN), both in
# the experiment checkout bitbm25-fr8-red, each through fr7-run.sh
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
D=/Volumes/ExternalData/exp/bitbm25-fr8-red
for s in red:c37a434 green:c1fce73; do
	git -C $D checkout -q ${s#*:} || exit 2
	sh $X/fr7-tools/fr7-run.sh r8-${s%%:*}-9 sh $X/fr8-tools/fr8-abtests-at.sh $D exit
	tail -12 $X/logs/fr7-r8-${s%%:*}-9.log
done
