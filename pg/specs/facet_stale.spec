# Grouped aggregates and facets whose view of the index goes stale while they run (spec "Aggregates
# and MVCC"; plan Task 14). Each statement pauses after it has its view; VACUUM then removes rows
# the view still holds and marks their pages all-visible. The resumed result is the snapshot's (the
# truth step, over a fenced row scan): counts and facets subtract the newly excluded rows (one
# pass), count(DISTINCT) runs again (two), and after a merge everything runs again. A deleted row
# whose width_bucket operand is NaN raises nowhere: the stale run's error is run again (B6).

setup
{
	-- no autovacuum: an autoanalyze running beside s2_vacuum_fa holds back the horizon, so the
	-- VACUUM marks no page all-visible and the counts fetch every row
	CREATE TABLE fa (id int, body text, cat text, v int, f float8) WITH (vacuum_truncate = off, autovacuum_enabled = off);
	INSERT INTO fa SELECT g, 'apple ' || g, 'c' || (g % 5), g % 7, CASE WHEN g = 8 THEN 'NaN'::float8 ELSE g % 10 END FROM generate_series(1, 2000) g;
	-- never rewritten for its deleted rows: VACUUM only changes exclusions
	CREATE INDEX fa_idx ON fa USING bitbm25 (body, cat bitbm25_keyword_ops, v, f) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
	CREATE TABLE fm (id int, body text, cat text, v int) WITH (vacuum_truncate = off, autovacuum_enabled = off);
	INSERT INTO fm SELECT g, 'apple ' || g, 'c' || (g % 5), g % 7 FROM generate_series(1, 2000) g;
	CREATE INDEX fm_idx ON fm USING bitbm25 (body, cat bitbm25_keyword_ops, v) WITH (tokenizer = 'whitespace');
}
setup		{ VACUUM fa; }
setup		{ VACUUM fm; }
teardown	{ DROP TABLE fa, fm; }

session s1
setup
{
	SELECT injection_points_set_local();
	SELECT injection_points_attach('bitbm25-count-before-vm', 'wait');
	SELECT bitbm25.test_count_passes(), bitbm25.test_heap_fetches();
}
step s1_count_fa	{ SELECT cat, count(*) FROM fa WHERE body ==> 'apple' GROUP BY cat ORDER BY cat; }
step s1_distinct_fa	{ SELECT cat, count(DISTINCT v) FROM fa WHERE body ==> 'apple' GROUP BY cat ORDER BY cat; }
step s1_facet_fa	{ SELECT bitbm25.facet(cat), bitbm25.facet(v, 3) FROM fa WHERE body ==> 'apple'; }
step s1_bucket_fa	{ SELECT width_bucket(f, 0, 10, 5), count(*) FROM fa WHERE body ==> 'apple' GROUP BY 1 ORDER BY 1; }
step s1_truth_fa	{ SELECT cat, count(*), count(DISTINCT v), bitbm25.facet(v, 3) FROM (SELECT * FROM fa WHERE body ==> 'apple' OFFSET 0) s GROUP BY cat ORDER BY cat; }
step s1_truth_facet_fa	{ SELECT bitbm25.facet(cat), bitbm25.facet(v, 3) FROM (SELECT * FROM fa WHERE body ==> 'apple' OFFSET 0) s; }
step s1_truth_bucket_fa	{ SELECT width_bucket(f, 0, 10, 5), count(*) FROM (SELECT * FROM fa WHERE body ==> 'apple' OFFSET 0) s GROUP BY 1 ORDER BY 1; }
step s1_all_fm	{ SELECT cat, count(*), count(DISTINCT v), bitbm25.facet(v, 3) FROM fm WHERE body ==> 'apple' GROUP BY cat ORDER BY cat; }
step s1_truth_fm	{ SELECT cat, count(*), count(DISTINCT v), bitbm25.facet(v, 3) FROM (SELECT * FROM fm WHERE body ==> 'apple' OFFSET 0) s GROUP BY cat ORDER BY cat; }
step s1_work	{ SELECT bitbm25.test_count_passes() AS full_counts, bitbm25.test_heap_fetches() AS heap_fetches; }
teardown	{ SELECT injection_points_detach('bitbm25-count-before-vm'); }

session s2
step s2_delete_fa	{ DELETE FROM fa WHERE id % 4 = 0; }
step s2_delete_c0	{ DELETE FROM fa WHERE cat = 'c0'; }
step s2_vacuum_fa	{ VACUUM fa; }
step s2_delete_fm	{ DELETE FROM fm WHERE id % 4 = 0; }
step s2_vacuum_fm	{ VACUUM fm; }
step s2_segments	{ SELECT bitbm25.test_segments('fa_idx'::regclass) AS fa_segments, bitbm25.test_excluded('fa_idx'::regclass) AS fa_excluded, bitbm25.test_excluded('fm_idx'::regclass) AS fm_excluded; }

session s3
step s3_wake	{ SELECT injection_points_wakeup('bitbm25-count-before-vm'); }

# grouped count(*) while VACUUM excludes rows: subtracted (one pass)
permutation s2_delete_fa s1_count_fa s2_vacuum_fa s3_wake s1_work s1_truth_fa s2_segments
# grouped count(DISTINCT): run again (two passes)
permutation s2_delete_fa s1_distinct_fa s2_vacuum_fa s3_wake s1_work s1_truth_fa
# facets: subtracted (one pass)
permutation s2_delete_fa s1_facet_fa s2_vacuum_fa s3_wake s1_work s1_truth_facet_fa
# every row of group c0, and of facet bucket c0, removed: the subtraction drops the group and the
# bucket (one pass)
permutation s2_delete_c0 s1_count_fa s2_vacuum_fa s3_wake s1_work s1_truth_fa
permutation s2_delete_c0 s1_facet_fa s2_vacuum_fa s3_wake s1_work s1_truth_facet_fa
# merge: VACUUM rewrites fm's segment without its deleted quarter; everything runs again
permutation s2_delete_fm s1_all_fm s2_vacuum_fm s3_wake s1_work s1_truth_fm s2_segments
# dead_row_raises_not: the NaN row (id 8) is deleted; the stale run reads it as all-visible and
# its width_bucket raises; the run on the new view doesn't hold it
permutation s2_delete_fa s1_bucket_fa s2_vacuum_fa s3_wake s1_work s1_truth_bucket_fa
