-- bench/pg_ab setup for fixes-fr6 phase 2 step 4 (d), with fr6-ab-i12-cases.txt (the default
-- package): I1's counting pass over a text[] of many NULLs, and I2's df lookup of a bound snippet
-- on an index with pending rows. Every table is generated, the same in each cluster.
-- hn: 200 arrays of 1,000 elements, 990 of them NULL; each present one (every 100th) of 10 words,
-- 'apple' among them in some; in an index of the array
CREATE TABLE hn AS SELECT g AS id, (SELECT array_agg(CASE WHEN e % 100 = 0 THEN (SELECT string_agg(CASE WHEN (g * 31 + e + i) % 7 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + e * 11 + i * 13) % 997) END, ' ') FROM generate_series(1, 10) i) END ORDER BY e) FROM generate_series(1, 1000) e) AS arr FROM generate_series(1, 200) g;
CREATE INDEX hn_idx ON hn USING bitbm25 (arr);
-- hp: hs's document shape (fr3-ab-highlight-setup.sql), 2,000 rows in an index whose mutable
-- segment holds 64 MiB, then 2,000 more inserted after the VACUUM below, so they stay pending
CREATE TABLE hp (id int, body text) WITH (autovacuum_enabled = off);
INSERT INTO hp SELECT g, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' WHEN (g * 31 + i) % 50 = 1 THEN 'pie' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) FROM generate_series(1, 2000) g;
CREATE INDEX hp_idx ON hp USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864);
-- settled before the rounds, so no autovacuum changes a table or index while they run
VACUUM ANALYZE;
INSERT INTO hp SELECT g, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' WHEN (g * 31 + i) % 50 = 1 THEN 'pie' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) FROM generate_series(2001, 4000) g;
ANALYZE hp;
