#!/bin/sh
# fixes-fr8: the sizes the page gives, measured on the worktree with every packaged tokenizer
# (Lindera's need this Mac's dictionaries): tests/one_time.rs, one build
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
cd $W && cargo test --offline --features icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko,oracle --test one_time -- --test-threads=1 --nocapture first_uses sizes_printed
