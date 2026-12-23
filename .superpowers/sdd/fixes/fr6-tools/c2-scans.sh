#!/bin/sh
# fixes-fr6 C2, phase 2 only (CPU: a few minutes of Python at nice 19; never while timing runs).
# Pins heap_bound.rs's Lindera dictionary values (dictstats.py, per dictionary) and
# JIEBA_PREFIX_WORDS (jiebastats.py). The measured constants (LATTICE_CHAR/EDGE, OPENCC_CHUNK_HEAP,
# ICU_HEAP/FIXED) are pinned by tests/memory.rs's packaged_heap_within_their_charge, run with the
# packaged features.
# Usage: sh c2-scans.sh [log prefix, default fr6]: logs ../logs/<prefix>-dictstats-<dict>.log and
# ../logs/<prefix>-jiebastats.log.
set -eu
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr6-tools
L=$T/../logs
P=${1:-fr6}
R=$(ls -d /Volumes/ExternalData/XDG/cargo/registry/src/*/jieba-rs-0.10.3)
# A dictionary's source as a lindera-* build script left it in a build tree's `out/`, under a hash
# that changes with each rebuild: the first copy found (every copy is the same file; the log
# records its sha256).
src() {
    for f in /Volumes/ExternalData/exp/bitbm25-fixes/target/*/build/$1/*/out/$2 /Volumes/ExternalData/exp/bitbm25-ci/target/*/build/$1/*/out/$2; do
        [ -f "$f" ] && { echo "$f"; return; }
    done
    echo "no $2 in any build tree's $1 output" >&2
    exit 1
}
# extracted archives are data: a fresh directory outside the tools, removed on exit
W=$(mktemp -d)
trap '/bin/rm -rf "$W"' EXIT
for d in "lindera-ipadic mecab-ipadic-2.7.0-20250920.tar.gz ipadic" "lindera-ko-dic mecab-ko-dic-2.1.1-20180720.tar.gz kodic" "lindera-cc-cedict CC-CEDICT-MeCab-0.1.0-20200409.tar.gz cedict"; do
    set -- $d
    f=$(src $1 $2)
    mkdir $W/$3
    tar -xzf "$f" -C $W/$3
    {
        echo "source $f sha256 $(shasum -a 256 "$f" | cut -d' ' -f1)"
        nice -n 19 python3 -I -u $T/dictstats.py "$(ls -d $W/$3/*/ | head -1)" $3
    } > $L/$P-dictstats-$3.log
done
nice -n 19 python3 -I -u $T/jiebastats.py $R/src/data/dict.txt > $L/$P-jiebastats.log
grep -h 'U_max\|P_max\|cols\|reading bytes\|edges per byte\|JIEBA_PREFIX' $L/$P-dictstats-*.log $L/$P-jiebastats.log
