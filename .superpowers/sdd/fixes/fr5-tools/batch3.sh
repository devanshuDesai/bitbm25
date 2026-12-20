#!/bin/sh
# fixes-fr5 item 4: the C2 variant ($1, a stash commit on 97567b9) against 98eb1cb, after the
# final A/B put case 28 over the bar with C1: the engine's dense highlights (ab-stop), the analysis
# and engine highlight cases (ab-ana), and every Postgres highlight case (port 29897)
T=$(cd "$(dirname "$0")" && pwd)
V=${1:?variant}
sh $T/ab-stop.sh $V 98eb1cb fr5-stop-C2-98eb1cb
sh $T/ab-ana.sh $V C2 98eb1cb
sh $T/ab-pg.sh $V C2 29897 98eb1cb
echo "batch3 done $(date)"
