#!/bin/sh
# fixes-fr4 item 6: the final A/Bs of HEAD ($1) against 98eb1cb and ba57177, 6 rounds each, in
# turn: Postgres highlight, mixed, then analysis and engine highlight
T=$(dirname "$0")
H=${1:?head commit}
sh $T/ab-pg.sh $H final 29891 98eb1cb ba57177
sh $T/ab-mixed.sh $H final 29891 98eb1cb ba57177
sh $T/ab-ana.sh $H final 98eb1cb ba57177
echo "final done $(date)"
