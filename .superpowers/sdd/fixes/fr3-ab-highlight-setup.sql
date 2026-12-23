-- bench/pg_ab setup for highlight generation (fixes-fr3: fr2-ab-highlight-setup.sql and cases 26 on) (F5): 500 documents of 400 words with 8 marks each,
-- and 50 of 2,000 words, every other one marked
CREATE TABLE hd AS SELECT g AS id, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 400) i) AS body FROM generate_series(1, 500) g;
CREATE TABLE hdd AS SELECT g AS id, (SELECT string_agg(CASE WHEN i % 2 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 2000) i) AS body FROM generate_series(1, 50) g;
-- fixes-fr1, binding: 50 documents of 40 words, each with four marks, in an index of three text
-- keys; case 5 plans a bound highlight (SupportRequestSimplify picks the key) and runs one per row.
-- Text keys only: a keyword key crashes the base's binding (C1).
CREATE TABLE hb AS SELECT g AS id, 'title ' || g AS title, (SELECT string_agg(CASE WHEN (g + i) % 10 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) AS body, 'tag' || (g % 5) AS tags FROM generate_series(1, 50) g;
CREATE INDEX hb_idx ON hb USING bitbm25 (title, body, tags);
-- fixes-fr2 (finding 9, the re-check's missing measurements), cases 7 on. Every table is generated,
-- the same in each cluster; every case runs on 36812b9 and 98eb1cb with equal results.
-- hs, the search corpus: 20,000 documents of 40 words over 997 words, with planted runs of
-- 'apple pie'; a three-word title; a keyword tag; positions for phrases and spans. The tag's keyword
-- key is safe on 36812b9: C1 crashed only a call whose document a keyword key matches, and no case
-- highlights the tag (calls on a keyword key's document are in fr2-ab-mixed-setup.sql).
CREATE TABLE hs AS SELECT g AS id, 't' || (g % 7) || ' t' || (g % 11) || ' t' || (g % 13) AS title, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' WHEN (g * 31 + i) % 50 = 1 THEN 'pie' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) AS body, 'k' || (g % 5) AS tag FROM generate_series(1, 20000) g;
CREATE INDEX hs_idx ON hs USING bitbm25 (title, body, tag bitbm25_keyword_ops) WITH (positions = true);
-- hj: 2,000 jsonb documents whose body is hs's, in an index of the jsonb column (a sub-field binds)
CREATE TABLE hj AS SELECT id, jsonb_build_object('title', title, 'body', body) AS meta FROM hs WHERE id <= 2000;
CREATE INDEX hj_idx ON hj USING bitbm25 (meta);
-- hq: 50 query words, one per outer row of a correlated search of hb
CREATE TABLE hq AS SELECT g AS id, 'w' || ((g * 7 + 13) % 997) AS q FROM generate_series(1, 50) g;
-- hl: 20 large documents of 50,000 one-letter tokens
CREATE TABLE hl AS SELECT g AS id, (SELECT string_agg(chr(97 + (hashint4(g * 50000 + i) & 2147483647) % 26), ' ') FROM generate_series(1, 50000) i) AS body FROM generate_series(1, 20) g;
CREATE INDEX hl_idx ON hl USING bitbm25 (body) WITH (positions = true);
-- hm: 200 documents of 500 distinct words (md5 prefixes); hmq: a query of 200 of them OR'd
CREATE TABLE hm AS SELECT g AS id, (SELECT string_agg(substr(md5(g || '-' || i), 1, 8), ' ') FROM generate_series(1, 500) i) AS body FROM generate_series(1, 200) g;
CREATE TABLE hmq AS SELECT string_agg(substr(md5(g || '-' || (g * 37 % 500 + 1)), 1, 8), ' OR ' ORDER BY g) AS q FROM generate_series(1, 200) g;
-- ha: 500 arrays of 20 elements of 10 words, in an index of the array
CREATE TABLE ha AS SELECT g AS id, (SELECT array_agg((SELECT string_agg(CASE WHEN (g * 31 + e * 10 + i) % 60 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + e * 11 + i * 13) % 997) END, ' ') FROM generate_series(1, 10) i) ORDER BY e) FROM generate_series(1, 20) e) AS arr FROM generate_series(1, 500) g;
CREATE INDEX ha_idx ON ha USING bitbm25 (arr);
-- hx: 5,000 of hs's documents, rebuilt and refilled by the indexing cases
CREATE TABLE hx AS SELECT id, body FROM hs WHERE id <= 5000;
CREATE INDEX hx_idx ON hx USING bitbm25 (body) WITH (positions = true);
-- fixes-fr3: cases 26 on.
-- hc, long cheaply tokenized documents with few marks (the re-check's unmeasured snippet path): 20
-- documents of 50,000 one-letter tokens, 'zz' every 1,000th
CREATE TABLE hc AS SELECT g AS id, (SELECT string_agg(CASE WHEN i % 1000 = 0 THEN 'zz' ELSE chr(97 + (hashint4(g * 50000 + i) & 2147483647) % 26) END, ' ') FROM generate_series(1, 50000) i) AS body FROM generate_series(1, 20) g;
CREATE INDEX hc_idx ON hc USING bitbm25 (body);
-- ht, short titles of varied lengths (10 to 200 bytes: 2 to 41 words, 'apple' first), so a field's
-- remembered bounds meet many lengths (the re-check's Minor 2)
CREATE TABLE ht AS SELECT g AS id, (SELECT string_agg(CASE WHEN i = 1 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 2 + (g * 37) % 40) i) AS title FROM generate_series(1, 1600) g;
CREATE INDEX ht_idx ON ht USING bitbm25 (title);
-- hbig, one English document of 3.5 MB (fix round 3's Important 1: e95fd0c refused it)
CREATE TABLE hbig AS SELECT 1 AS id, repeat('The river runs past the old mill and under the stone bridge, where children stop to watch the boats go by. In the spring the water rises over the banks, and the farmers move their sheep to the higher fields until it falls again. Nobody remembers who built the bridge, but every winter someone climbs down to clear the ice from its arches before the river freezes. ', 9116) AS body;
-- settled before the rounds, so no autovacuum changes a table or index while they run
VACUUM ANALYZE;
