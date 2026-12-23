#!/bin/sh
# fixes-fr8 RED runs at the last test commit (70d3039), in a copy of its tree (fr7-at.sh), each
# through fr7-run.sh (the build lock, the load gate): logs/fr7-r8-red-*.log
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr7-tools
R=${1:-70d3039}
PKG=icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko
sh $T/fr7-run.sh r8-reskip sh $T/../fr8-tools/fr8-reskip.sh 5
sh $T/fr7-run.sh r8-red-1 sh $T/fr7-at.sh $R . cargo test --offline --features jieba --test one_time -- --test-threads=1 --nocapture
sh $T/fr7-run.sh r8-red-2-lib sh $T/fr7-at.sh $R . cargo test --offline --features $PKG --lib remembers_exact_bounds
sh $T/fr7-run.sh r8-red-2-5-memory sh $T/fr7-at.sh $R . cargo test --offline --features $PKG,oracle --test memory -- --test-threads=1 --nocapture field_highlighter folded_map
for t in snippet_refuses_nothing_for_a_sites_cache snippet_df_kept_within_the_limit reservations_take_what_they_count; do
	sh $T/fr7-run.sh r8-red-$t sh $T/fr7-at.sh $R pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 $t
done
