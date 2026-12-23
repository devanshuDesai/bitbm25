# sourced by the fr5 bench helpers: the build environment of this machine; the A/B harnesses run
# from the bitbm25-fixes worktree (they build each side from its commit), their run directories in
# the exp folder bitbm25-fr5-bench
export RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup CARGO_HOME=/Volumes/ExternalData/XDG/cargo
export PATH=/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin:/Volumes/ExternalData/XDG/cargo/bin:$PATH
export BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"
export PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp
export PG_CONFIG=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config
W=/Volumes/ExternalData/exp/bitbm25-fixes
X=$W/.superpowers/sdd/fixes
D=/Volumes/ExternalData/exp/bitbm25-fr5-bench
export BUILD_LOCK=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
# FR5_LOCK_HELD=1: the caller holds the build lock around the whole A/B, build and measurement
# (run-clean.sh), so no other build runs while it measures; the harnesses then build without
# taking the lock again (they take it only when BUILD_LOCK is set)
FR5_BUILD_LOCK=$BUILD_LOCK
[ "${FR5_LOCK_HELD:-}" = 1 ] && export BUILD_LOCK=
export AB_LOGS=$X/logs
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
