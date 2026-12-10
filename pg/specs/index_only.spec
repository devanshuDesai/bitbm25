# Index-only output's generation rule (A6, spec §6, ruling R9): a page VACUUM marks all-visible
# after excluding a row the scan's view still holds is not read from the index. s2 deletes R (the
# 50th-best match, on a page that holds none of the first matches); s1's cursor opens its view with
# R in it and returns its first row from the index (no heap pin); VACUUM excludes R, frees its line
# pointer and marks its page all-visible; the rest of s1's rows: R's bit is set, but the generation
# moved, so R is fetched, and not found. Without the re-read R would come back from the index.

setup
{
	CREATE TABLE io (id int, i2 int, body text, pad text) WITH (vacuum_truncate = off, autovacuum_enabled = off);
	-- id 1 scores best, id 60 worst (fewer w1 the higher the id); the rest don't match; about 15
	-- rows a page (the padding), so R (id 50) is pages away from the first matches
	INSERT INTO io SELECT g, g % 7, CASE WHEN g <= 60 THEN repeat('w1 ', 61 - g) ELSE 'x y z' END, repeat('p', 400) FROM generate_series(1, 400) g;
	CREATE INDEX io_idx ON io USING bitbm25 (body, id, i2) WITH (tokenizer = 'whitespace');
}
setup		{ VACUUM (ANALYZE) io; }
teardown	{ DROP TABLE io; }

session s1
setup		{ SET bitbm25.enable_index_only = on; }
step s1_pages	{ SELECT (ctid::text::point)[0] AS page_of_r, (SELECT max((ctid::text::point)[0]) FROM io WHERE id <= 10) AS last_page_of_top10 FROM io WHERE id = 50; }
step s1_plan	{ EXPLAIN (COSTS OFF) SELECT id, i2 FROM io WHERE body ==> 'w1'; }
step s1_begin	{ BEGIN; }
step s1_open	{ DECLARE cur CURSOR FOR SELECT id, i2 FROM io WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC; }
step s1_fetch1	{ FETCH 1 FROM cur; }
step s1_rest	{ FETCH ALL FROM cur; }
step s1_commit	{ COMMIT; }

session s2
step s2_delete	{ DELETE FROM io WHERE id = 50; }
step s2_vacuum	{ VACUUM (INDEX_CLEANUP ON) io; }

permutation s1_pages s1_plan s2_delete s1_begin s1_open s1_fetch1 s2_vacuum s1_rest s1_commit
