#!/bin/sh
# textcmp.sh A B: whether two disasm-build bench binaries' machine code is the same: each
# section's size, and a digest of each binary's __TEXT,__text bytes (otool's hex dump, addresses
# included)
cd /Volumes/ExternalData/exp/bitbm25-fr5-bench/disasm
for b in "$@"; do
	f=bench-$b/target/release/abench
	echo "# $b: $(shasum -a 256 $f | cut -c1-16) whole binary; __text $(otool -s __TEXT __text $f | tail -n +3 | shasum -a 256 | cut -c1-16)"
	size -m $f | grep -E "Section (__text|__const|__cstring|__eh_frame|__gcc_except_tab)" | sed "s/^/#   $b /"
done
