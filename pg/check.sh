#!/bin/sh
# Every test for one Postgres version: pgrx's in-backend tests, then the isolation specs and TAP
# tests against an install built with injection points. Usage: ./check.sh 18 (or 17).
set -e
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
cargo pgrx test "pg$v"
cargo pgrx install --features "pg$v injection_points" --no-default-features --pg-config "$pc"
cargo pgrx start "pg$v"
make installcheck PG_CONFIG="$pc" PGPORT=${PGPORT:-288$v} PGHOST=localhost
