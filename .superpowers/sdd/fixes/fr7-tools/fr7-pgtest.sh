#!/bin/sh
# fixes-fr7: one pgrx test of pg/ on PostgreSQL 18 (cargo pgrx test pg18 FILTER), as round 6 ran
# them (fr6i-chain.sh); run through fr7-run.sh, which takes the build lock and the load gate
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
cd $W/pg && exec env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 "$1"
