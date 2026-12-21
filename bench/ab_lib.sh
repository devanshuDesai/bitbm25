# Sourced by the three A/B harnesses (engine_ab, analysis_ab, pg_ab): the locks that hold around a
# whole run, and the failure record that outlives the run directory. A harness sets, before it
# calls them: OUT (its log), REPO, BENCH_LOCK, and a function release (what its exit removes).

# check_lock_scope: AB_LOCK_SCOPE is `run` (the default) or `measure`; sets SCOPE.
#   run      the harness holds BENCH_LOCK from before its first build to its exit, and, when
#            BUILD_LOCK is set, holds that around the whole run too (hold_build_lock). No other
#            agent's timed run measures while this one builds, and none of their builds, which take
#            BUILD_LOCK, runs while this one measures: a performance decision rests on a run that
#            nothing else disturbed, builds and setup included (fixes-fr5's run-clean.sh).
#   measure  the old behaviour: builds and setup run without BENCH_LOCK, which is taken only for the
#            timed rounds. For tests that run harnesses at once, and for a run that must not wait
#            for another's timing before building. Its numbers carry no whole-run claim.
check_lock_scope() {
	SCOPE=${AB_LOCK_SCOPE:-run}
	case $SCOPE in
	run | measure) ;;
	*)
		echo "AB_LOCK_SCOPE is run or measure, not $SCOPE" >&2
		exit 2
		;;
	esac
}

# hold_build_lock "$0" "$@": under scope run with BUILD_LOCK set, runs the harness again under
# lockf(1) on BUILD_LOCK, held until it exits; the second run builds without taking the lock again
# (its BUILD_LOCK is empty, AB_BUILD_LOCK_HELD names the file). Call it before the run's first file.
hold_build_lock() {
	if [ "$SCOPE" = run ] && [ -n "${BUILD_LOCK:-}" ] && [ -z "${AB_BUILD_LOCK_HELD:-}" ]; then
		exec /usr/bin/lockf -k "$BUILD_LOCK" env AB_BUILD_LOCK_HELD="$BUILD_LOCK" BUILD_LOCK= "$@"
	fi
}

# take_bench_lock WHAT: waits for BENCH_LOCK (a directory, with owner.txt inside) and holds it
# until the run exits, when release runs.
take_bench_lock() {
	trap 'exit 130' INT TERM
	until mkdir "$BENCH_LOCK" 2>/dev/null; do sleep 5; done
	trap release EXIT
	echo "$1 ($REPO, pid $$) $(date)" >"$BENCH_LOCK/owner.txt"
	echo "# bench lock $BENCH_LOCK taken $(date), lock scope $SCOPE${AB_BUILD_LOCK_HELD:+, build lock $AB_BUILD_LOCK_HELD held around the whole run}" >>"$OUT"
}

# refuse MESSAGE [FILE]: ends the run with MESSAGE, which goes to standard error and the run log,
# with the last 40 lines of FILE (a build log, a server log: in the run directory, removed at exit)
# copied into the log first, and says where.
refuse() {
	echo "$1" >&2
	{
		printf '%s\n' "$1" | sed 's/^/# refused: /'
		if [ -n "${2:-}" ] && [ -f "$2" ]; then
			echo "# last 40 lines of ${2##*/}, kept here because its run directory is removed at exit:"
			tail -40 "$2" | sed 's/^/# | /'
		fi
	} >>"$OUT"
	echo "diagnostics kept in $OUT" >&2
	exit 1
}
