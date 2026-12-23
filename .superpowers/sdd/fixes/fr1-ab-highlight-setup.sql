-- bench/pg_ab setup for highlight generation (F5): 500 documents of 400 words with 8 marks each,
-- and 50 of 2,000 words, every other one marked
CREATE TABLE hd AS SELECT g AS id, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 400) i) AS body FROM generate_series(1, 500) g;
CREATE TABLE hdd AS SELECT g AS id, (SELECT string_agg(CASE WHEN i % 2 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 2000) i) AS body FROM generate_series(1, 50) g;
-- fixes-fr1, binding: 50 documents of 40 words, each with four marks, in an index of three text
-- keys; case 5 plans a bound highlight (SupportRequestSimplify picks the key) and runs one per row.
-- Text keys only: a keyword key crashes the base's binding (C1).
CREATE TABLE hb AS SELECT g AS id, 'title ' || g AS title, (SELECT string_agg(CASE WHEN (g + i) % 10 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) AS body, 'tag' || (g % 5) AS tags FROM generate_series(1, 50) g;
CREATE INDEX hb_idx ON hb USING bitbm25 (title, body, tags);
