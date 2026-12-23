#!/bin/sh
# fixes-fr8 GREEN runs at commit R (a copy of its tree, fr7-at.sh), each through fr7-run.sh:
# logs/fr7-r8-green-*.log. Then item 10's after runs and the sizes, on the worktree.
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools
X8=$T/../fr8-tools
R=${1:?commit}
PKG=icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko
sh $T/fr7-run.sh r8-green-1 sh $T/fr7-at.sh $R . cargo test --offline --features jieba --test one_time -- --test-threads=1 --nocapture jieba
sh $T/fr7-run.sh r8-green-lib sh $T/fr7-at.sh $R . cargo test --offline --features $PKG --lib
sh $T/fr7-run.sh r8-green-memory sh $T/fr7-at.sh $R . cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1 --nocapture
sh $T/fr7-run.sh r8-green-pg sh $T/fr7-at.sh $R pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 functions_tests
sh $T/fr7-run.sh r8-item10-after sh $X8/fr8-item10-after.sh
sh $T/fr7-run.sh r8-sizes sh $X8/fr8-sizes.sh
