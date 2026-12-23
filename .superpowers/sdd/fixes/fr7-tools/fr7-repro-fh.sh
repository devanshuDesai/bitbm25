#!/bin/sh
# fixes-fr7: `field_highlighter_remembers_exact_bounds` failed in the close's whole engine run and
# passes alone at every commit of the round. Runs the whole lib test binary N times at each commit
# given (copies of their trees, fr7-at.sh), the test's result and any failure kept in
# logs/fr7-repro-fh-<sha>-<k>.log. usage: sh fr7-repro-fh.sh N SHA... (through fr7-run.sh)
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
n=$1; shift
for c in "$@"; do
	k=1
	while [ $k -le $n ]; do
		sh $X/fr7-tools/fr7-at.sh $c . cargo test --offline --lib > $X/logs/fr7-repro-fh-$c-$k.log 2>&1
		echo "$c run $k rc=$? $(grep -h 'test result' $X/logs/fr7-repro-fh-$c-$k.log) $(grep -h 'FAILED$' $X/logs/fr7-repro-fh-$c-$k.log | grep '^test ' | tr '\n' ' ')"
		k=$((k + 1))
	done
done
