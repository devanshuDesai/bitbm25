#!/bin/sh
# fixes-fr8 item 10, before: the counting tests at 4c01169 (process-wide counters), in a copy
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
for t in "memory oracle 15" "parts oracle 200"; do
	set -- $t
	sh $T/fr7-tools/fr7-at.sh 4c01169 . sh $T/fr8-tools/fr8-loop.sh $1 $2 $3 5
done
sh $T/fr7-tools/fr7-at.sh 4c01169 . sh $T/fr8-tools/fr8-loop.sh merge_memory oracle,fail_reservation,negative_control 3 5
