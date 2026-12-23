#!/bin/sh
# fixes-fr7 M2 negative control: the M2 fix commit (SHA, $1) with its `serial_rayon()` call taken out
# of convert_pieces, in its own copy (fr7-red/SHA-m2ctl): tests/opencc_threads.rs must FAIL there
# (OpenCC's rounds past 5,000 bytes ask rayon for its thread count, which builds the global pool
# and starts its threads), so the guard sees what the pool prevents. Run it through fr7-run.sh.
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
sha=$(git -C $W rev-parse --short "$1^{commit}") || exit 2
dir=$X/fr7-red/$sha-m2ctl
if [ ! -d "$dir" ]; then
	mkdir -p "$dir.part" && git -C $W archive "$sha" | tar -x -m -C "$dir.part" && /bin/mv "$dir.part" "$dir" || exit 2
fi
python3 - "$dir/src/analysis/cjk.rs" <<'PY' || exit 2
import sys
p = sys.argv[1]; s = open(p).read()
call = '    serial_rayon();\n'
if s.count(call) == 1:
    s = s.replace(call, '')
    # the function is now unused: keep the build free of a dead-code warning's noise
    s = s.replace('fn serial_rayon() {', '#[allow(dead_code)]\nfn serial_rayon() {')
    open(p, 'w').write(s)
elif 'fn serial_rayon() {' not in s or 'allow(dead_code)' not in s:
    sys.exit('cjk.rs: no serial_rayon() call to take out')
PY
grep -n "serial_rayon" "$dir/src/analysis/cjk.rs"
find "$dir" -type f -exec touch {} + # the copy's own target directory, every file touched: see fr7-at.sh
export CARGO_TARGET_DIR=$X/fr7-red/target
cd "$dir" && cargo test --offline --features icu,jieba,chinese-convert,lindera-zh,lindera-ja,lindera-ko --test opencc_threads
