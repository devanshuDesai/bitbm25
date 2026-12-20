#!/bin/sh
# fixes-fr5 item 4: C2h ($1, a stash commit on 97567b9: C2 with the refusal arm's thread-local set
# and unwind in a cold function), on the short-title cases (23, 28, 29) against b5360be and
# 98eb1cb, and the engine's dense highlights against 98eb1cb
T=$(cd "$(dirname "$0")" && pwd)
V=${1:?variant}
sh $T/ab-layout.sh C2h-b5360be:b5360be:$V C2h-98eb1cb:98eb1cb:$V
sh $T/ab-stop.sh $V 98eb1cb fr5-stop-C2h-98eb1cb
echo "batch4 done $(date)"
