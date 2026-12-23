#!/bin/sh
# fixes-fr7: the packaged memory tests named in $@ (libtest filters), under the release package's
# tokenizer features and oracle, one at a time (the counting allocator's measurements)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
PKG=$(echo $FEATURES | tr ' ' ',')
cd $W && exec cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1 --nocapture "$@"
