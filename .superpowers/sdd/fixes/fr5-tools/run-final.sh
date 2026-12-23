#!/bin/sh
# fixes-fr5 item 4: the final A/Bs of HEAD ($1) against 98eb1cb and b5360be, 6 rounds each, in
# turn: Postgres highlight, mixed, analysis and engine highlight; then the engine highlight with
# the release package's features against 98eb1cb (item 1). RUN ($2, default final) names the logs:
# the first final run (head 97567b9, C1) keeps `final`, the run of the shape that replaced it `last`.
T=$(dirname "$0")
H=${1:?head commit}
R=${2:-final}
sh $T/ab-pg.sh $H $R 29891 98eb1cb b5360be
sh $T/ab-mixed.sh $H $R 29891 98eb1cb b5360be
sh $T/ab-ana.sh $H $R 98eb1cb b5360be
sh $T/ab-rel.sh $H 98eb1cb fr5-rel-98eb1cb-$R
echo "final done $(date)"
