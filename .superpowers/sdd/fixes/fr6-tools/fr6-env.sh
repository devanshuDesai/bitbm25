# sourced by the fr6 bench helpers (fixes-fr6 phase 2, step 4): the build environment of this
# machine, as fr5-tools/env.sh; the A/B harnesses run from the bitbm25-fixes worktree (they build
# each side from its commit), their run directories in the exp folder bitbm25-fr6-bench
export RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup CARGO_HOME=/Volumes/ExternalData/XDG/cargo
export PATH=/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin:/Volumes/ExternalData/XDG/cargo/bin:$PATH
export BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"
export PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp
export PG_CONFIG=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config
W=/Volumes/ExternalData/exp/bitbm25-fixes
X=$W/.superpowers/sdd/fixes
# FR6_D: another exp folder for the run directories (phase 2g: bitbm25-fr6g-bench)
D=${FR6_D:-/Volumes/ExternalData/exp/bitbm25-fr6-bench}
# the port of every Postgres A/B (and AB_PORT + 1); round 5's 29891 belongs to another run now
P=29766
# a private bench lock: the harnesses (M7) take BENCH_LOCK before their first build, and default it
# to the shared /Volumes/ExternalData/bench.lock, which this round never takes
export BENCH_LOCK=$X/fr6-bench.lock
export BUILD_LOCK=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
# FR6_LOCK_HELD=1: the caller holds the build lock around the whole A/B, build and measurement
# (fr6-run-clean.sh), so no other build runs while it measures; the harnesses then build without
# taking the lock again (they take it only when BUILD_LOCK is set)
FR6_BUILD_LOCK=$BUILD_LOCK
[ "${FR6_LOCK_HELD:-}" = 1 ] && export BUILD_LOCK=
export AB_LOGS=$X/logs AB_LOCK_SCOPE=run
# the release package's tokenizer features (packaging/build.sh), and lindera-zh, which the release
# leaves out for CC-CEDICT's licence but this round's Lindera cases measure
FEATURES="icu jieba chinese-convert lindera-ja lindera-ko lindera-zh"
export LINDERA_BUILD_DICTIONARY_CACHE_DIR=/Volumes/ExternalData/XDG/lindera-cache-an
# the generated corpora of this round's new cases (fr6-corpora.py), read by the CJK setup
export FR6_CORPORA=$D/corpora
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
# room() waits for 8 GB free on / (the machine's swap lives there)
room() { while [ "$(/bin/df -g / | awk 'NR == 2 { print $4 }')" -lt 8 ]; do echo "under 8 GB free on /: waiting $(date '+%T')"; sleep 60; done; }
