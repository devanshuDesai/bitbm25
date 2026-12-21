#!/bin/sh
# fixes-fr6 C2, phase 2 only (CPU: a few minutes of Python at nice 19; never while timing runs).
# Pins heap_bound.rs's placeholders: LinderaDict { starts = P_max + U_max, details = cols max - 4,
# reading = max reading bytes } per dictionary, and JIEBA_PREFIX_WORDS. The measured constants
# (LATTICE_CHAR/EDGE, OPENCC_CHUNK_HEAP, ICU_HEAP/FIXED) are pinned by tests/memory.rs's
# packaged_heap_within_their_charge, run with the packaged features.
set -eu
T=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes/fr6-tools
W=$T/dicts
B=/Volumes/ExternalData/exp/bitbm25-fixes/target/debug/build
R=$(ls -d /Volumes/ExternalData/XDG/cargo/registry/src/*/jieba-rs-0.10.3)
mkdir -p $W/ip $W/ko $W/cc
tar -xzf $B/lindera-ipadic/d1b9f9186f4e4c9f/out/mecab-ipadic-2.7.0-20250920.tar.gz -C $W/ip
tar -xzf /Volumes/ExternalData/exp/bitbm25-ci/target/debug/build/lindera-ko-dic/fd8a33de0d81db61/out/mecab-ko-dic-2.1.1-20180720.tar.gz -C $W/ko
tar -xzf $B/lindera-cc-cedict/8110c4bc63bf80cf/out/CC-CEDICT-MeCab-0.1.0-20200409.tar.gz -C $W/cc
cd $T
nice -n 19 python3 -I -u dictstats.py "$(ls -d $W/ip/*/ | head -1)" ipadic > $T/../logs/fr6-dictstats-ipadic.log
nice -n 19 python3 -I -u dictstats.py "$(ls -d $W/ko/*/ | head -1)" kodic > $T/../logs/fr6-dictstats-kodic.log
nice -n 19 python3 -I -u dictstats.py "$(ls -d $W/cc/*/ | head -1)" cedict > $T/../logs/fr6-dictstats-cedict.log
nice -n 19 python3 -I -u jiebastats.py $R/src/data/dict.txt > $T/../logs/fr6-jiebastats.log
/bin/rm -r $W
grep -h 'U_max\|P_max\|cols\|reading bytes\|JIEBA_PREFIX' $T/../logs/fr6-dictstats-*.log $T/../logs/fr6-jiebastats.log
