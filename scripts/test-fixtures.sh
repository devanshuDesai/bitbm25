#!/usr/bin/env bash
# The fixture scripts remove only the container they started, connect only where their URL says, and
# write only to the container they started. Each runs from a copy against a fake docker that already
# holds another container under the name the scripts once used: first as usual, then with its own
# container failing to start (its port taken), then with its URL reaching a proxy that answers every
# database name from its own, each with PGHOSTADDR and PGSERVICE exported toward another server. Its
# Python script runs with a psycopg that records the PG variables libpq would read at the connection
# and the statements it runs. Then each runs with the real psycopg (uv's cache, offline) and its URL
# reaching a real server that isn't its container, as with a remote Docker daemon or another server
# on the port: that server, which holds the tables the Lead script drops and both extensions, must be
# left as it was. Needs no Docker. Usage: scripts/test-fixtures.sh <Postgres 18 bin directory>
set -u
bin=${1:?usage: scripts/test-fixtures.sh <Postgres 18 bin directory>}
here=$(cd "$(dirname "$0")" && pwd)
for x in $(compgen -e); do case $x in PG[A-Z]*) unset "$x" ;; esac; done # this test's own psql goes where it says
t=$(mktemp -d)
stop() {
  "$bin/pg_ctl" -D "$t/other" -m immediate stop >/dev/null 2>&1
  /bin/rm -rf "$t"
}
trap stop EXIT
mkdir -p "$t/bin" "$t/fakeuv" "$t/repo/scripts" "$t/repo/fixtures/tin-analysis" "$t/repo/fixtures/pdb-analysis"
cp "$here"/lead-fixtures.sh "$here"/lead_fixtures.py "$here"/pdb-fixtures.sh "$here"/pdb_fixtures.py "$t/repo/scripts/"
printf 'aa bb\n' > "$t/repo/fixtures/tin-analysis/corpus.txt"
printf 'aa bb\n' > "$t/repo/fixtures/pdb-analysis/corpus.txt"
printf 'case\tparadedb\nw\tpdb.whitespace\n' > "$t/repo/fixtures/pdb-analysis/cases.tsv"
# containers are "<id> <name>" lines in $FAKE_STATE, ours with ids "ours<n>"; the databases made in
# them through docker exec are lines in $FAKE_DBS
cat > "$t/bin/docker" <<'FAKE'
#!/usr/bin/env bash
cmd=$1; shift
case $cmd in
create|run)
  name=-
  while [[ $1 == -* ]]; do
    case $1 in --name) name=$2; shift 2 ;; -d) shift ;; *) shift 2 ;; esac
  done
  if [[ $name != - ]] && grep -q " $name\$" "$FAKE_STATE"; then echo "Conflict: the name $name is in use" >&2; exit 125; fi
  id=ours$RANDOM && echo "$id $name" >> "$FAKE_STATE"
  if [[ $cmd == run && -n $FAKE_START_FAIL ]]; then echo "port is already allocated" >&2; exit 125; fi
  echo "$id" ;;
start) if [[ -n $FAKE_START_FAIL ]]; then echo "port is already allocated" >&2; exit 1; fi ;;
exec)
  shift # the container
  case $1 in
  createdb) echo "${@: -1}" >> "$FAKE_DBS" ;;
  psql) while [[ $1 != -d ]]; do shift; done; grep -qx -- "$2" "$FAKE_DBS" ;;
  esac ;;
rm)
  [[ $1 == -f ]] && shift
  for x in "$@"; do
    grep -v -e "^$x " -e " $x\$" "$FAKE_STATE" > "$FAKE_STATE.new"; mv "$FAKE_STATE.new" "$FAKE_STATE"
  done ;;
*) echo "fake docker: unexpected docker $cmd $*" >&2; exit 2 ;;
esac
FAKE
printf '#!/bin/sh\n' > "$t/bin/sleep"
# uv run ... python -I <script> <args>: the script, with the recording psycopg
cat > "$t/fakeuv/uv" <<'FAKE'
#!/usr/bin/env bash
while [[ $1 != python ]]; do shift; done
shift && [[ $1 == -I ]] && shift
PYTHONPATH=$FAKE_PSYCOPG exec python3 "$@"
FAKE
chmod +x "$t/bin/docker" "$t/bin/sleep" "$t/fakeuv/uv"
# the recording psycopg: FAKE_TARGET container (the databases docker exec made) or proxy (every
# name, answered from its database postgres); the first statement past the identity read exits 0,
# since the script's work starts there
mkdir -p "$t/psycopg/psycopg"
cat > "$t/psycopg/psycopg/__init__.py" <<'FAKE'
import os, sys, time
from . import conninfo, pq
time.sleep = lambda s: None  # the scripts' waits, at once
class Error(Exception):
    pass
class OperationalError(Error):
    pass
class Conn:
    def __init__(self, db):
        self.db = db
    def execute(self, sql, params=None):
        with open(os.environ["FAKE_RAN"], "a") as f:
            f.write(" ".join(sql.split()) + "\n")
        if sql == "SELECT pg_catalog.current_database()":
            return self
        sys.exit(0)
    def fetchone(self):
        return (self.db,)
def connect(url, **kwargs):
    with open(os.environ["FAKE_SEEN"], "w") as f:
        f.write(" ".join(sorted(k for k in os.environ if k.startswith("PG"))))
    if os.environ["FAKE_TARGET"] == "proxy":
        return Conn("postgres")
    db = conninfo.conninfo_to_dict(url)["dbname"]
    with open(os.environ["FAKE_DBS"]) as f:
        if db not in f.read().split():
            raise OperationalError(f'database "{db}" does not exist')
    return Conn(db)
FAKE
cat > "$t/psycopg/psycopg/conninfo.py" <<'FAKE'
from urllib.parse import urlsplit
def conninfo_to_dict(url):
    u = urlsplit(url)
    return {"host": u.hostname, "port": str(u.port), "dbname": u.path.lstrip("/")}
FAKE
cat > "$t/psycopg/psycopg/pq.py" <<'FAKE'
class Ping:
    OK = 0
class PGconn:
    @staticmethod
    def ping(conninfo):
        return Ping.OK
FAKE

wrong=0
check() { # <script> <the name it once used> <start fails: "" or 1> <target: container or proxy>
  local what="$1${3:+, its container failing to start}" status bad=0 said="removed its own container and no other"
  [[ $4 == proxy ]] && what+=", its URL reaching a proxy"
  echo "theirs $2" > "$t/state"
  : > "$t/dbs"; : > "$t/ran"; rm -f "$t/seen"
  FAKE_STATE=$t/state FAKE_DBS=$t/dbs FAKE_RAN=$t/ran FAKE_START_FAIL=$3 FAKE_TARGET=$4 FAKE_PSYCOPG=$t/psycopg FAKE_SEEN=$t/seen \
    PATH="$t/fakeuv:$t/bin:$PATH" PGHOSTADDR=192.0.2.1 PGSERVICE=elsewhere bash "$t/repo/scripts/$1" > "$t/out" 2>&1
  status=$?
  local work; work=$(grep -v '^SELECT pg_catalog.current_database()$' "$t/ran")
  grep -q '^theirs ' "$t/state" || { echo "WRONG  $what: removed the container named $2, which it didn't start"; bad=1; }
  grep -q '^ours' "$t/state" && { echo "WRONG  $what: left its own container behind"; bad=1; }
  if [[ -z $3 && $4 == container ]]; then
    said+=", connected by its URL alone, and worked in the database it made there"
    [[ $status != 0 ]] && { echo "WRONG  $what: failed"; tail -3 "$t/out"; bad=1; }
    [[ -e $t/seen ]] || { echo "WRONG  $what: never connected"; bad=1; }
    [[ -n $work ]] || { echo "WRONG  $what: never started its work"; bad=1; }
  fi
  if [[ $4 == proxy ]]; then
    said+=", and refused the proxy before writing: $(tail -1 "$t/out")"
    [[ $status == 0 ]] && { echo "WRONG  $what: succeeded"; bad=1; }
    [[ -n $work ]] && { echo "WRONG  $what: ran $(head -1 <<< "$work") on a server that isn't its container"; bad=1; }
  fi
  [[ -n $3 && $status == 0 ]] && { echo "WRONG  $what: succeeded"; bad=1; }
  [[ -s $t/seen ]] && { echo "WRONG  $what: libpq would have read $(cat "$t/seen")"; bad=1; }
  if (( bad )); then wrong=1; else echo "ok     $what: $said"; fi
}
check lead-fixtures.sh bitbm25-lead-fixtures "" container
check lead-fixtures.sh bitbm25-lead-fixtures 1 container
check lead-fixtures.sh bitbm25-lead-fixtures "" proxy
check pdb-fixtures.sh bitbm25-pdb-fixtures "" container
check pdb-fixtures.sh bitbm25-pdb-fixtures 1 container
check pdb-fixtures.sh bitbm25-pdb-fixtures "" proxy

# the real server that isn't the container: the Lead script's tables in its database postgres, and
# stand-ins for both extensions (tin with the tokenize the Lead script calls first)
oport=29791
"$bin/initdb" -D "$t/other" -U postgres -A trust -E UTF8 --locale=C --no-instructions > /dev/null || exit 1
mkdir -p "$t/ext/extension"
for e in tin pg_search; do printf "default_version = '1.0'\nrelocatable = false\n" > "$t/ext/extension/$e.control"; done
echo 'CREATE SCHEMA tin; CREATE FUNCTION tin.tokenize(t text, tokenizer text) RETURNS SETOF text LANGUAGE sql AS $$ SELECT pg_catalog.unnest(pg_catalog.string_to_array(t, '"' '"')) $$;' > "$t/ext/extension/tin--1.0.sql"
echo 'SELECT 1;' > "$t/ext/extension/pg_search--1.0.sql"
echo "extension_control_path = '$t/ext:\$system'" >> "$t/other/postgresql.conf"
"$bin/pg_ctl" -D "$t/other" -l "$t/other.log" -w -o "-p $oport -c listen_addresses=127.0.0.1 -k $t" start > /dev/null || exit 1
other() { "$bin/psql" -X -At -h "$t" -p "$oport" -U postgres -d postgres -c "$1"; }
other "CREATE TABLE probe (id int); INSERT INTO probe VALUES (42); CREATE TABLE m (id int); INSERT INTO m VALUES (42)" > /dev/null || exit 1
state() {
  other "SELECT (SELECT pg_catalog.string_agg(id::text, ',') FROM probe), (SELECT pg_catalog.string_agg(id::text, ',') FROM m),
    (SELECT pg_catalog.string_agg(extname, ',' ORDER BY extname) FROM pg_extension), (SELECT pg_catalog.string_agg(datname, ',' ORDER BY datname) FROM pg_database)" 2>&1
}
before=$(state)
real() { # <script>
  local what="$1, its URL reaching a real server that isn't its container" status after
  echo "theirs -" > "$t/state"; : > "$t/dbs"
  FAKE_STATE=$t/state FAKE_DBS=$t/dbs LEAD_PORT=$oport PDB_PORT=$oport UV_OFFLINE=1 PATH="$t/bin:$PATH" bash "$t/repo/scripts/$1" > "$t/out" 2>&1
  status=$?
  after=$(state)
  if [[ $status != 0 && $after == "$before" ]]; then
    echo "ok     $what: refused before writing, the server left as it was: $(tail -1 "$t/out")"
  else
    echo "WRONG  $what: exited $status, the server went from ($before) to ($after)"; tail -3 "$t/out"; wrong=1
  fi
}
real lead-fixtures.sh
real pdb-fixtures.sh
exit $wrong
