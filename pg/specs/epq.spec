# READ COMMITTED rechecks (spec "Re-checks"): an UPDATE, or a SELECT ... FOR UPDATE, that waits
# for another transaction's update of a matching row is handed the row's new version, and the
# scan tests that version's text against the query. A rechecked row has no score.

setup
{
	CREATE TABLE e (id int, n int DEFAULT 0, body text);
	INSERT INTO e (id, body) VALUES (1, 'apple one'), (2, 'apple two two'), (3, 'apple three'), (4, 'pear');
	CREATE INDEX e_idx ON e USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	CREATE TABLE x (id int, n int DEFAULT 0, body text);
	INSERT INTO x (id, body) VALUES (1, 'Apple One'), (2, 'APPLE two'), (3, 'pear');
	CREATE INDEX x_idx ON x USING bitbm25 (lower(body)) WITH (tokenizer = 'whitespace', case_folding = 'preserve');
	CREATE TABLE e2 (id int, n int, body text);
	INSERT INTO e2 VALUES (1, 10, 'apple one'), (2, 0, 'apple two two'), (3, 0, 'apple three'), (4, 0, 'pear');
	CREATE INDEX e2_idx ON e2 USING bitbm25 (body, n) WITH (tokenizer = 'whitespace');
	CREATE TABLE e3 (id int, n int DEFAULT 0, title text, body text);
	INSERT INTO e3 (id, title, body) VALUES (1, 'red', 'apple one'), (2, 'red', 'apple two'), (3, 'green', 'apple three'), (4, 'red', 'pear');
	CREATE INDEX e3_t ON e3 USING bitbm25 (title) WITH (tokenizer = 'whitespace');
	CREATE INDEX e3_b ON e3 USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	CREATE INDEX e3_id ON e3 (id);
}
teardown	{ DROP TABLE e, x, e2, e3; }

session s1
step s1_update	{ UPDATE e SET n = n + 1 WHERE body ==> 'apple'; }
step s1_update_x	{ UPDATE x SET n = n + 1 WHERE lower(body) ==> 'apple'; }
step s1_scores	{ SELECT id, round(bitbm25.score(ctid)::numeric, 4) AS score FROM e WHERE body ==> 'apple' ORDER BY id; }
step s1_returning	{ UPDATE e SET n = n + 1 WHERE body ==> 'apple' RETURNING id, round(bitbm25.score(ctid)::numeric, 4) AS score; }
step s1_for_update	{ SELECT id, body, round(bitbm25.score(ctid)::numeric, 4) AS score FROM e WHERE body ==> 'apple' ORDER BY id FOR UPDATE; }
step s1_show	{ SELECT id, n, body FROM e ORDER BY id; }
step s1_show_x	{ SELECT id, n, body FROM x ORDER BY id; }
step s1_or	{ UPDATE e2 SET n = n + 100 WHERE body ==> 'apple' OR n > 5; }
step s1_generic	{ DEALLOCATE ALL; SET plan_cache_mode = force_generic_plan; PREPARE u(text) AS UPDATE e2 SET n = -1 WHERE NOT (body ==> $1) OR n > 5; EXECUTE u(NULL); }
step s1_implied	{ UPDATE e2 SET n = n + 1 WHERE body ==> 'apple' AND n >= 0; }
step s1_show_e2	{ SELECT id, n, body FROM e2 ORDER BY id; }
step s1_matcher_or	{ UPDATE e SET n = n + 100 WHERE body ==> 'apple' OR n > 5; }
step s1_e_n10	{ UPDATE e SET n = 10 WHERE id = 4; }
step s1_multi	{ UPDATE e3 SET n = n + 1 WHERE title ==> 'red' AND body ==> 'apple'; }
step s1_multi_for_update	{ SELECT id, round(bitbm25.score(ctid)::numeric, 4) AS score FROM e3 WHERE title ==> 'red' OR body ==> 'apple' ORDER BY id FOR UPDATE; }
step s1_show_e3	{ SELECT id, n, title, body FROM e3 ORDER BY id; }
step s1_multi_and_for_update	{ SET bitbm25.debug_multi_index = 'intersect'; SELECT id, round(bitbm25.score(ctid)::numeric, 4) AS score FROM e3 WHERE title ==> 'red' AND body ==> 'apple' ORDER BY id FOR UPDATE; RESET bitbm25.debug_multi_index; }
step s1_multi_bitmap	{ SET bitbm25.debug_multi_index = 'union'; SET bitbm25.enable_index_probe = on; UPDATE e3 SET n = n + 1 WHERE body ==> 'apple' OR id = 4; RESET bitbm25.debug_multi_index; RESET bitbm25.enable_index_probe; }
step s1_any_null	{ UPDATE e SET n = n + 1 WHERE (body ==> ANY (ARRAY['apple', NULL])) IS NOT FALSE; }
step s1_matcher_generic	{ DEALLOCATE ALL; SET plan_cache_mode = force_generic_plan; PREPARE m(text) AS UPDATE e SET n = -1 WHERE NOT (body ==> $1) OR n > 5; EXECUTE m(NULL); }

session s2
step s2_begin	{ BEGIN; }
step s2_still	{ UPDATE e SET body = 'apple pie' WHERE id = 1; }
step s2_gone	{ UPDATE e SET body = 'peach' WHERE id = 1; }
step s2_still_x	{ UPDATE x SET body = 'An APPLE a day' WHERE id = 1; }
step s2_gone_x	{ UPDATE x SET body = 'Peach' WHERE id = 1; }
step s2_out_n_passes	{ UPDATE e2 SET body = 'peach' WHERE id = 1; }
step s2_out_n_fails	{ UPDATE e2 SET body = 'peach', n = 0 WHERE id = 1; }
step s2_n_zero	{ UPDATE e2 SET n = 0 WHERE id = 1; }
step s2_e_out_n_passes	{ UPDATE e SET body = 'peach', n = 10 WHERE id = 1; }
step s2_e_n_zero	{ UPDATE e SET n = 0 WHERE id = 4; }
step s2_multi_still	{ UPDATE e3 SET body = 'apple crumble' WHERE id = 1; }
step s2_multi_gone	{ UPDATE e3 SET body = 'peach' WHERE id = 1; }
step s2_commit	{ COMMIT; }

# update_still_matches
permutation s2_begin s2_still s1_update s2_commit s1_show
# update_no_longer_matches
permutation s2_begin s2_gone s1_update s2_commit s1_show
# expression_index
permutation s2_begin s2_still_x s1_update_x s2_commit s1_show_x
permutation s2_begin s2_gone_x s1_update_x s2_commit s1_show_x
# returning_score_null: row 1 is rechecked and has no score; the others have the scores a scan
# of the same index state gives
permutation s2_begin s2_still s1_scores s1_returning s2_commit s1_show
# for_update
permutation s2_begin s2_still s1_for_update s2_commit
permutation s2_begin s2_gone s1_for_update s2_commit
# the row scan's recheck of a tree (e2: n > 5 is a pushed filter)
# or_leaf_fails_filter_passes: row 1 is updated
permutation s2_begin s2_out_n_passes s1_or s2_commit s1_show_e2
# or_neither_passes: row 1 isn't
permutation s2_begin s2_out_n_fails s1_or s2_commit s1_show_e2
# null_query_generic: NOT (NULL) OR FALSE is NULL, row 1 isn't updated
permutation s2_begin s2_n_zero s1_generic s2_commit s1_show_e2
# implied_leaf_dropped: row 1's new body no longer matches
permutation s2_begin s2_out_n_passes s1_implied s2_commit s1_show_e2
# the matcher scan's recheck (e: n is uncovered, so these plan the matcher)
# matcher_or: row 1 leaves the match but n passes: updated
permutation s2_begin s2_e_out_n_passes s1_matcher_or s2_commit s1_show
# matcher_null_query_generic: row 4 (n 10 before) gets n = 0 first: NULL OR FALSE, not updated
permutation s1_e_n10 s2_begin s2_e_n_zero s1_matcher_generic s2_commit s1_show
# several indexes (e3_t and e3_b: intersect for AND, union for OR): the waiting statement rechecks the new
# version's leaves under each one's analysis; a rechecked row has no score
permutation s2_begin s2_multi_still s1_multi s2_commit s1_show_e3
permutation s2_begin s2_multi_gone s1_multi s2_commit s1_show_e3
permutation s2_begin s2_multi_gone s1_multi_for_update s2_commit
# the intersect plan's FOR UPDATE: row 1's new body is rechecked under e3_b's analysis
permutation s2_begin s2_multi_still s1_multi_and_for_update s2_commit
permutation s2_begin s2_multi_gone s1_multi_and_for_update s2_commit
# a union with a bitmap source (e3_id answers id = 4): row 1's new version is rechecked by its
# body; row 4 comes from the bitmap
permutation s2_begin s2_multi_still s1_multi_bitmap s2_commit s1_show_e3
permutation s2_begin s2_multi_gone s1_multi_bitmap s2_commit s1_show_e3
# an ANY with a NULL element: the rechecked version's leaf is UNKNOWN where it doesn't match, so
# IS NOT FALSE still holds for it (SQL's = ANY)
permutation s2_begin s2_gone s1_any_null s2_commit s1_show
