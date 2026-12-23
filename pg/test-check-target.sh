#!/usr/bin/env bash
# check.sh connects only to the server pgrx runs for the version, wherever the environment points
# libpq. A copy of check.sh runs with a fake cargo and a stand-in for the suites: a Makefile whose
# installcheck asks, through libpq as pg_regress does, which server it reached. Each run exports
# PGHOSTADDR, PGSERVICE or PGPORT toward a decoy server or a port where none listens, or spells
# config.toml's base_port as TOML allows but a line-by-line reading misses. And check.sh refuses,
# before cargo builds anything, PGRX_PG_CONFIG_PATH (pgrx would test and install with another
# Postgres), PGRX_TEST_SKIP (pgrx would skip its SQL tests and count them passed), and a config.toml
# that registers another pg_config for the version than the one check.sh validated (as `cargo pgrx
# init --pg18 <another pg_config>` leaves it), as the real cargo-pgrx reads it. Last, what check.sh
# gives the suites: TAP files four at a time unless PROVE_FLAGS is set, and on macOS the lib tests
# linked once without .cargo/config.toml's dynamic_lookup before pgrx runs them; and that the server
# restarts after the install, so no backend of an earlier build is left in it.
# Usage: (cd pg && ./test-check-target.sh <Postgres bin directory>), with cargo-pgrx on PATH
set -u
bin=${1:?usage: ./test-check-target.sh <Postgres bin directory>}
pgrx=$(command -v cargo-pgrx) || { echo "test-check-target.sh: cargo-pgrx is not on PATH" >&2; exit 1; }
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

# check.sh validates the pgrx home's own install (the glob below); another is a second Postgres 18
own_pc=$t/pgrx/$v.0/pgrx-install/bin/pg_config other_pc=$t/other/bin/pg_config
mkdir -p "${own_pc%/*}" "${other_pc%/*}" "$t/cargo/bin" "$t/pg/specs" "$t/pg/t"
conf() { # <the base_port line> [the pg_config registered for the version]: pgrx's config.toml
  printf '%s\n\n[configs]\npg%s = "%s"\n' "$1" "$v" "${2:-$own_pc}" > "$t/pgrx/config.toml"
}
cat > "$own_pc" <<EOF
#!/bin/sh
case \$1 in --configure) echo "'--enable-injection-points' '--enable-tap-tests'" ;; *) echo "PostgreSQL $v.0" ;; esac
EOF
cp "$own_pc" "$other_pc"
{
  echo '#!/bin/sh'
  echo "# cargo pgrx info: pgrx's own answer, from PGRX_HOME's config.toml"
  echo "[ \"\$1 \$2\" = 'pgrx info' ] && exec '$pgrx' \"\$@\""
  cat <<'EOF'
# cargo pgrx test, install, start: the test starts the pgrx server itself; each call is logged
echo "${RUSTFLAGS+RUSTFLAGS=$RUSTFLAGS }$*" >> "$CARGO_HOME/calls"
[ "$2" = test ] && echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
exit 0
EOF
} > "$t/cargo/bin/cargo"
chmod +x "$own_pc" "$other_pc" "$t/cargo/bin/cargo"
cp "$here/check.sh" "$t/pg/" && touch "$t/pg/specs/a.spec" "$t/pg/t/a.pl"
cat > "$t/pg/Makefile" <<'EOF'
# installcheck as PGXS runs it: the isolation runner reaches the server through libpq, in the
# environment make gives it (its command line's variables included)
installcheck:
	psql -X -At -d postgres -c 'SHOW cluster_name' > reached
	echo '$(PROVE_FLAGS)' > prove_flags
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

got() { # <what> <got> <want>
  if [[ $2 == "$3" ]]; then echo "ok     $1: '$2'"; else echo "WRONG  $1: '$2', not '$3'"; wrong=1; fi
}
rm -f "$t/cargo/calls"; run PGPORT=$bogus
got 'prove flags by default' "$(cat "$t/pg/prove_flags")" -j4
if [[ $(uname) == Darwin ]]; then
  got "cargo's first call" "$(head -1 "$t/cargo/calls")" "RUSTFLAGS= test --lib --no-run --no-default-features --features pg$v pg_test"
fi
got "cargo's last calls" "$(tail -2 "$t/cargo/calls" | tr '\n' ';')" "pgrx stop pg$v;pgrx start pg$v;"
run PROVE_FLAGS= PGPORT=$bogus
got 'prove flags with PROVE_FLAGS=' "$(cat "$t/pg/prove_flags")" ''
run PROVE_FLAGS=-j2 PGPORT=$bogus
got 'prove flags with PROVE_FLAGS=-j2' "$(cat "$t/pg/prove_flags")" -j2

refuses() { # <VAR=value, or ''> <text>...: check.sh, with VAR exported, must stop before cargo builds
  # or starts anything, printing each <text>
  local set=$1 text missing='' what; shift
  what=${set:-"config.toml's pg$v = $(sed -n "s/^pg$v = //p" "$t/pgrx/config.toml")"}
  rm -f "$t/cargo/calls"
  (cd "$t/pg" && env ${set:+"$set"} PGRX_HOME="$t/pgrx" CARGO_HOME="$t/cargo" RUSTUP_HOME="$t" PERL5LIB="$t" PATH="$bin:$PATH" ./check.sh "$v") > "$t/out" 2>&1
  local status=$?
  for text; do grep -qF -- "$text" "$t/out" || missing+=" '$text'"; done
  if [[ $status != 0 && ! -e $t/cargo/calls && -z $missing ]]; then
    echo "ok     $what: refused before cargo built anything"
  else
    echo "WRONG  $what: check.sh exited $status, cargo ran: $(tr '\n' ';' < "$t/cargo/calls" 2>/dev/null)${missing:+; it never printed$missing}"; tail -3 "$t/out"; wrong=1
  fi
}
refuses PGRX_PG_CONFIG_PATH="$own_pc" "unset PGRX_PG_CONFIG_PATH"
refuses PGRX_TEST_SKIP=1 "unset PGRX_TEST_SKIP"
# the pgrx home's config.toml registers another Postgres 18: the refusal names both
conf "base_port = $base" "$other_pc" && refuses '' "$other_pc" "$own_pc"
exit "$wrong"
