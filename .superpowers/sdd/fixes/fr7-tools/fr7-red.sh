#!/bin/sh
# fixes-fr7 RED runs at the last test commit (8625c20), each under the build lock and load gate:
# the packaged memory tests of C2 and the short slots, the cjk unit test of M2, the pgrx test of I1
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools
PKG=icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko
R=${1:-8625c20}
sh $T/fr7-run.sh red-memory sh $T/fr7-at.sh $R . cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1 --nocapture empty_elements_within_budget packaged_heap_within_their_charge tokenizer_heap_within_its_charge field_highlighter_slots_within_later_charges
sh $T/fr7-run.sh red-cjk sh $T/fr7-at.sh $R . cargo test --offline --features $PKG --lib a_piece_converts_whole
sh $T/fr7-run.sh red-i1 sh $T/fr7-at.sh $R pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 array_preparation_within_its_limit
