#!/usr/bin/env bash
# check.sh's guards against a suite that ran nothing: every check must fail on an empty input and
# pass on what a real run prints. Usage: (cd pg && ./test-check.sh)
set -e
. ./check.sh
t=$(mktemp -d) && trap 'rm -rf "$t"' EXIT
wrong=0
expect() { # <fails|passes> <check> <args...>
  local want=$1 got=fails; shift
  if ( "$@" ) > "$t/out" 2>&1; then got=passes; fi
  if [[ $got == "$want" ]]; then echo "ok     $want: $*"; else echo "WRONG  $got: $*"; cat "$t/out"; wrong=1; fi
}
fake_pg_config() { printf '#!/bin/sh\necho "%s"\n' "$2" > "$t/$1" && chmod +x "$t/$1"; } # <name> <configure>
lines() { local f=$t/$1; shift; printf '%s\n' "$@" > "$f"; } # <name> <line>...
fake_pg_config bare ""
fake_pg_config no-tap "'--enable-cassert' '--enable-injection-points'"
fake_pg_config no-injection "'--enable-cassert' '--enable-tap-tests'"
fake_pg_config both "'--enable-cassert' '--enable-injection-points' '--enable-tap-tests'"
mkdir "$t/no-tests"
: > "$t/empty"
lines pgrx-none 'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
lines pgrx 'test result: ok. 697 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' \
  'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
lines suites-none '# +++ isolation install-check in  +++' '1..0' '# All 0 tests passed.' \
  '# +++ tap install-check in  +++' 'Files=0, Tests=0,  0 wallclock secs' 'Result: NOTESTS'
lines no-tap-support '# +++ isolation install-check in  +++' '1..10' '# All 10 tests passed.' \
  'TAP tests not enabled. Try configuring with --enable-tap-tests'
lines suites '# +++ isolation install-check in  +++' 'ok 10        - vacuum   912 ms' '1..10' \
  '# All 10 tests passed.' '# +++ tap install-check in  +++' 't/045_partitions.pl ... ok' \
  'All tests successful.' 'Files=29, Tests=581, 401 wallclock secs' 'Result: PASS'

expect fails configured "$t/bare"
expect fails configured "$t/no-tap"
expect fails configured "$t/no-injection"
expect passes configured "$t/both"
expect fails discover "$t/no-tests"
expect passes discover .
expect fails pgrx_ran "$t/empty"
expect fails pgrx_ran "$t/pgrx-none"
expect passes pgrx_ran "$t/pgrx"
expect fails specs_ran "$t/empty" 0
expect fails specs_ran "$t/empty" 10
expect fails specs_ran "$t/suites-none" 0
expect fails specs_ran "$t/suites" 11
expect passes specs_ran "$t/suites" 10
expect fails taps_ran "$t/empty" 0
expect fails taps_ran "$t/empty" 29
expect fails taps_ran "$t/suites-none" 0
expect fails taps_ran "$t/no-tap-support" 29
expect fails taps_ran "$t/suites" 30
expect passes taps_ran "$t/suites" 29
exit "$wrong"
