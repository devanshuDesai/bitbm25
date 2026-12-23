#!/bin/sh
# count.sh ROUNDS BIN...: each bench binary's phase instructions for the dense highlights, the
# English highlight and the many-distinct highlight, the binaries alternating, ROUNDS times
A=/Volumes/ExternalData/exp/bitbm25-fr5-bench/ab-analysis
cd /Volumes/ExternalData/exp/bitbm25-fr5-bench/disasm
n=$1; shift
i=1
while [ $i -le $n ]; do
	for b in "$@"; do
		for c in "standard|zz|dense" "standard|a OR q|dense" "standard stem=english|tion OR \"the house\"|en" "standard stem=english|@many|distinct"; do
			f=$(echo "$c" | cut -d'|' -f1); q=$(echo "$c" | cut -d'|' -f2); l=$(echo "$c" | cut -d'|' -f3)
			case $q in @*) q=$(cat "$A/query-${q#@}.txt") ;; esac
			printf '%s\t%s\t%s\n' "$b" "$(echo "$c" | cut -d'|' -f1-2 | cut -c1-40)" "$(./bench-$b/target/release/abench highlight "$f" "$q" $A/corpus-$l.txt | awk -F'\t' '/_seconds/{print $NF}')"
		done
	done
	i=$((i + 1))
done
