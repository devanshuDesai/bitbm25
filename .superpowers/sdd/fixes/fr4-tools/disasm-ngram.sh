#!/bin/sh
# ngram.sh ROUNDS BIN...: the two n-gram highlights' phase instructions, the binaries alternating
cd $(dirname "$0")
A=/Volumes/ExternalData/exp/bitbm25-fr4-bench/ab-analysis
i=1
while [ $i -le $1 ]; do
	for b in $(echo "$@" | cut -d' ' -f2-); do
		printf '%s\tngram12|a b|dense\t%s\n' "$b" "$(./bench-$b/target/release/abench highlight 'ngram ngram=1,2' 'a b' $A/corpus-dense.txt | awk -F'\t' '/_seconds/{print $NF}')"
		printf '%s\tngram33|house|en\t%s\n' "$b" "$(./bench-$b/target/release/abench highlight 'ngram ngram=3,3' house $A/corpus-en.txt | awk -F'\t' '/_seconds/{print $NF}')"
	done
	i=$((i + 1))
done
