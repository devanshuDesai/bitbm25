# sourced by the fr2 bench helpers: the build environment of this machine, for the worktree
# bitbm25-fr2-bench (copied from fr2-tools/env.sh, W changed)
export RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup CARGO_HOME=/Volumes/ExternalData/XDG/cargo
export PATH=/Volumes/ExternalData/XDG/rustup/toolchains/stable-aarch64-apple-darwin/bin:/Volumes/ExternalData/XDG/cargo/bin:$PATH
export BINDGEN_EXTRA_CLANG_ARGS="-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk"
export PGRX_HOME=/Volumes/ExternalData/XDG/pgrx-wp
export PG_CONFIG=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config
W=/Volumes/ExternalData/exp/bitbm25-fr2-bench
LOCK=/Volumes/ExternalData/exp/bitbm25-wp/.superpowers/sdd/2026-12-14-write-path/build.lock
