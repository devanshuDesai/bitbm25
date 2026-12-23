#!/bin/sh
# fixes-fr7: compile check of the worktree as it is (uncommitted fixes included): the engine's
# tests and lib under the packaged features and oracle, then pg's (pg18, pg_test), warnings counted
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
PKG=$(echo $FEATURES | tr ' ' ',')
cd $W && cargo check --offline --tests --features $PKG,oracle || exit 1
cd $W/pg && env -u PG_CONFIG cargo check --offline --tests --features pg_test
