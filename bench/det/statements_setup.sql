-- The tables of statements.py: small enough (20,000 rows) that ANALYZE reads every row, so two
-- clusters made alike hold the same statistics and the same oids, and print the same plans.
SET max_parallel_maintenance_workers = 0;
CREATE EXTENSION pg_bitbm25;
CREATE TABLE posts AS SELECT g AS id, g % 200 AS author_id, 'w' || g % 17 || ' w' || (g * 7) % 23 AS title, 't' || g % 13 || ' t' || (g * 11) % 29 || ' t' || (g * 3) % 31 AS body FROM generate_series(1, 20000) g;
CREATE TABLE posts1 AS SELECT * FROM posts;
CREATE TABLE authors AS SELECT g AS id, 't' || g % 13 AS topics FROM generate_series(1, 50) g;
CREATE INDEX posts_author ON posts (author_id);
CREATE INDEX posts_id ON posts (id);
CREATE INDEX posts_title ON posts USING bitbm25 (title);
CREATE INDEX posts_body ON posts USING bitbm25 (body) WITH (positions = true);
CREATE INDEX posts1_tb ON posts1 USING bitbm25 (title, body, id, author_id) WITH (positions = true);
CREATE INDEX posts1_author ON posts1 (author_id);
CREATE TABLE a (id int PRIMARY KEY, body text NOT NULL, k int, big int, w text COLLATE "C", tags text[] COLLATE "C", n numeric(12,2), f float8, ts timestamp, u int, meta jsonb);
INSERT INTO a SELECT g, 'x a' || g % 10 || ' b' || g % 97 || ' c' || g % 2011, g % 50, (g::int8 * 7919 % 100003)::int, 'word ' || g * 31 % 1000, ARRAY['t' || g % 300, 'u' || g % 7], (g::int8 * 37 % 1000000) / 100.0, (g::int8 * 31 % 100003) / 7.0, timestamp '2020-01-01' + g * interval '7 minutes', g % 11, jsonb_build_object('k', 'red' || g % 4) FROM generate_series(1, 20000) g;
CREATE INDEX a_idx ON a USING bitbm25 (body, id, k, big, w bitbm25_keyword_ops, tags bitbm25_keyword_ops, n, f, ts, meta) WITH (tokenizer = 'whitespace');
CREATE TABLE bare AS SELECT id, body, k FROM a;
CREATE INDEX bare_k ON bare (k);
CREATE TABLE pp (id int, k int, body text) PARTITION BY RANGE (id);
DO $$ BEGIN FOR i IN 0..49 LOOP EXECUTE format('CREATE TABLE pp%s PARTITION OF pp FOR VALUES FROM (%s) TO (%s)', i, i * 400 + 1, i * 400 + 401); END LOOP; END $$;
INSERT INTO pp SELECT id, k, body FROM a;
CREATE INDEX pp_idx ON pp USING bitbm25 (body, k);
CREATE TABLE lp (id int, live boolean, body text);
INSERT INTO lp SELECT id, k < 5, body FROM a;
CREATE INDEX lp_live ON lp USING bitbm25 (body) WHERE live;
VACUUM ANALYZE;
