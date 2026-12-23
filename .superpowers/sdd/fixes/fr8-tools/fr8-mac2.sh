#!/bin/sh
# fixes-fr8: the Mac's last batch, what needs Lindera's dictionaries, on the worktree in one set of
# builds: tests/one_time.rs against the page, --lib, tests/memory.rs, tests/opencc_threads.rs; and a
# type check of the title program (its Linux build runs on Fedora)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
cd $W && cargo test --offline --no-fail-fast --features icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko,oracle --lib --test one_time --test memory --test opencc_threads -- --test-threads=1 --nocapture
rc=$?
t=$X/fr7-red/titles-check
mkdir -p $t && cp -R $X/fr8-tools/titles/. $t/ && sed -i '' "s|ENGINE|$W|" $t/Cargo.toml && cp $W/Cargo.lock $t/Cargo.lock
(cd $t && CARGO_TARGET_DIR=$X/fr7-red/tools-target cargo check --offline) || rc=1
exit $rc
