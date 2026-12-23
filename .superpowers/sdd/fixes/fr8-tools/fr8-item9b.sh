#!/bin/sh
# fixes-fr8 item 9's socket test at its test commit (RED), in the checkout bitbm25-fr8-red
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
D=/Volumes/ExternalData/exp/bitbm25-fr8-red
git -C $D checkout -q ceb750d || exit 2
sh $X/fr7-tools/fr7-run.sh r8-red-9b sh $X/fr8-tools/fr8-abtests-at.sh $D socket
tail -6 $X/logs/fr7-r8-red-9b.log
