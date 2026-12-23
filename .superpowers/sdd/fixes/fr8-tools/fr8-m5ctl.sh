#!/bin/sh
# fixes-fr8 item 5, the negative control: `folded_map_within_its_charge` at 917d164 with map's text
# charged at the premise it had (n bytes, never more), in a copy of the tree. It must fail.
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
d=$X/fr7-red/m5ctl
[ -d "$d" ] || { mkdir -p "$d" && git -C $W archive 917d164 | tar -x -m -C "$d"; } || exit 2
find "$d" -type f -exec touch {} +
sed -i '' 's/^    vec_peak(s(0), n, s(1)) + vec_peak(s(0), n, size::<(usize, Range<usize>)>())$/    n + vec_peak(s(0), n, size::<(usize, Range<usize>)>())/' "$d/src/heap_bound.rs"
grep -n '^    n + vec_peak' "$d/src/heap_bound.rs" || { echo "the edit didn't apply"; exit 2; }
export CARGO_TARGET_DIR=$X/fr7-red/target
cd "$d" && cargo test --offline --features oracle --test memory -- --test-threads=1 --nocapture folded_map
