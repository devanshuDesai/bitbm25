#!/bin/sh
# fixes-fr7: `cargo check` of the Linux copy of the analysis A/B's program (linux/analysis_main.rs)
# in a bench crate at $1 (as analysis_ab.sh makes one), into the copies' target directory, so
# it type-checks before it goes to Linux. Run it through fr7-run.sh.
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
. $X/fr6-tools/fr6-env.sh
cd "${1:?bench crate}" && CARGO_TARGET_DIR=$X/fr7-red/target-abench cargo check --offline
