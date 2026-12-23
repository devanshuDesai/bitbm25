-- fixes-fr6 M4 (fr6-tools/fr6-m4-paired.sh, fr6-m4-cells.txt): hx, the 5,000 documents case 25 of
-- fr3-ab-highlight-cases.txt reads, as fr3-ab-highlight-setup.sql makes them (hs's first 5,000:
-- 40 words over 997, planted 'apple pie'), in its index of positions
CREATE TABLE hx AS SELECT g AS id, (SELECT string_agg(CASE WHEN (g * 31 + i) % 50 = 0 THEN 'apple' WHEN (g * 31 + i) % 50 = 1 THEN 'pie' ELSE 'w' || ((g * 7 + i * 13) % 997) END, ' ') FROM generate_series(1, 40) i) AS body FROM generate_series(1, 5000) g;
CREATE INDEX hx_idx ON hx USING bitbm25 (body) WITH (positions = true);
-- settled before the rounds, so no autovacuum changes a table or index while they run
VACUUM ANALYZE;
