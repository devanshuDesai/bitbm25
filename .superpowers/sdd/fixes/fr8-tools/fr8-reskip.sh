#!/bin/sh
# fixes-fr8 item 1: builds and runs reskip (its target directory apart from the engine's)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
export CARGO_TARGET_DIR=$X/fr7-red/tools-target
cd $X/fr8-tools/reskip && cargo run --offline --release -- "$@"
