# Backpressure (spec "Locks"): an inserter that finds the pending list over four times its limit
# waits for the structure lock, holding no buffer lock, so a flush paused under that lock is a
# wait and never a deadlock. Both rows are found afterwards.

setup
{
	CREATE TABLE f (id int, body text);
	CREATE INDEX f_idx ON f USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
}
teardown	{ DROP TABLE f; }

session s1
setup
{
	SET deadlock_timeout = '100ms';
	SELECT injection_points_set_local();
	SELECT injection_points_attach('bitbm25-flush-after-claim', 'wait');
}
# 140 kB: over the limit, so this insert flushes, and pauses with the structure lock
step s1_insert	{ INSERT INTO f VALUES (1, 'first ' || repeat('a ', 70000)); }
step s1_count	{ SELECT count(*) FROM f WHERE body ==> 'first OR second'; }
step s1_state	{ SELECT bitbm25.test_pending_rows('f_idx'::regclass) AS pending, bitbm25.test_generation('f_idx'::regclass) AS generation; }

session s2
setup		{ SET deadlock_timeout = '100ms'; }
# 460 kB more: over four times the limit, so this one waits for the lock
step s2_insert	{ INSERT INTO f VALUES (2, 'second ' || repeat('b ', 230000)); }

session s3
step s3_wake	{ SELECT injection_points_wakeup('bitbm25-flush-after-claim'); }

permutation s1_insert s2_insert(s1_insert) s3_wake s1_count s1_state
