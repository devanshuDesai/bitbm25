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
uv run --no-project --with 'psycopg[binary]' python -I "$here/scripts/lead_fixtures.py" \
  "postgresql://postgres:fixtures@127.0.0.1:$port/postgres" "$here/fixtures/tin-analysis" "$image"
