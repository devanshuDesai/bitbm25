#!/usr/bin/env bash
# Regenerates fixtures/tin-analysis/{unicode,whitespace}.jsonl: the terms PlanetScale's Lead (the
# open-source, TIN-compatible extension; AGPL, run here and never copied) gives each line of
# fixtures/tin-analysis/corpus.txt, under TIN's default options and under tokenizer 'whitespace'.
# These define "TIN's default analysis" for the engine contract. Needs Docker.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
image=${LEAD_IMAGE:-planetscale/lead:1.0.6-pg18}
port=${LEAD_PORT:-55432}
# the container this run creates, removed by its id however the script ends (start included)
id=$(docker create -p "127.0.0.1:$port:5432" -e POSTGRES_PASSWORD=fixtures "$image")
trap 'docker rm -f "$id" >/dev/null' EXIT
docker start "$id" >/dev/null
until docker exec "$id" pg_isready -U postgres >/dev/null 2>&1; do sleep 1; done
sleep 2 # the image creates the extension on first start
# the run's own database, made in the container through docker exec (the one path known to reach it)
# under a random name: lead_fixtures.py works only there and refuses a server that lacks it, as one
# reached through a remote Docker daemon's port or another server on this one does
db=fixtures_$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
until docker exec "$id" psql -X -U postgres -d "$db" -c 'SELECT 1' >/dev/null 2>&1; do
  docker exec "$id" createdb -U postgres "$db" >/dev/null 2>&1 || sleep 1 # the image may restart the server meanwhile
done
uv run --no-project --with 'psycopg[binary]' python -I "$here/scripts/lead_fixtures.py" \
  "postgresql://postgres:fixtures@127.0.0.1:$port/$db" "$here/fixtures/tin-analysis" "$image"
