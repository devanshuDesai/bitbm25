#!/bin/sh
# samepath.sh NAME COMMIT...: each COMMIT's bench binary built in turn under one source and crate
# path (disasm/NAME), so the path's hash in symbol names and its bytes in panic locations are the
# same for all; copied to disasm/abench-NAME-COMMIT, then compared (textcmp-style digests)
T=$(cd "$(dirname "$0")" && pwd)
. $T/env.sh
n=${1:?name}; shift
for c in "$@"; do
	NOLOCK=1 sh $T/disasm-build.sh $n $c
	cp $D/disasm/bench-$n/target/release/abench $D/disasm/abench-$n-$c
done
cd $D/disasm
for c in "$@"; do
	f=abench-$n-$c
	echo "# $c: $(shasum -a 256 $f | cut -c1-16) whole binary; __text $(otool -s __TEXT __text $f | tail -n +3 | shasum -a 256 | cut -c1-16); $(size -m $f | grep -E 'Section (__text|__const|__cstring)' | tr -s '\t ' ' ' | tr '\n' ';')"
done
