#!/bin/sh
# makes the analysis A/B corpora and queries in $D/ab-analysis, with the python block of
# bench/analysis_ab/ab.sh (what its first run would make), for the disasm counts
. "$(dirname "$0")/env.sh"
mkdir -p $D/ab-analysis
VOC=$CARGO_HOME/registry/src/index.crates.io-1949cf8c6b5b557f/rust-stemmers-1.2.0/test_data
sed -n "/^python3 - \"\$VOC\" \"\$AB_DIR\" <<'PY'$/,/^PY$/p" $W/bench/analysis_ab/ab.sh | sed '1d;$d' > $D/ab-analysis/corpora.py
python3 $D/ab-analysis/corpora.py "$VOC" $D/ab-analysis && /bin/ls -la $D/ab-analysis
