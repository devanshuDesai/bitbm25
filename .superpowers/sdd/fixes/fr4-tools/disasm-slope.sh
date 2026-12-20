#!/bin/sh
# slope.sh ROUNDS BIN...: dense `zz` phase instructions on the full dense corpus (20 values of 60,000 tokens) and on its half (20 of 30,000)
cd $(dirname "$0")
A=/Volumes/ExternalData/exp/bitbm25-fr4-bench/ab-analysis
i=1
while [ $i -le $1 ]; do
	for b in $(echo "$@" | cut -d' ' -f2-); do
		for c in $A/corpus-dense.txt corpus-dense-half.txt; do
			printf '%s\t%s\t%s\n' "$b" "$(basename $c)" "$(./bench-$b/target/release/abench highlight standard zz $c | awk -F'\t' '/_seconds/{print $NF}')"
		done
	done
	i=$((i + 1))
done
