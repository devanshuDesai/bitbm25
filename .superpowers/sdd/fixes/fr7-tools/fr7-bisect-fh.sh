#!/bin/sh
# fixes-fr7: the close's engine-test failed `field_highlighter_remembers_exact_bounds` (a field
# highlighter's heap against a highlighter's). Runs that test at each commit given, in copies of
# their trees (fr7-at.sh), each logged to logs/fr7-bisect-fh-<sha>.log. Run it through fr7-run.sh.
X=/Volumes/ExternalData/exp/bitbm25-fixes/.superpowers/sdd/fixes
for c in "$@"; do
	sh $X/fr7-tools/fr7-at.sh $c . cargo test --offline --lib field_highlighter_remembers_exact_bounds > $X/logs/fr7-bisect-fh-$c.log 2>&1
	echo "$c rc=$? $(grep -h 'test result' $X/logs/fr7-bisect-fh-$c.log)"
done
