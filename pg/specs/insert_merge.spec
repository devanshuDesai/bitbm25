# The inserter's merge and the locks around it (write-path §7; plan Task 10, I3): an inserter's merge
# holds the index's merge lock (page -1, ExclusiveLock) for its whole attempt; VACUUM's
# ambulkdelete and merge_all wait for it, and an inserter that finds it held skips its merge. The
# inserter's session parks at bitbm25-insert-merge-assembly, after its claims' planning and with
# the lock held; the page lock is shown waited for from pg_locks, the session by its
# application_name (the tester names each `isolation/insert_merge/<session>`).
#
# Every table is built the same way: three segments of one size, each from one statement of 32 rows
# of 2,000 bytes and a last of 76,000 (a "unit": it passes the 128 KiB flush limit with its last
# row and so flushes once, at its end, leaving the pending list empty), merge_on_insert set after.
# The inserter's statement is a fourth unit, so its merge takes the newest two segments. The tables
# have vacuum_truncate = off (heap truncation's lock is Postgres's own).

setup
{
	CREATE FUNCTION unit(t regclass, base int) RETURNS void LANGUAGE plpgsql AS $$
	BEGIN
		EXECUTE format('INSERT INTO %s (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = %s THEN 76000 ELSE 2000 END) FROM generate_series(%s, %s) i', t, base + 32, base, base + 32);
	END $$;
	CREATE FUNCTION fixture(t text) RETURNS void LANGUAGE plpgsql AS $$
	BEGIN
		EXECUTE format('CREATE TABLE %I (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off)', t);
		EXECUTE format('CREATE INDEX %I ON %I USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false)', t || '_idx', t);
		PERFORM unit(t::regclass, 1);
		PERFORM unit(t::regclass, 34);
		PERFORM unit(t::regclass, 67);
		-- the three units are one transaction, whose first flush alone writes its segment's cache file
		-- while the option is off, and an inserter's merge takes only segments whose files are there:
		-- the other files are built here
		PERFORM bitbm25.prewarm((t || '_idx')::regclass);
		EXECUTE format('ALTER INDEX %I SET (merge_on_insert = true)', t || '_idx');
	END $$;
	SELECT fixture('m1'), fixture('m2'), fixture('m3'), fixture('m4'), fixture('m5');
	-- m5's merge-off twin, built on the same rows before any is deleted
	CREATE INDEX m5_off ON m5 USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false);
	-- rows of the newest segment, deleted and committed before any session starts (m1, m5); the
	-- words of five of them, and of five that stay, for m5's search
	CREATE TABLE m5_dead AS SELECT split_part(body, ' ', 2) AS w FROM m5 WHERE id BETWEEN 67 AND 98 AND id % 6 = 0;
	CREATE TABLE m5_live AS SELECT split_part(body, ' ', 2) AS w FROM m5 WHERE id BETWEEN 1 AND 32 AND id % 6 = 0;
	DELETE FROM m1 WHERE id BETWEEN 67 AND 98;
	DELETE FROM m5 WHERE id BETWEEN 67 AND 98;
}
teardown { DROP TABLE m1, m2, m3, m4, m5, m5_dead, m5_live; DROP FUNCTION fixture(text), unit(regclass, int); }

# the inserter: parks at -assembly with the merge lock held (attached by a step, detached by the
# wake: a detach that finds no point is an error, so each permutation detaches what it attached)
session s1
setup	{ SELECT injection_points_set_local(); CREATE TEMP TABLE base AS SELECT m.*, bitbm25.backend_flushes() AS flushes FROM bitbm25.backend_merges() m; }
step s1_attach	{ SELECT injection_points_attach('bitbm25-insert-merge-assembly', 'wait'); }
step s1_insert_m1	{ SELECT unit('m1', 100); }
step s1_insert_m2	{ SELECT unit('m2', 100); }
step s1_insert_m3	{ SELECT unit('m3', 100); }
step s1_insert_m5	{ SELECT unit('m5', 100); }
# one statement that flushes several times (3,000 rows of about 340 bytes: a megabyte, over seven
# flushes at 128 KiB), then one cleanup
step s1_copy_m4		{ COPY m4 (body) FROM PROGRAM 'yes "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega alpha beta gamma delta epsilon zeta eta theta iota kappa" | head -n 3000'; }
# this permutation's counters: the session's connection (and its counters) outlive a permutation
step s1_counters	{ SELECT m.attempts - b.attempts AS attempts, m.merges - b.merges AS merges, m.skipped_busy - b.skipped_busy AS skipped_busy, bitbm25.backend_flushes() - b.flushes AS flushes FROM bitbm25.backend_merges() m, base b; }
step s1_counters_m4	{ SELECT m.attempts - b.attempts AS attempts, m.merges - b.merges AS merges, bitbm25.backend_flushes() - b.flushes >= 3 AS flushed_several FROM bitbm25.backend_merges() m, base b; }
teardown	{ DROP TABLE base; }

# VACUUM, parked where each case wants it
session s2
setup	{ SELECT injection_points_set_local(); CREATE TEMP TABLE base AS SELECT merge_lock_wait_ms FROM bitbm25.backend_merges(); }
step s2_attach_bulkdelete	{ SELECT injection_points_attach('bitbm25-bulkdelete-after-flush', 'wait'); }
step s2_attach_cleanup		{ SELECT injection_points_attach('bitbm25-cleanup-before-merge', 'wait'); }
step s2_attach_merge		{ SELECT injection_points_attach('bitbm25-merge-before-swap', 'wait'); }
step s2_vacuum_m1	{ VACUUM (INDEX_CLEANUP on) m1; }
step s2_vacuum_m2	{ VACUUM (INDEX_CLEANUP on) m2; }
step s2_vacuum_m3	{ VACUUM (INDEX_CLEANUP on) m3; }
step s2_vacuum_m5	{ VACUUM (INDEX_CLEANUP on) m5; }
# the time this backend waited blocked on a merge lock, since the permutation began (finding 4: the
# public counter's own producer)
step s2_waited	{ SELECT m.merge_lock_wait_ms > b.merge_lock_wait_ms AS waited_for_the_merge_lock FROM bitbm25.backend_merges() m, base b; }
teardown	{ DROP TABLE base; }

session s3
step s3_waits	{ SELECT l.locktype, l.page, l.mode, l.granted, a.wait_event_type, a.wait_event FROM pg_locks l JOIN pg_stat_activity a USING (pid) WHERE a.application_name = 'isolation/insert_merge/s2' AND NOT l.granted; }
# (the wait event's name alone: its type is InjectionPoint on 18 and Extension on 17)
step s3_s2_at	{ SELECT a.wait_event FROM pg_stat_activity a WHERE a.application_name = 'isolation/insert_merge/s2'; }
step s3_holder	{ SELECT count(*) AS merge_locks_held FROM pg_locks l JOIN pg_stat_activity a USING (pid) WHERE l.locktype = 'page' AND l.page = -1 AND l.mode = 'ExclusiveLock' AND l.granted AND a.application_name = 'isolation/insert_merge/s1'; }
step s3_wake_assembly	{ SELECT injection_points_detach('bitbm25-insert-merge-assembly'), injection_points_wakeup('bitbm25-insert-merge-assembly'); }
step s3_wake_bulkdelete	{ SELECT injection_points_detach('bitbm25-bulkdelete-after-flush'), injection_points_wakeup('bitbm25-bulkdelete-after-flush'); }
step s3_wake_cleanup	{ SELECT injection_points_detach('bitbm25-cleanup-before-merge'), injection_points_wakeup('bitbm25-cleanup-before-merge'); }
step s3_wake_merge	{ SELECT injection_points_detach('bitbm25-merge-before-swap'), injection_points_wakeup('bitbm25-merge-before-swap'); }
step s3_verify_m1	{ SELECT bitbm25.verify('m1_idx'::regclass); }
step s3_verify_m2	{ SELECT bitbm25.verify('m2_idx'::regclass); }
step s3_verify_m3	{ SELECT bitbm25.verify('m3_idx'::regclass); }
step s3_verify_m5	{ SELECT bitbm25.verify('m5_idx'::regclass); }
# m5's merging index answers as its merge-off twin does on every row (M9): any of each row's first
# word, and the five commonest words, compared by rows and score bits
step s3_twin_m5	{ SELECT bitbm25.test_twin_rows('m5_idx'::regclass, 'm5_off'::regclass, ARRAY[(SELECT '[' || string_agg(DISTINCT split_part(body, ' ', 1), ' ') || ']' FROM m5)] || ARRAY(SELECT w FROM m5, regexp_split_to_table(body, ' ') w WHERE w <> '' GROUP BY w ORDER BY count(DISTINCT id) DESC, w LIMIT 5), true) AS twin; }
# none of m5's deleted rows is found, and the live ones are
step s3_search_m5	{ SELECT (SELECT count(*) FROM m5_dead d WHERE bitbm25.test_search('m5_idx'::regclass, d.w, 100) <> '') AS dead_found, (SELECT count(*) FROM m5_live d WHERE bitbm25.test_search('m5_idx'::regclass, d.w, 100) <> '') AS live_found; }

# 1. ambulkdelete waits behind an inserter merge: dead rows committed before s1 starts; s1 parks at
#    -assembly holding the merge lock; s2's VACUUM waits for page -1 (ExclusiveLock) and has not
#    reached bitbm25-bulkdelete-after-flush; once s1's merge is let go, s2 reaches it; then it
#    finishes and the index verifies
permutation s1_attach s2_attach_bulkdelete s1_insert_m1 s3_holder s2_vacuum_m1 s3_waits s3_wake_assembly s3_s2_at s3_wake_bulkdelete s2_waited s3_verify_m1

# 2. merge_all waits behind an inserter merge: no dead rows; s2 reaches bitbm25-cleanup-before-merge,
#    then waits on page -1
permutation s1_attach s2_attach_cleanup s1_insert_m2 s2_vacuum_m2 s3_wake_cleanup s3_waits s3_wake_assembly s2_waited s3_verify_m2

# 3. inserters skip while VACUUM holds the merge lock: s2's merge is parked before its swap, with the
#    lock held; s1's flushing statement finds it busy: skipped_busy = 1, no merge
permutation s2_attach_merge s2_vacuum_m3 s1_insert_m3 s1_counters s3_wake_merge s3_verify_m3

# 4. a COPY that flushes many times does one merge (parked at -assembly once, woken once)
permutation s1_attach s1_copy_m4 s3_wake_assembly s1_counters_m4

# 5. an inserter merge raced against an ambulkdelete whose rows it covers: s2's bulk delete waits for
#    the merge, then excludes the dead rows from the merged output; none is found. After the merge
#    (s2 parked in its bulk delete) and after the VACUUM, the index verifies and answers as its twin
permutation s1_attach s2_attach_bulkdelete s1_insert_m5 s2_vacuum_m5 s3_wake_assembly s3_s2_at s3_verify_m5 s3_twin_m5 s3_wake_bulkdelete s3_verify_m5 s3_twin_m5 s3_search_m5
