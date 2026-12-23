#!/bin/sh
# benchlock.sh CMD...: CMD under the machine's bench lock, taken as bench/pg_ab/ab.sh takes it.
# The lock is a directory (mkdir, then owner.txt; released with rm owner.txt, rmdir): never pass
# its path to lockf, touch or open, which leave a plain file that no mkdir can ever take.
L=${BENCH_LOCK:-/Volumes/ExternalData/bench.lock}
until mkdir "$L" 2>/dev/null; do
	[ -d "$L" ] || { echo "benchlock: $L is not a directory; refusing to wait on it" >&2; exit 2; }
	sleep 5
done
trap '/bin/rm -f "$L/owner.txt"; rmdir "$L" 2>/dev/null || true' EXIT
trap 'exit 130' INT TERM
echo "fixes-fr2 benchlock.sh (pid $$) $(date): $*" >"$L/owner.txt"
"$@"
