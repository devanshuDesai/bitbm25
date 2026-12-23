#!/bin/sh
# fixes-fr8 item 10, after: the same runs on the worktree as it is (per-thread counters)
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
cd /Volumes/ExternalData/exp/bitbm25-fixes || exit 2
sh $T/fr8-tools/fr8-loop.sh memory oracle 15 5
sh $T/fr8-tools/fr8-loop.sh parts oracle 200 5
