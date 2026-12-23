#!/bin/sh
# fr6-bisect.sh LABEL ROUNDS COMMIT...: fixes-fr6 phase 2, one same-path bisect: with the build lock
# held around the whole run, fr6-benchbin.sh builds each COMMIT's bench binary at one path, then
# fr6-benchrun.py runs them alternately for ROUNDS rounds on fr6-bisect-cases.txt (or FR6_BISECT_CASES).
# FR6_AA=1 runs a byte-identical copy of each binary beside it (the A/A of a same-path floor).
# Log: logs/fr6-p2f-bisect-LABEL-<time>.log (FR6_TAG replaces p2f); FR6_D, the exp folder (fr6-env.sh)
T=$(cd "$(dirname "$0")" && pwd)
. $T/fr6-env.sh
L=${1:?label}; N=${2:?rounds}; shift 2
OUT=$X/logs/fr6-${FR6_TAG:-p2f}-bisect-$L-$(date +%Y%m%d-%H%M%S).log
room
/usr/bin/lockf -k $FR6_BUILD_LOCK sh -c '
	T=$1; OUT=$2; N=$3; D=$4; shift 4
	echo "# same-path bisect: $* ($(date))" >> $OUT
	# FR6_NOBUILD=1: run the binaries an earlier run built (benchbin/bin-<sha>) as they are
	[ "${FR6_NOBUILD:-}" = 1 ] || sh $T/fr6-benchbin.sh "$@" >> $OUT 2>&1 || exit 1
	bins=; for c in "$@"; do
		b=$D/benchbin/bin-$(git -C /Volumes/ExternalData/exp/bitbm25-fixes rev-parse --short "$c^{commit}")
		bins="$bins $b"
		# FR6_AA=1: each binary twice, the second a byte-identical copy, for an A/A beside each A/B
		if [ "${FR6_AA:-}" = 1 ]; then /bin/cp $b $b-aa; cmp $b $b-aa && bins="$bins $b-aa"; fi
	done
	echo "# load at start: $(uptime)" >> $OUT
	python3 $T/fr6-benchrun.py $N ${FR6_BISECT_CASES:-$T/fr6-bisect-cases.txt} $bins >> $OUT 2>&1
	echo "# load at end: $(uptime)" >> $OUT
' sh $T $OUT $N $D "$@"
echo "bisect $L rc=$? $OUT"
