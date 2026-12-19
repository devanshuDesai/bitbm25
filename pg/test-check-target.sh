#!/usr/bin/env bash
# check.sh connects only to the server pgrx runs for the version, wherever the environment points
# libpq. A copy of check.sh runs with a fake cargo and a stand-in for the suites: a Makefile whose
# installcheck asks, through libpq as pg_regress does, which server it reached. Each run exports
# PGHOSTADDR, PGSERVICE or PGPORT toward a decoy server or a port where none listens, or spells
# config.toml's base_port as TOML allows but a line-by-line reading misses. And check.sh refuses,
# before cargo runs, PGRX_PG_CONFIG_PATH (pgrx would test and install with another Postgres) and
# PGRX_TEST_SKIP (pgrx would skip its SQL tests and count them passed).
# Usage: (cd pg && ./test-check-target.sh <Postgres bin directory>)
set -u
bin=${1:?usage: ./test-check-target.sh <Postgres bin directory>}
here=$(cd "$(dirname "$0")" && pwd)
for x in $(compgen -e); do case $x in PG[A-Z]*) unset "$x" ;; esac; done # this test's own psql goes where it says
t=$(mktemp -d)
stop() {
  for d in "$t/pgrx/data-$v" "$t/decoy"; do "$bin/pg_ctl" -D "$d" -m immediate stop >/dev/null 2>&1; done
  /bin/rm -rf "$t"
}
trap stop EXIT
# pgrx's server for 18 is at config.toml's base_port + 18; the decoy holds that port on 127.0.0.1
base=29760 v=18
port=$((base + v)) bogus=$((base + v + 1))

mkdir -p "$t/pgrx/$v.0/pgrx-install/bin" "$t/cargo/bin" "$t/pg/specs" "$t/pg/t"
conf() { # <the base_port line>: pgrx's config.toml
  printf '%s\n\n[configs]\npg%s = "%s"\n' "$1" "$v" "$t/pgrx/$v.0/pgrx-install/bin/pg_config" > "$t/pgrx/config.toml"
}
cat > "$t/pgrx/$v.0/pgrx-install/bin/pg_config" <<'EOF'
#!/bin/sh
case $1 in --configure) echo "'--enable-injection-points' '--enable-tap-tests'" ;; *) echo "PostgreSQL (stand-in)" ;; esac
EOF
cat > "$t/cargo/bin/cargo" <<'EOF'
#!/bin/sh
# cargo pgrx test, install, start: the test starts the pgrx server itself; each call is logged
echo "$*" >> "$CARGO_HOME/calls"
[ "$2" = test ] && echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
exit 0
EOF
chmod +x "$t/pgrx/$v.0/pgrx-install/bin/pg_config" "$t/cargo/bin/cargo"
cp "$here/check.sh" "$t/pg/" && touch "$t/pg/specs/a.spec" "$t/pg/t/a.pl"
cat > "$t/pg/Makefile" <<'EOF'
# installcheck as PGXS runs it: the isolation runner reaches the server through libpq, in the
# environment make gives it (its command line's variables included)
installcheck:
	psql -X -At -d postgres -c 'SHOW cluster_name' > reached
	@echo '# +++ isolation install-check in  +++'; echo '# All 1 tests passed.'; echo 'Files=1, Tests=1'
EOF

# the pgrx server, in PGRX_HOME/data-<major> on a Unix socket in PGRX_HOME as `cargo pgrx start`
# makes it; the decoy on TCP
own=$t/pgrx/data-$v
for d in "$own" "$t/decoy"; do "$bin/initdb" -D "$d" -A trust --no-instructions >/dev/null || exit 1; done
"$bin/pg_ctl" -D "$own" -l "$t/own.log" -w -o "-p $port -c listen_addresses='' -k $t/pgrx -c cluster_name=own" start >/dev/null || exit 1
"$bin/pg_ctl" -D "$t/decoy" -l "$t/decoy.log" -w -o "-p $port -c listen_addresses=127.0.0.1 -k $t/decoy -c cluster_name=decoy" start >/dev/null || exit 1
printf '[decoy]\nhost=127.0.0.1\nport=%s\n' "$port" > "$t/pg_service.conf"

wrong=0
run() { # <VAR=value>...: exported to check.sh
  rm -f "$t/pg/reached"
  (cd "$t/pg" && env "$@" PGRX_HOME="$t/pgrx" CARGO_HOME="$t/cargo" RUSTUP_HOME="$t" PERL5LIB="$t" PATH="$bin:$PATH" ./check.sh "$v") > "$t/out" 2>&1
  local status=$? got what
  got=$(cat "$t/pg/reached" 2>/dev/null)
  what="${*:+$* }(config.toml: $(head -1 "$t/pgrx/config.toml"))"
  if [[ $status == 0 && $got == own ]]; then
    echo "ok     $what: reached the pgrx server only"
  else
    echo "WRONG  $what: check.sh exited $status, reached ${got:-no server}"; tail -3 "$t/out"; wrong=1
  fi
}
# every run exports PGPORT too, so the check.sh that honoured it never reaches pgrx's default port
conf "base_port = $base"
run PGHOSTADDR=127.0.0.1 PGPORT=$bogus
run PGSERVICE=decoy PGSERVICEFILE="$t/pg_service.conf" PGPORT=$bogus
run PGPORT=$bogus
# pgrx reads config.toml as TOML: digit separators, an indented key (the same port either way)
conf "base_port = ${base:0:2}_${base:2}" && run
conf "  base_port = $base" && run

refuses() { # <VAR=value>: exported to check.sh, which must stop, naming it, before cargo runs
  local var=${1%%=*}
  rm -f "$t/cargo/calls"
  (cd "$t/pg" && env "$1" PGRX_HOME="$t/pgrx" CARGO_HOME="$t/cargo" RUSTUP_HOME="$t" PERL5LIB="$t" PATH="$bin:$PATH" ./check.sh "$v") > "$t/out" 2>&1
  local status=$?
  if [[ $status != 0 && ! -e $t/cargo/calls ]] && grep -q "unset $var" "$t/out"; then
    echo "ok     $1: refused before cargo ran"
  else
    echo "WRONG  $1: check.sh exited $status, cargo ran: $(tr '\n' ';' < "$t/cargo/calls" 2>/dev/null)"; tail -3 "$t/out"; wrong=1
  fi
}
refuses PGRX_PG_CONFIG_PATH="$t/pgrx/$v.0/pgrx-install/bin/pg_config"
refuses PGRX_TEST_SKIP=1
exit "$wrong"
