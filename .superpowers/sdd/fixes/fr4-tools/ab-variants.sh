#!/bin/sh
# fixes-fr4 item 1: the two designs for stopping a held value, each a measurement-only variant
# (a stash commit on ba57177, never on the branch), against 98eb1cb: the Postgres highlight cases
# (case 30 and 31 the held 3.3 MB document) and the engine's dense highlights. VAR_B, VAR_A.
T=$(dirname "$0")
B=${VAR_B:?}; A=${VAR_A:?}
sh $T/ab-pg.sh $B varB 29891 98eb1cb
sh $T/ab-pg.sh $A varA 29891 98eb1cb
sh $T/ab-stop.sh $B 98eb1cb fr4-stop-varB-98eb1cb
sh $T/ab-stop.sh $A 98eb1cb fr4-stop-varA-98eb1cb
echo variants done
