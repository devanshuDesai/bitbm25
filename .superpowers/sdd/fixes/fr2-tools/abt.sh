#!/bin/sh
# abt.sh <log> <test>: runs one A/B harness test (bench/ab_tests) with the machine's environment
. "$(dirname "$0")/env.sh"
log=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
shift
cd "$W" || exit 1
{ echo "# $* at $(git rev-parse --short HEAD), harness: $(git status --short bench/ | tr '\n' ' ')"; "$W/bench/ab_tests/$1"; echo "rc=$?"; } >"$log" 2>&1
