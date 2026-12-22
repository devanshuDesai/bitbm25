#!/usr/bin/env bash
# Every test for one Postgres version: pgrx's in-backend tests, then the isolation specs and TAP
# tests against an install built with injection points. Usage: ./check.sh 18 (or 17).
# TAP files run four at a time (each makes its own clusters); PROVE_FLAGS= runs them one by one.
set -e

# A suite with nothing to run still passes, so check.sh counts the tests it should run and reads
# each suite's summary for the number it ran. test-check.sh feeds every check an empty input.
fail() { echo "check.sh: $*" >&2; exit 1; }
files() { local n=0 f; for f in "$@"; do [[ -e $f ]] && n=$((n + 1)); done; echo "$n"; }
# Without these flags the specs can't load injection_points, and PGXS skips t/ and passes.
configured() { # <pg_config>
  local c; c=$("$1" --configure)
  [[ $c == *"'--enable-injection-points'"* ]] || fail "$1 was configured without --enable-injection-points"
  [[ $c == *"'--enable-tap-tests'"* ]] || fail "$1 was configured without --enable-tap-tests"
  echo "check.sh: $("$1" --version), with injection points and TAP tests"
}
discover() { # <pg dir>: sets specs and taps
  specs=$(files "$1"/specs/*.spec) taps=$(files "$1"/t/*.pl)
  echo "check.sh: found $specs isolation specs and $taps TAP files"
  (( specs > 0 && taps > 0 )) || fail "nothing to run in $1/specs or $1/t"
}
pgrx_ran() { # <log>: libtest's "test result: ok. N passed", summed over the test binaries
  local n; n=$(awk 'match($0, /test result: ok\. [0-9]+ passed/) {
    split(substr($0, RSTART, RLENGTH), w, " "); n += w[4] } END { print n + 0 }' "$1")
  echo "check.sh: pgrx ran $n tests"
  (( n > 0 )) || fail "pgrx ran no tests"
}
specs_ran() { # <log> <specs found>: pg_isolation_regress's "# All N tests passed."
  local n; n=$(awk '/^# [+][+][+] / { iso = /isolation/ }
    iso && /^# All [0-9]+ tests passed\./ { n = $3 } END { print n + 0 }' "$1")
  echo "check.sh: isolation ran $n of $2 specs"
  (( n > 0 && n == $2 )) || fail "isolation ran $n specs, not $2"
}
taps_ran() { # <log> <TAP files found>: prove's "Files=N,"
  local n; n=$(awk '/^Files=[0-9]+,/ { split($0, w, /[=,]/); n = w[2] } END { print n + 0 }' "$1")
  echo "check.sh: TAP ran $n of $2 files"
  (( n > 0 && n == $2 )) || fail "TAP ran $n files, not $2"
}
[[ ${BASH_SOURCE[0]} == "$0" ]] || return 0 # sourced by test-check.sh for the checks alone

v=${1:-18}
# Paths come from the environment. This laptop's layout fills in a variable only when it is unset
# and the path exists; PGRX_HOME otherwise falls back to pgrx's own default, ~/.pgrx.
for d in RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup CARGO_HOME=/Volumes/ExternalData/XDG/cargo \
  PGRX_HOME=/Volumes/ExternalData/XDG/pgrx PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5; do
  eval "[ -n \"\${${d%%=*}:-}\" ]" || [ ! -e "${d#*=}" ] || export "${d%%=*}=${d#*=}"
done
[ -z "${CARGO_HOME:-}" ] || export PATH=$CARGO_HOME/bin:$PATH
export PGRX_HOME=${PGRX_HOME:-$HOME/.pgrx}
pc=$(ls -d "$PGRX_HOME"/$v.*/pgrx-install/bin/pg_config)
configured "$pc"
discover .
logs=check_logs && rm -rf "$logs" && mkdir "$logs"
set -o pipefail # tee keeps a copy of each suite's output; the suite's exit status still counts
# The lib test binary is the harness process, not a backend: it must link with no Postgres symbol.
# Linux refuses an unresolved one at link time; macOS's dynamic_lookup (.cargo/config.toml) would
# defer it to a crash, so here it links once without that flag, in a target dir of its own.
if [[ $(uname) == Darwin ]]; then
  RUSTFLAGS= CARGO_TARGET_DIR=target/link-check cargo test --lib --no-run --no-default-features --features "pg$v pg_test"
fi
cargo pgrx test "pg$v" 2>&1 | tee "$logs/pgrx.log"
pgrx_ran "$logs/pgrx.log"
cargo pgrx install --features "pg$v injection_points" --no-default-features --pg-config "$pc"
# docs/upgrading.md's procedure: a server that ran an earlier install restarts, so no backend keeps
# the build it loaded before (whose writers would make this build refuse its own: restart-required)
cargo pgrx stop "pg$v"
cargo pgrx start "pg$v"
make installcheck PG_CONFIG="$pc" PGPORT=${PGPORT:-288$v} PGHOST=localhost PROVE_FLAGS="${PROVE_FLAGS--j4}" 2>&1 | tee "$logs/installcheck.log"
specs_ran "$logs/installcheck.log" "$specs"
taps_ran "$logs/installcheck.log" "$taps"
