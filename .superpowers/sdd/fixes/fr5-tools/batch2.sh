#!/bin/sh
# fixes-fr5 item 1: the C1 variant ($1, a stash commit) against 98eb1cb with round 4's harnesses:
# the engine's dense highlights (ab-stop), the analysis and engine highlight cases (ab-ana), and
# the held document in Postgres (cases 30 and 31); NAME ($2) labels the runs
T=$(cd "$(dirname "$0")" && pwd)
V=${1:?variant}; N=${2:?name}
sh $T/ab-stop.sh $V 98eb1cb fr5-stop-$N-98eb1cb
sh $T/ab-ana.sh $V $N 98eb1cb
sh $T/ab-held.sh $V 98eb1cb fr5-held-$N-98eb1cb
echo "batch2 $N done $(date)"
