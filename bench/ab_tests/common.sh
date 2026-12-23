# Sourced by the A/B harness tests: a private bench lock and work directory, the stand-in cargo
# first on PATH, a pass/fail tally. The caller sets T (its name).
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(git -C "$HERE" rev-parse --show-toplevel)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/ab-test-$T.XXXXXX")
export BENCH_LOCK=$WORK/bench.lock AB_DIR=$WORK/ab AB_LOGS=$WORK/logs PATH=$HERE/fake:$PATH
unset BUILD_LOCK
FAILED=0
fail() {
	echo "FAIL $T: $*"
	FAILED=1
}
finish() {
	# a server a harness left behind under this test's directory (one this test started)
	if pgrep -f -- "-D $WORK/" >/dev/null; then
		fail "servers left running: $(pgrep -f -- "-D $WORK/" | tr '\n' ' ')"
		pkill -INT -f -- "-D $WORK/" || true
		sleep 2
	fi
	if [ "$FAILED" = 0 ]; then echo "PASS $T"; else echo "(work kept in $WORK)"; fi
	[ "$FAILED" = 1 ] || rm -rf "$WORK"
	exit "$FAILED"
}
# the git blob id of COMMIT's src/lib.rs: what a stand-in analysis build of it reports
blob() {
	git -C "$REPO" rev-parse "$1:src/lib.rs"
}
