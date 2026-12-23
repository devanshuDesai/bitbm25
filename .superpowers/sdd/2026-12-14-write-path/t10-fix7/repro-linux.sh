#!/usr/bin/env bash
# Task 10 fix 7's and fix 8's timings on the Linux container (fix7-linux.md): VACUUM of t/052 main's m_b (dev builds),
# F3's admitted merge (release builds), and an index over the budget (release builds): 120 segments of which no two fit
# 8 MB, VACUUMed twice. Three revisions each, every run on a fresh copy of one snapshot. Public code only.
# fix 8's rule for over-vacuum2, the second VACUUM of the third, by the median: at most twice base's (43f277c), and no
# more than fix6's (5c5b94b) by more than their ranges. m_b and F3 keep fix7-linux.md's rules.
# Not as root (initdb refuses). No lock file and no load gate: nothing else may run meanwhile.
#
# REPO=<a clone or worktree of the repository that has the three revisions>
# ROOT=<an empty directory this script owns: builds, a private copy of Postgres, the snapshots; about 25 GB>
# PGC=<PG 18's pg_config, built with --enable-injection-points: the one check.sh 18 uses>
# CARGO_HOME, RUSTUP_HOME and PGRX_HOME as for check.sh.
#
# usage: repro-linux.sh build <rev> <name>   dev and release builds of <rev>, each revision in its own target directory
#        repro-linux.sh snapshots <name>     the three snapshots, made with that build (use base, the oldest)
#        repro-linux.sh series <n> <name>... n rounds of every build, the order reversed each round; raw lines on stdout
#        repro-linux.sh table < series.out   the median and the range of each build and VACUUM
set -euo pipefail
: "${ROOT:?}"
P=$ROOT/pg
PORT=29718
export PGHOST=$ROOT/sock PGPORT=$PORT PGUSER=postgres PGDATABASE=postgres
sql() { "$P/bin/psql" -X -v ON_ERROR_STOP=1 "$@"; }
start() { "$P/bin/pg_ctl" -D "$1" -l "$ROOT/server.log" -w start >/dev/null; }
stop() { "$P/bin/pg_ctl" -D "$1" -w stop >/dev/null; }

prefix() { # the private copy of Postgres
  : "${PGC:?}"
  [ -d "$P" ] || cp -a "$(dirname "$(dirname "$PGC")")" "$P"
  mkdir -p "$PGHOST"
}

put() { # <kind> <name>: that build's library and SQL into the private Postgres
  local pkg=$ROOT/pkg-$1-$2
  cp "$(find "$pkg" -name 'pg_bitbm25.so')" "$("$P/bin/pg_config" --pkglibdir)/"
  find "$pkg" \( -name 'pg_bitbm25*.sql' -o -name 'pg_bitbm25.control' \) -exec cp {} "$("$P/bin/pg_config" --sharedir)/extension/" \;
}

cluster() { # <dir> <settings>: a new cluster, started
  rm -rf "$1"; "$P/bin/initdb" -D "$1" -A trust -U postgres >"$ROOT/initdb.log"
  printf '%s\n' "port = $PORT" "listen_addresses = ''" "unix_socket_directories = '$PGHOST'" 'autovacuum = off' 'fsync = off' "$2" >>"$1/postgresql.conf"
  start "$1"
}

vacuum() { # <table> <setting>: one VACUUM; "<wall ms> <the backend's CPU ms>"
  sql -At <<SQL | awk -v hz="$(getconf CLK_TCK)" '/^C0/ {a=$2} /^C1/ {b=$2} /^Time/ {t=$2} END {printf "%.0f %.0f", t, (b-a)*1000/hz}'
SELECT pg_backend_pid() AS pid \gset
\setenv PID :pid
$2
\! awk '{print "C0", \$14 + \$15}' /proc/\$PID/stat
\timing on
VACUUM $1;
\timing off
\! awk '{print "C1", \$14 + \$15}' /proc/\$PID/stat
SQL
}

case $1 in
build)
  : "${REPO:?}"; prefix
  rev=$2; name=$3; src=$ROOT/src-$name
  rm -rf "$src"; mkdir -p "$src"
  git -C "$REPO" archive "$rev" | tar -x -C "$src"
  # cargo tells a path package's builds apart by its path in its workspace and its files' times, and an archive's files
  # have the commit's time: a target directory a revision and new times, so no build is taken for another's
  find "$src" -type f -exec touch {} +
  export CARGO_TARGET_DIR=$ROOT/target-$name
  cd "$src/pg"
  for kind in dev release; do
    out=$ROOT/pkg-$kind-$name; rm -rf "$out"
    if [ $kind = dev ]; then args=(--debug --features "pg18 injection_points" --no-default-features); else args=(); fi
    cargo pgrx package "${args[@]}" --pg-config "$PGC" --out-dir "$out" >"$ROOT/build-$kind-$name.log" 2>&1 || { tail -30 "$ROOT/build-$kind-$name.log"; exit 1; }
    grep -q "Compiling pg_bitbm25 .*$src" "$ROOT/build-$kind-$name.log" || { echo "$kind $name: not compiled from $src"; exit 1; }
    echo "$kind $name: $(git -C "$REPO" rev-parse --short "$rev") $(sha256sum "$(find "$out" -name pg_bitbm25.so)" | cut -c1-16)"
  done
  ;;
snapshots)
  put dev "$2"
  cluster "$ROOT/base-mb" "shared_preload_libraries = 'injection_points'"
  sql -q <<'SQL'
CREATE EXTENSION pg_bitbm25;
CREATE TABLE m (id bigserial, grp int, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off, vacuum_index_cleanup = on);
INSERT INTO m (grp, body) SELECT i % 8, 'w' || (i % 50) || ' x' || i FROM generate_series(1, 1600) i;
CREATE INDEX m_b ON m USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false);
SQL
  fill() { sql -q -c "DO \$\$ DECLARE r int; BEGIN FOR r IN $2 .. $3 LOOP INSERT INTO m (grp, body) SELECT $1, bitbm25.test_entropy_text($1 * 1000000 + r * 40 + k, CASE WHEN k = 32 THEN 76000 ELSE 2000 END) FROM generate_series(0, 32) k; COMMIT; END LOOP; END \$\$"; }
  for g in 0 1 2 3 4 5 6 7; do fill $g 1 18; done
  for g in 0 1 2 3; do fill $g 101 102; done
  echo "m_b: $(sql -At -c "SELECT count(*) || ' segments, ' || sum(bytes) || ' bytes' FROM bitbm25.test_manifest('m_b'::regclass)")"
  stop "$ROOT/base-mb"
  put release "$2"
  cluster "$ROOT/base-f3" $'shared_buffers = 256MB\nmaintenance_work_mem = 1GB\nmax_parallel_maintenance_workers = 0'
  sql -q <<'SQL'
CREATE EXTENSION pg_bitbm25;
CREATE TABLE t (id bigserial, body text) WITH (autovacuum_enabled = off, vacuum_index_cleanup = on, vacuum_truncate = off);
CREATE INDEX t_b ON t USING bitbm25 (body);
SQL
  for b in $(seq 0 24); do
    sql -q -c "INSERT INTO t (body) SELECT (SELECT string_agg('w' || floor(power(50000, (abs(hashint8(i * 64 + j)) % 1000000) / 1e6))::int, ' ') FROM generate_series(1, 30) j WHERE i > 0) FROM generate_series($b * 40000 + 1, ($b + 1) * 40000) i"
  done
  echo "t_b: $(sql -At -c "SELECT count(*) || ' rows, ' || bitbm25.segment_count('t_b'::regclass) || ' segments' FROM t")"
  stop "$ROOT/base-f3"
  cluster "$ROOT/base-over" $'shared_buffers = 512MB\nmaintenance_work_mem = 8MB\nmax_parallel_maintenance_workers = 0'
  sql -q <<'SQL'
CREATE EXTENSION pg_bitbm25;
CREATE TABLE o (id bigserial, body text) WITH (autovacuum_enabled = off, vacuum_index_cleanup = on, vacuum_truncate = off);
CREATE INDEX o_b ON o USING bitbm25 (body) WITH (max_mutable_segment_size = 524288);
SQL
  # about a segment a statement: 4,000 rows of ten terms no other row has
  for b in $(seq 1 120); do
    sql -q -c "INSERT INTO o (body) SELECT (SELECT string_agg(substr(md5(i || '.' || j), 1, 12), ' ') FROM generate_series(1, 10) j WHERE i > 0) FROM generate_series($b * 4000 + 1, ($b + 1) * 4000) i"
  done
  n=$(sql -At -c "SELECT bitbm25.segment_count('o_b'::regclass)")
  echo "o_b: $n segments, $(sql -At -c "SELECT pg_relation_size('o_b')") bytes"
  [ "$n" -ge 100 ] || { echo "o_b has under 100 segments"; exit 1; }
  stop "$ROOT/base-over"
  ;;
series)
  n=$2; shift 2; order=("$@")
  for i in $(seq 1 "$n"); do
    for name in "${order[@]}"; do
      put dev "$name"; rm -rf "$ROOT/data"; cp -a "$ROOT/base-mb" "$ROOT/data"; start "$ROOT/data"
      sql -q -c CHECKPOINT; sync
      for k in 1 2; do # the second VACUUM finds what the first left
        t=$(vacuum m "SET maintenance_work_mem = '64MB';")
        echo "mb-vacuum$k $name $i $t segments=$(sql -At -c "SELECT count(*) FROM bitbm25.test_manifest('m_b'::regclass)")"
      done
      stop "$ROOT/data"
      put release "$name"; rm -rf "$ROOT/data"; cp -a "$ROOT/base-f3" "$ROOT/data"; start "$ROOT/data"
      before=$(sql -At -c "SELECT count(*) FROM t WHERE body ==> 'w7'")
      sql -q -c CHECKPOINT; sync
      t=$(vacuum t "")
      after=$(sql -At -c "SELECT count(*) FROM t WHERE body ==> 'w7'")
      sql -At -c "SELECT bitbm25.verify('t_b'::regclass)" >/dev/null
      [ "$before" = "$after" ] || { echo "f3 $name $i: w7 matched $before rows before, $after after"; exit 1; }
      echo "f3 $name $i $t segments=$(sql -At -c "SELECT bitbm25.segment_count('t_b'::regclass)") w7=$after"
      stop "$ROOT/data"
      rm -rf "$ROOT/data"; cp -a "$ROOT/base-over" "$ROOT/data"; start "$ROOT/data"
      sql -q -c CHECKPOINT; sync
      for k in 1 2; do
        t=$(vacuum o "")
        n=$(sql -At -c "SELECT bitbm25.segment_count('o_b'::regclass)")
        echo "over-vacuum$k $name $i $t segments=$n"
        [ "$n" -ge 100 ] || { echo "over $name $i: only $n segments are left, so this times no index over the budget"; exit 1; }
      done
      stop "$ROOT/data"
    done
    rev=(); for ((j = ${#order[@]} - 1; j >= 0; j--)); do rev+=("${order[j]}"); done; order=("${rev[@]}")
  done
  ;;
table)
  python3 -c '
import sys, statistics as st
rows = {}
for l in sys.stdin:
    w = l.split()
    if len(w) >= 6 and w[0] in ("mb-vacuum1", "mb-vacuum2", "f3", "over-vacuum1", "over-vacuum2"): rows.setdefault((w[0], w[1]), []).append((int(w[3]), int(w[4]), w[5]))
print(f"{str():22}{str():9}  n  wall ms median (range)      CPU ms median (range)       segments after")
for (what, name), r in sorted(rows.items()):
    f = lambda i: f"{st.median(x[i] for x in r):.0f} ({min(x[i] for x in r)}-{max(x[i] for x in r)})"
    print(f"{what:22}{name:9}{len(r):3}  {f(0):27} {f(1):27} {sorted({x[2] for x in r})}")'
  ;;
*) sed -n 2,20p "$0"; exit 2 ;;
esac
