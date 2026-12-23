#!/bin/sh
# fixes-fr8 item 3: what `snippet_df_kept_within_the_limit` measures, printed: its last assertion
# made to fail with both peaks, in the copy of commit $1 (fr7-red/$1), put back afterwards
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
f=$X/fr7-red/$1/pg/src/functions_tests.rs
sed -i '' 's/assert!(many <= few + (64 << 10), "1,500/assert!(many < 0, "few {few}; 1,500/' "$f" && grep -c 'many < 0' "$f"
sh $X/fr7-tools/fr7-at.sh $1 pg env -u PG_CONFIG CARGO_NET_OFFLINE=true cargo pgrx test pg18 snippet_df_kept_within_the_limit
rc=$?
sed -i '' 's/assert!(many < 0, "few {few}; 1,500/assert!(many <= few + (64 << 10), "1,500/' "$f"
exit $rc
