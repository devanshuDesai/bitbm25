-- bench/pg_ab setup for binding across opclasses (fixes-fr2, finding 9), with
-- fr2-ab-mixed-cases.txt. Measure it against 98eb1cb or later only: on 36812b9 a keyword key and a
-- text field on one document crash the binding (fixes-fr1's C1: cases 1-4 plan such a call), and
-- case 5's grouped correlated call binds only 'apple' there, the outer word dropped (fixes-fr1's
-- C2), so its result differs from 98eb1cb's by a fixed bug.
-- No case keys one document with a keyword expression before a text expression: the re-check's
-- finding 1 binds those wrongly on 98eb1cb, and its fix changes their results.
--
-- jk: 2,000 jsonb documents (an 8-word title, a 40-word body) in an index of a keyword key on the
-- title and the jsonb column, whose title sub-field the bound calls use.
CREATE TABLE jk AS SELECT g AS id, jsonb_build_object('title', (SELECT string_agg(CASE WHEN (g + i) % 10 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 8) i), 'body', (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' WHEN (g * 31 + i) % 50 = 1 THEN 'pie' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i)) AS meta FROM generate_series(1, 2000) g;
CREATE INDEX jk_idx ON jk USING bitbm25 ((meta->>'title') bitbm25_keyword_ops, meta);
-- hb and hq as fr2-ab-highlight-setup.sql makes them
CREATE TABLE hb AS SELECT g AS id, 'title ' || g AS title, (SELECT string_agg(CASE WHEN (g + i) % 10 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) AS body, 'tag' || (g % 5) AS tags FROM generate_series(1, 50) g;
CREATE INDEX hb_idx ON hb USING bitbm25 (title, body, tags);
CREATE TABLE hq AS SELECT g AS id, 'w' || ((g * 7 + 13) % 997) AS q FROM generate_series(1, 50) g;
-- fixes-fr3 (the re-check's Minor 2): jv, jk's shape with titles of varied lengths (10 to 200
-- bytes: 2 to 41 words, 'apple' first), so a field's remembered bounds meet many lengths
CREATE TABLE jv AS SELECT g AS id, jsonb_build_object('title', (SELECT string_agg(CASE WHEN i = 1 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 2 + (g * 37) % 40) i)) AS meta FROM generate_series(1, 1600) g;
CREATE INDEX jv_idx ON jv USING bitbm25 ((meta->>'title') bitbm25_keyword_ops, meta);
-- settled before the rounds, so no autovacuum changes a table or index while they run
VACUUM ANALYZE;
