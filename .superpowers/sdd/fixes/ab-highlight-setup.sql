-- bench/pg_ab setup for highlight generation (F5): 500 documents of 400 words with 8 marks each,
-- and 50 of 2,000 words, every other one marked
CREATE TABLE hd AS SELECT g AS id, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 400) i) AS body FROM generate_series(1, 500) g;
CREATE TABLE hdd AS SELECT g AS id, (SELECT string_agg(CASE WHEN i % 2 = 0 THEN 'apple' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 2000) i) AS body FROM generate_series(1, 50) g;
