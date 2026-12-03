# VACUUM and the index (spec "VACUUM"): rows inserted while ambulkdelete holds the structure lock
# are kept, CREATE INDEX CONCURRENTLY's validation loses no row, and a cursor opened before a
# VACUUM never returns a row that reused a dead row's place.

setup
{
	-- ten rows a page, so a cursor's pin on one page leaves VACUUM the others
	CREATE TABLE v (id int, body text, pad text DEFAULT repeat('x', 700)) WITH (vacuum_truncate = off);
	ALTER TABLE v ALTER COLUMN pad SET STORAGE PLAIN;
	INSERT INTO v SELECT g, 'apple ' || g FROM generate_series(1, 40) g;
	CREATE INDEX v_idx ON v USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	CREATE TABLE c (id int, body text);
	INSERT INTO c SELECT g, 'apple ' || g FROM generate_series(1, 40) g;
	CREATE TABLE dead (tid tid);
	-- two segments after VACUUM's flush, the second no smaller: merge_plan merges them
	CREATE TABLE m (id int, body text);
	INSERT INTO m SELECT g, 'apple ' || g FROM generate_series(1, 40) g;
	CREATE INDEX m_idx ON m USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
	INSERT INTO m SELECT g, 'apple ' || g FROM generate_series(41, 90) g;
}
teardown	{ DROP TABLE v, c, dead, m; }

session s1
setup
{
	SELECT injection_points_set_local();
	SELECT injection_points_attach('bitbm25-bulkdelete-after-flush', 'wait');
}
step s1_delete	{ DELETE FROM v WHERE id <= 10; }
step s1_vacuum	{ VACUUM v; }
step s1_delete_m	{ DELETE FROM m WHERE id <= 10; }
step s1_vacuum_m	{ VACUUM m; }
step s1_count_m	{ SELECT count(*), bool_or(id = 101) AS new_row, bool_or(id <= 10) AS dead_row FROM (SELECT id FROM m WHERE body ==> 'apple' OFFSET 0) x; }
step s1_cic	{ CREATE INDEX CONCURRENTLY c_idx ON c USING bitbm25 (body) WITH (tokenizer = 'whitespace'); }
teardown	{ SELECT injection_points_detach('bitbm25-bulkdelete-after-flush'); }

session s2
step s2_insert_v	{ INSERT INTO v (id, body) VALUES (100, 'apple during vacuum'); }
step s2_count_v	{ SELECT count(*), count(DISTINCT id), bool_or(id = 100) AS new_row, bool_or(id <= 10) AS dead_row FROM (SELECT id FROM v WHERE body ==> 'apple' OFFSET 0) x; }
step s2_insert_c	{ INSERT INTO c VALUES (100, 'apple during validation'); }
step s2_count_c	{ SELECT count(*), count(DISTINCT id), bool_or(id = 100) AS new_row FROM (SELECT id FROM c WHERE body ==> 'apple' OFFSET 0) x; }
step s2_verify_c	{ SELECT bitbm25.verify('c_idx'::regclass); }
# rows 21 to 40 die before the cursor opens, and are still in the index when it does
step s2_delete	{ INSERT INTO dead SELECT ctid FROM v WHERE id > 20; DELETE FROM v WHERE id > 20; }
step s2_vacuum	{ VACUUM v; }
step s2_reuse	{ INSERT INTO v (id, body) SELECT g, 'pear ' || g FROM generate_series(201, 220) g; }
step s2_reused	{ SELECT count(*) AS reused FROM v JOIN dead ON v.ctid = dead.tid WHERE body LIKE 'pear%'; }

# 140 kB: over m_idx's limit, so this insert flushes while the merge is paused
step s2_insert_m	{ INSERT INTO m VALUES (100, 'apple ' || repeat('a ', 70000)); }
# 600 kB: over four times m_idx's limit, so this insert waits for the structure lock VACUUM holds
step s2_insert_big	{ INSERT INTO m VALUES (101, 'apple ' || repeat('b ', 300000)); }
step s2_count_m	{ SELECT count(*), count(DISTINCT id), bool_or(id = 100) AS new_row, bitbm25.test_segments('m_idx'::regclass) AS segments FROM (SELECT id FROM m WHERE body ==> 'apple' OFFSET 0) x; }

session s3
step s3_wake_merge	{ SELECT injection_points_wakeup('bitbm25-merge-before-swap'); }
step s3_wake	{ SELECT injection_points_wakeup('bitbm25-bulkdelete-after-flush'); }
step s3_begin	{ BEGIN; DECLARE cur CURSOR FOR SELECT id, body FROM v WHERE body ==> 'apple'; }
step s3_fetch5	{ FETCH 5 FROM cur; }
step s3_fetch_rest	{ FETCH ALL FROM cur; }
step s3_commit	{ COMMIT; }

session s4
setup
{
	SELECT injection_points_set_local();
	SELECT injection_points_attach('bitbm25-merge-before-swap', 'wait');
}
step s4_vacuum_m	{ VACUUM m; }
teardown	{ SELECT injection_points_detach('bitbm25-merge-before-swap'); }

# insert_during_bulkdelete
permutation s1_delete s1_vacuum s2_insert_v s3_wake s2_count_v
# cic_keeps_rows
permutation s1_cic s2_insert_c s3_wake s2_count_c s2_verify_c
# cursor_across_vacuum (the pause is s1's alone: s2's VACUUM runs through)
permutation s2_delete s3_begin s3_fetch5 s2_vacuum s2_reuse s2_reused s3_fetch_rest s3_commit
# insert_during_merge: the flush's segment stays beside the merged one
permutation s4_vacuum_m s2_insert_m s3_wake_merge s2_count_m
# an insert over the hard limit while ambulkdelete holds the structure lock: it waits, no deadlock
permutation s1_delete_m s1_vacuum_m s2_insert_big(s1_vacuum_m) s3_wake s1_count_m
