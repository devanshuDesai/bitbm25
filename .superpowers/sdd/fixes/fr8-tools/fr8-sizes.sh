#!/bin/sh
# fixes-fr8 item 8: builds and runs sizes on the worktree, its target directory apart
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
export CARGO_TARGET_DIR=$X/fr7-red/tools-target
cd $X/fr8-tools/sizes && cargo run --offline --release
