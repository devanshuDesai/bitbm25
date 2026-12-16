#!/bin/sh
# Every test for one Postgres version: pgrx's in-backend tests, then the isolation specs and TAP
# tests against an install built with injection points. Usage: ./check.sh 18 (or 17).
# TAP files run four at a time (each makes its own clusters); PROVE_FLAGS= runs them one by one.
set -e
v=${1:-18}
export RUSTUP_HOME=/Volumes/ExternalData/XDG/rustup CARGO_HOME=/Volumes/ExternalData/XDG/cargo
export PATH=$CARGO_HOME/bin:$PATH PGRX_HOME=${PGRX_HOME:-/Volumes/ExternalData/XDG/pgrx}
export PERL5LIB=/Volumes/ExternalData/XDG/perl5/lib/perl5
pc=$(ls -d "$PGRX_HOME"/$v.*/pgrx-install/bin/pg_config)
cargo pgrx test "pg$v"
cargo pgrx install --features "pg$v injection_points" --no-default-features --pg-config "$pc"
cargo pgrx start "pg$v"
make installcheck PG_CONFIG="$pc" PGPORT=${PGPORT:-288$v} PGHOST=localhost PROVE_FLAGS="${PROVE_FLAGS--j4}"
