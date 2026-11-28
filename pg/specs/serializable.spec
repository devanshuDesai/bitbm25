# SERIALIZABLE (spec "Execution" step 1): a scan and a count each lock the table against inserts
# they would have seen, even when they find nothing. Two transactions that each look for a match,
# find none, and insert one can't both commit.

setup
{
	CREATE TABLE z (id int, body text);
	INSERT INTO z SELECT g, 'pear ' || g FROM generate_series(1, 50) g;
	CREATE INDEX z_idx ON z USING bitbm25 (body) WITH (tokenizer = 'whitespace');
}
teardown	{ DROP TABLE z; }

session s1
step s1_begin	{ BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT 1 AS snapshot_taken; }
step s1_scan	{ SELECT id FROM z WHERE body ==> 'apple'; }
step s1_count	{ SELECT count(*) FROM z WHERE body ==> 'apple'; }
step s1_insert	{ INSERT INTO z VALUES (101, 'apple from one'); }
step s1_commit	{ COMMIT; }

session s2
step s2_begin	{ BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT 1 AS snapshot_taken; }
step s2_scan	{ SELECT id FROM z WHERE body ==> 'apple'; }
step s2_count	{ SELECT count(*) FROM z WHERE body ==> 'apple'; }
step s2_insert	{ INSERT INTO z VALUES (102, 'apple from two'); }
step s2_commit	{ COMMIT; }

session s3
step s3_rows	{ SELECT count(*) FROM z WHERE body ==> 'apple'; }

# write_skew, the row scan
permutation s1_begin s2_begin s1_scan s2_scan s1_insert s2_insert s1_commit s2_commit s3_rows
# s2's insert commits before s1's scan reads
permutation s1_begin s2_begin s2_scan s2_insert s2_commit s1_scan s1_insert s1_commit s3_rows
# write_skew, the count
permutation s1_begin s2_begin s1_count s2_count s1_insert s2_insert s1_commit s2_commit s3_rows
permutation s1_begin s2_begin s2_count s2_insert s2_commit s1_count s1_insert s1_commit s3_rows
