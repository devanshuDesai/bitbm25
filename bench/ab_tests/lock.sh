#!/bin/sh
# Recheck 3 M7: a run holds one lock around the whole of it, builds and setup included, so no other
# timed run measures while this one builds (BENCH_LOCK, the directory lock) and no one else's build
# runs while it measures (BUILD_LOCK, when set, held by the harness itself). AB_LOCK_SCOPE=measure
# is the old behaviour, the lock taken only for the timed rounds. The stand-in cargo records, per
# build and per run of a bench binary, whether each lock is held then (fake/cargo, FAKE_CARGO_LOCKLOG).
T=lock
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
export FAKE_CARGO_LOCKLOG=$WORK/states AB_CASES="analyze|standard|en"
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG
echo "SELECT 1" >"$WORK/setup.sql"
echo "SELECT 1" >"$WORK/cases.txt"
: >"$FAKE_CARGO_LOCKLOG"

# WHAT PATTERN: the run recorded something, and every line it recorded matches PATTERN
check_states() {
	if [ ! -s "$FAKE_CARGO_LOCKLOG" ]; then
		fail "$1: no build or run recorded"
	else
		bad=$(grep -Ev -- "$2" "$FAKE_CARGO_LOCKLOG" | tr '\n' ';' || true)
		[ -z "$bad" ] || fail "$1: $bad (every line should match $2)"
	fi
	: >"$FAKE_CARGO_LOCKLOG"
}
# LOG: the bench lock was taken (and logged) before the first side's build was
taken_first() {
	took=$(grep -n '^# bench lock ' "$1" 2>/dev/null | head -1 | cut -d: -f1)
	built=$(grep -n '^# a=' "$1" 2>/dev/null | head -1 | cut -d: -f1)
	[ -n "$took" ] && [ -n "$built" ] && [ "$took" -lt "$built" ] || fail "$1: the lock is not logged before the first build (lock at line '$took', build at '$built')"
}
no_lock_left() {
	[ ! -e "$BENCH_LOCK" ] || fail "$1: the bench lock is still held after the run"
}

# the default: BENCH_LOCK held at every build and every run
"$REPO/bench/engine_ab/ab.sh" eng 1 a=$c1 b=$c2 >"$WORK/eng.out" 2>&1 || fail "engine run: $(tail -3 "$WORK/eng.out")"
check_states "engine, default scope" '^(build|run) bench=held '
taken_first "$(/bin/ls "$AB_LOGS"/ab-eng-*.log | head -1)"
no_lock_left engine
"$REPO/bench/analysis_ab/ab.sh" ana 1 a=$c1 b=$c2 >"$WORK/ana.out" 2>&1 || fail "analysis run: $(tail -3 "$WORK/ana.out")"
check_states "analysis, default scope" '^(build|run) bench=held '
no_lock_left analysis
AB_SETUP=$WORK/setup.sql AB_CASES=$WORK/cases.txt AB_PORT=29957 "$REPO/bench/pg_ab/ab.sh" pg 1 a=$c1 b=$c2 >"$WORK/pg.out" 2>&1 || fail "Postgres run: $(tail -3 "$WORK/pg.out")"
check_states "Postgres, default scope" '^build bench=held '
no_lock_left Postgres

# BUILD_LOCK, when set, is held around the whole run: at every build and at every timed run
export BUILD_LOCK=$WORK/build.lock FAKE_CARGO_BUILDLOCK=$WORK/build.lock
"$REPO/bench/engine_ab/ab.sh" engb 1 a=$c1 b=$c2 >"$WORK/engb.out" 2>&1 || fail "engine run under BUILD_LOCK: $(tail -3 "$WORK/engb.out")"
check_states "engine, BUILD_LOCK set" '^(build|run) bench=held build=held$'
"$REPO/bench/analysis_ab/ab.sh" anab 1 a=$c1 b=$c2 >"$WORK/anab.out" 2>&1 || fail "analysis run under BUILD_LOCK: $(tail -3 "$WORK/anab.out")"
check_states "analysis, BUILD_LOCK set" '^(build|run) bench=held build=held$'
# the old scope: neither lock around the builds, BENCH_LOCK around the timed rounds
AB_LOCK_SCOPE=measure "$REPO/bench/engine_ab/ab.sh" engm 1 a=$c1 b=$c2 >"$WORK/engm.out" 2>&1 || fail "engine run, scope measure: $(tail -3 "$WORK/engm.out")"
grep -q '^build bench=free ' "$FAKE_CARGO_LOCKLOG" && grep -q '^run bench=held ' "$FAKE_CARGO_LOCKLOG" || fail "scope measure: builds should run without BENCH_LOCK and timed runs with it: $(tr '\n' ';' <"$FAKE_CARGO_LOCKLOG")"
unset BUILD_LOCK FAKE_CARGO_BUILDLOCK

AB_LOCK_SCOPE=bogus "$REPO/bench/engine_ab/ab.sh" bad 1 a=$c1 b=$c2 >"$WORK/bad.out" 2>&1 && fail "an AB_LOCK_SCOPE of bogus was accepted"
grep -q "AB_LOCK_SCOPE is run or measure" "$WORK/bad.out" || fail "the refusal of a bogus AB_LOCK_SCOPE says nothing of it: $(tail -2 "$WORK/bad.out")"
finish
