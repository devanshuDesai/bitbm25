#!/bin/sh
# fixes-fr8 item 3's corrected test: RED in 70d3039's copy given this commit's functions_tests.rs,
# GREEN at b05f2c8, each with its two peaks printed by a failing assertion too (fr8-dfprobe.sh)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
T=$X/fr7-tools
sh $T/fr7-run.sh r8-red-3 sh $T/fr7-at.sh 70d3039 pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 snippet_df_kept_within_the_limit
sh $T/fr7-run.sh r8-green-3 sh $T/fr7-at.sh b05f2c8 pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 snippet_df_kept_within_the_limit
sh $T/fr7-run.sh r8-dfprobe-green sh $X/fr8-tools/fr8-dfprobe.sh b05f2c8
