#!/bin/sh
# fixes-fr4 Minor 3's cost: I2b (the token test on a new term's path only) against 210fdc3 on the
# bisect's five Postgres cases, then the engine's dense highlights against 98eb1cb
T=$(dirname "$0")
sh $T/ab-bisect.sh i2b:210fdc3:${I2B:?}
sh $T/ab-stop.sh $I2B 98eb1cb fr4-stop-I2b-98eb1cb
echo "i2b done $(date)"
