#!/bin/sh
# Builds the deterministic-measurement tools into target/det/ (see README.md): .dylib interposers
# on macOS, .so preload libraries on Linux.
set -e
cd "$(dirname "$0")/../.."
mkdir -p target/det
case "$(uname -s)" in
Darwin)
    clang -O2 -dynamiclib -o target/det/fixseed.dylib bench/det/fixseed.c
    clang -O2 -dynamiclib -o target/det/detalloc.dylib bench/det/detalloc.c
    clang -O2 -o target/det/measure bench/det/measure.c
    ;;
Linux)
    cc -O2 -shared -fPIC -o target/det/fixseed.so bench/det/fixseed-linux.c
    cc -O2 -shared -fPIC -o target/det/detalloc.so bench/det/detalloc-linux.c -ldl
    cc -O2 -o target/det/measure bench/det/measure-linux.c
    ;;
*)
    echo "bench/det: no tools for $(uname -s)" >&2
    exit 1
    ;;
esac
rustc -O -o target/det/seed_check bench/det/seed_check.rs
