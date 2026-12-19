#!/bin/sh
# Smoke-tests the pg_bitbm25 installed for a pg_config (or a Postgres bin directory, for images
# without pg_config): a fresh cluster with no settings changed, CREATE EXTENSION, an index and a
# ranked query, one index per release tokenizer, lindera_zh refused, no test-only SQL. The
# cluster lives in a new directory under $TMPDIR, listens only on a Unix socket there, and is
# removed afterwards. Run it as a user initdb accepts (not root).
#
#   sh packaging/smoke.sh <pg_config | bindir> [port]
set -eu

pg=${1:?usage: smoke.sh <pg_config | bindir> [port]}
port=${2:-${PGPORT:-5432}}
# psql connects only to the cluster below: libpq reads every PG<letter> variable, and a PGHOSTADDR
# or a PGSERVICE's settings beat -h, so each is cleared
for x in $(env | sed -n 's/^\(PG[A-Z][A-Za-z0-9_]*\)=.*/\1/p'); do unset "$x"; done
if [ -d "$pg" ]; then bindir=$pg; else bindir=$("$pg" --bindir); fi
dir=$(mktemp -d "${TMPDIR:-/tmp}/pg_bitbm25-smoke.XXXXXX")
stop() {
  "$bindir/pg_ctl" -D "$dir/data" -m fast stop >/dev/null 2>&1 || true
  rm -rf "$dir"
}
trap stop EXIT
trap 'exit 1' HUP INT TERM

"$bindir/initdb" -D "$dir/data" -U postgres -A trust -E UTF8 --locale=C --no-instructions >/dev/null
if ! "$bindir/pg_ctl" -D "$dir/data" -l "$dir/log" -w \
    -o "-p $port -k $dir -c listen_addresses=''" start >/dev/null; then
  cat "$dir/log" >&2
  exit 1
fi

"$bindir/psql" -X -q -v ON_ERROR_STOP=1 -h "$dir" -p "$port" -U postgres -d postgres <<'SQL'
CREATE EXTENSION pg_bitbm25;

CREATE FUNCTION pg_temp.expect(what text, got text, want text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
  IF got IS DISTINCT FROM want THEN
    RAISE EXCEPTION 'smoke: %: got %, want %', what, coalesce(got, 'NULL'), want;
  END IF;
  RETURN what || ': ' || got;
END $$;

-- Rows matching `query` in a two-row table indexed WITH (options); a missing feature raises.
CREATE FUNCTION pg_temp.hits(options text, doc text, query text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE n bigint;
BEGIN
  CREATE TABLE smoke_t (id int, body text);
  INSERT INTO smoke_t VALUES (1, doc), (2, 'other');
  EXECUTE format('CREATE INDEX smoke_i ON smoke_t USING bitbm25 (body) WITH (%s)', options);
  EXECUTE format('SELECT count(*) FROM smoke_t WHERE body ==> %L', query) INTO n;
  DROP TABLE smoke_t;
  RETURN n::text;
END $$;

CREATE FUNCTION pg_temp.refused(options text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE msg text;
BEGIN
  PERFORM pg_temp.hits(options, 'x', 'x');
  RETURN 'built';
EXCEPTION WHEN feature_not_supported THEN
  GET STACKED DIAGNOSTICS msg = MESSAGE_TEXT;
  RETURN msg;
END $$;

CREATE TABLE docs (id int PRIMARY KEY, body text);
INSERT INTO docs VALUES (1, 'the quick brown fox'), (2, 'a lazy dog'), (3, 'brown bread');
CREATE INDEX docs_body ON docs USING bitbm25 (body);

\pset footer off
SELECT id, body, round(bitbm25.score(ctid)::numeric, 4) AS score
FROM docs WHERE body ==> 'brown OR fox' ORDER BY score DESC, id;

\pset tuples_only on
SELECT pg_temp.expect('ranked', (SELECT string_agg(id::text, ',' ORDER BY s DESC, id)
  FROM (SELECT id, bitbm25.score(ctid) AS s FROM docs WHERE body ==> 'brown OR fox') r), '1,3');
SELECT pg_temp.expect('icu', pg_temp.hits('tokenizer = ''icu'', accent_folding = ''preserve''', 'ภาษาไทย, hello!', 'ไทย'), '1');
SELECT pg_temp.expect('jieba', pg_temp.hits('tokenizer = ''jieba''', '南京市长江大桥', '长江大桥'), '1');
SELECT pg_temp.expect('chinese_convert', pg_temp.hits('tokenizer = ''chinese_compatible'', chinese_convert = ''t2s''', '漢字', '汉'), '1');
SELECT pg_temp.expect('lindera_ja', pg_temp.hits('tokenizer = ''lindera_ja'', accent_folding = ''preserve''', '東京都に住む', '東京'), '1');
SELECT pg_temp.expect('lindera_ko', pg_temp.hits('tokenizer = ''lindera_ko''', '한국어 형태소 분석기', '형태소'), '1');
SELECT pg_temp.expect('lindera_zh', pg_temp.refused('tokenizer = ''lindera_zh'''),
  'the lindera_zh tokenizer is not in this build: build with the cargo feature lindera-zh, or use a package that has it');
SELECT pg_temp.expect('test-only functions', (SELECT count(*)::text FROM pg_proc
  WHERE pronamespace = 'bitbm25'::regnamespace AND proname LIKE 'test\_%'), '0');
SELECT pg_temp.expect('test-only settings', (SELECT count(*)::text FROM pg_settings WHERE name LIKE 'bitbm25.test\_%'), '0');
SELECT pg_temp.expect('shared_preload_libraries', current_setting('shared_preload_libraries'), '');
SQL
echo "smoke.sh: ok ($("$bindir/postgres" --version))"
