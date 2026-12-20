# sourced by the fr4 bench helpers: the build environment of this machine; the A/B harnesses run
# from the bitbm25-fixes worktree (they build each side from its commit), their run directories in
# the exp folder bitbm25-fr4-bench
export RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup CARGO_HOME=/Volumes/ExternalData/XDG/cargo
export PATH=/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin:/Volumes/ExternalData/XDG/cargo/bin:$PATH
export BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"
export PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp
export PG_CONFIG=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config
W=/Volumes/ExternalData/exp/bitbm25-fixes
X=$W/.superpowers/sdd/fixes
D=/Volumes/ExternalData/exp/bitbm25-fr4-bench
export BUILD_LOCK=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
export AB_LOGS=$X/logs
pause() { while [ -e /Volumes/ExternalData/quiet.lock ]; do sleep 30; done; }
