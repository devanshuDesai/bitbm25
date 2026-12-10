#!/bin/sh
# Builds the deterministic-measurement tools into target/det/ (see README.md).
set -e
cd "$(dirname "$0")/../.."
mkdir -p target/det
clang -O2 -dynamiclib -o target/det/fixseed.dylib bench/det/fixseed.c
clang -O2 -dynamiclib -o target/det/detalloc.dylib bench/det/detalloc.c
clang -O2 -o target/det/measure bench/det/measure.c
clang -O2 -o target/det/pidinstr bench/det/pidinstr.c
rustc -O -o target/det/seed_check bench/det/seed_check.rs
