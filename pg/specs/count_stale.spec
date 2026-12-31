# A count whose view of the index goes stale while it runs (spec "Count", the stale-view check).
# The count pauses after it has its view and before it reads the visibility map; VACUUM then
# removes rows the view still holds and marks their pages all-visible. The resumed count is the
# snapshot's true count, with no heap fetch: by subtracting the newly excluded rows when only
# exclusions changed (one full count and one correction), or by counting again when segments
# changed (two full counts, no correction).

setup
{
	CREATE TABLE k (id int, body text) WITH (vacuum_truncate = off);
	INSERT INTO k SELECT g, 'apple ' || g FROM generate_series(1, 2000) g;
	-- never rewritten for its deleted rows: VACUUM only changes exclusions
	CREATE INDEX k_idx ON k USING bitbm25 (body) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
	CREATE TABLE j (id int, body text) WITH (vacuum_truncate = off);
	INSERT INTO j SELECT g, 'apple ' || g FROM generate_series(1, 2000) g;
	CREATE INDEX j_idx ON j USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	CREATE TABLE ka (id int, body text, v int) WITH (vacuum_truncate = off);
	INSERT INTO ka SELECT g, 'apple ' || g, g FROM generate_series(1, 2000) g;
	CREATE INDEX ka_idx ON ka USING bitbm25 (body, v) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
}
setup		{ VACUUM k; }
setup		{ VACUUM j; }
setup		{ VACUUM ka; }
teardown	{ DROP TABLE k, j, ka; }

session s1
setup
{
	SELECT injection_points_set_local();
	SELECT injection_points_attach('bitbm25-count-before-vm', 'wait');
	SELECT bitbm25.test_count_passes(), bitbm25.test_heap_fetches(), bitbm25.measure_count_corrections();
}
# (asks the map about each row alone, not for a copy of it all, as a count of few matches in a large heap does)
step s1_alone	{ SELECT bitbm25.test_count_rows_alone(1000000); }
step s1_count_k	{ SELECT count(*) FROM k WHERE body ==> 'apple'; }
step s1_count_j	{ SELECT count(*) FROM j WHERE body ==> 'apple'; }
step s1_sum_ka	{ SELECT sum(v), count(*) FROM ka WHERE body ==> 'apple'; }
# (with count(*): min and max alone become ordered row scans, Postgres's min/max optimization)
step s1_min_ka	{ SELECT min(v), max(v), count(*) FROM ka WHERE body ==> 'apple'; }
step s1_truth_ka	{ SELECT sum(v), count(*), min(v), max(v) FROM (SELECT v FROM ka WHERE body ==> 'apple' OFFSET 0) s; }
step s1_work	{ SELECT bitbm25.test_count_passes() AS full_counts, bitbm25.test_heap_fetches() AS heap_fetches, bitbm25.measure_count_corrections() AS corrections; }
teardown	{ SELECT injection_points_detach('bitbm25-count-before-vm'); }

session s2
step s2_delete_k	{ DELETE FROM k WHERE id % 4 = 0; }
step s2_vacuum_k	{ VACUUM k; }
step s2_delete_j	{ DELETE FROM j WHERE id % 4 = 0; }
step s2_vacuum_j	{ VACUUM j; }
# rows that die while still pending, half of them or all
step s2_churn_half_k	{ INSERT INTO k SELECT g, 'apple ' || g FROM generate_series(3001, 3100) g; DELETE FROM k WHERE id > 3000 AND id % 2 = 0; }
step s2_churn_k	{ INSERT INTO k SELECT g, 'apple ' || g FROM generate_series(3001, 3100) g; DELETE FROM k WHERE id > 3000; }
step s2_delete_ka	{ DELETE FROM ka WHERE id % 4 = 0; }
step s2_vacuum_ka	{ VACUUM ka; }
step s2_churn_ka	{ INSERT INTO ka SELECT g, 'apple ' || g, g FROM generate_series(3001, 3100) g; DELETE FROM ka WHERE id > 3000; }
step s2_segments	{ SELECT bitbm25.test_segments('k_idx'::regclass) AS k_segments, bitbm25.test_excluded('k_idx'::regclass) AS k_excluded, bitbm25.test_excluded('j_idx'::regclass) AS j_excluded; }

session s3
step s3_wake	{ SELECT injection_points_wakeup('bitbm25-count-before-vm'); }

# exclusions_only
permutation s2_delete_k s1_count_k s2_vacuum_k s3_wake s1_work s2_segments
# merge_during_count: VACUUM rewrites j's segment without its deleted quarter
permutation s2_delete_j s1_count_j s2_vacuum_j s3_wake s1_work s2_segments
# flush_by_vacuum: the flushed segment stays, with its dead half excluded
permutation s2_churn_half_k s1_count_k s2_vacuum_k s3_wake s1_work s2_segments
# flush_and_drop_by_vacuum: no row of the flushed segment is alive, so the same VACUUM drops it
permutation s2_churn_k s1_count_k s2_vacuum_k s3_wake s1_work s2_segments
# the first three again, each row's page asked about alone
permutation s1_alone s2_delete_k s1_count_k s2_vacuum_k s3_wake s1_work s2_segments
permutation s1_alone s2_delete_j s1_count_j s2_vacuum_j s3_wake s1_work s2_segments
permutation s1_alone s2_churn_half_k s1_count_k s2_vacuum_k s3_wake s1_work s2_segments
# aggregates: sum while VACUUM excludes rows (subtract), min while it does (run again), sum across
# a flush (run again); each equals the snapshot's answer (s1_truth_ka)
permutation s2_delete_ka s1_sum_ka s2_vacuum_ka s3_wake s1_work s1_truth_ka
permutation s2_delete_ka s1_min_ka s2_vacuum_ka s3_wake s1_work s1_truth_ka
permutation s2_churn_ka s1_sum_ka s2_vacuum_ka s3_wake s1_work s1_truth_ka
