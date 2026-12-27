# Pending records across binaries and servers (write-path plan R3): an index written by the previous
# release (W0) read and extended with pre-analyzed records, a standby reading them, raw rows past
# the engine's position limits, the previous release refusing a pre-analyzed record cleanly, a
# parked build decoding under the descriptor its view captured (Task 3, C12), an inserter's
# structure-lock wait timed (Task 3's measure observers), a standby of this binary following a W0
# primary (Task 4, C4: case (h), as (e) was taken), and a standby reader whose pages replay reused
# mid-read (Task 4, C4: case (f)). The cases that need W0's install are skipped without
# BITBM25_PREV_INSTALL (a copy of pgrx's 18.7 install with W0 installed into it, R3); those that
# need injection points, on an install without them.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $prev = $ENV{BITBM25_PREV_INSTALL};
my @queries = ('w1', 'w2 OR w3', 'apple', 'w4 AND NOT w5', 'needle');
my $qarray = "ARRAY[" . join(',', map { "'$_'" } @queries) . "]";

# The test bindings W0's catalog lacks, bound to this library's symbols (R3).
my $bindings = q{
	CREATE OR REPLACE FUNCTION bitbm25.test_search_bits(index oid, query text, k int) RETURNS text LANGUAGE c AS '$libdir/pg_bitbm25', 'test_search_bits_wrapper';
	CREATE OR REPLACE FUNCTION bitbm25.test_twin_bits(a oid, b oid, queries text[]) RETURNS text LANGUAGE c AS '$libdir/pg_bitbm25', 'test_twin_bits_wrapper';
	CREATE OR REPLACE FUNCTION bitbm25.test_entropy_text(seed int, bytes int) RETURNS text LANGUAGE c AS '$libdir/pg_bitbm25', 'test_entropy_text_wrapper';
	CREATE OR REPLACE FUNCTION bitbm25.test_pending_kinds(index oid) RETURNS text[] LANGUAGE c AS '$libdir/pg_bitbm25', 'test_pending_kinds_wrapper';
};

# t(id, body, n, doc) with two indexes alike (t_a stays raw, t_b is switched), and rows of words.
my $setup = q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text, n int, doc jsonb);
	INSERT INTO t SELECT g, 'w' || g % 10 || ' w' || g % 7 || ' apple', g, jsonb_build_object('a', g, 'b', g % 2 = 0) FROM generate_series(1, 500) g;
	CREATE INDEX t_a ON t USING bitbm25 (body, n, doc) WITH (max_mutable_segment_size = 67108864);
	CREATE INDEX t_b ON t USING bitbm25 (body, n, doc) WITH (max_mutable_segment_size = 67108864);
};
my $more = sub { my ($from) = @_; "INSERT INTO t SELECT g, 'w' || g % 10 || ' later w' || g % 3, g, jsonb_build_object('a', 'x' || g, 'c', g) FROM generate_series($from, $from + 99) g" };

# (a) upgrade: W0 writes raw records, the new binary adds pre-analyzed ones beside them.
SKIP: {
	skip 'BITBM25_PREV_INSTALL is not set (the previous release install, R3)', 12 unless $prev;
	my $old = PostgreSQL::Test::Cluster->new('w0', install_path => $prev);
	$old->init(allows_streaming => 1);
	$old->append_conf('postgresql.conf', 'autovacuum = off');
	$old->start;
	$old->safe_psql('postgres', $setup);
	$old->safe_psql('postgres', $more->(1000));
	$old->safe_psql('postgres', q{INSERT INTO t VALUES (2000, repeat('filler ', 40000) || ' needle', 1, NULL)});
	$old->backup('w0');
	$old->stop;
	my $new = PostgreSQL::Test::Cluster->new('upgraded');
	$new->init_from_backup($old, 'w0');
	$new->append_conf('postgresql.conf', 'autovacuum = off');
	$new->start;
	my $n = sub { $new->safe_psql('postgres', $_[0]) };
	$n->($bindings);
	like($n->(q{SELECT array_to_string(bitbm25.test_pending_kinds('t_b'::regclass), ',')}), qr/^(raw,)*raw\+overflow$/, 'W0 wrote raw records, one an overflow');
	$n->(q{ALTER INDEX t_b SET (pending_analyzed = true)});
	$n->($more->(3000));
	like($n->(q{SELECT array_to_string(bitbm25.test_pending_kinds('t_b'::regclass), ',')}), qr/raw\+overflow(,analyzed){100}$/, 'the new binary appends pre-analyzed records after them');
	is($n->("SELECT bitbm25.test_twin_bits('t_a'::regclass, 't_b'::regclass, $qarray)"), 'ok', 'the mixed list answers as the raw twin');
	$n->('VACUUM t');
	is($n->("SELECT bitbm25.test_twin_bits('t_a'::regclass, 't_b'::regclass, $qarray)"), 'ok', 'and after VACUUM flushed it');
	$n->(q{SELECT bitbm25.verify('t_a'::regclass); SELECT bitbm25.verify('t_b'::regclass)});
	pass('verify is clean');
	is($n->(q{SELECT count(*) FROM t WHERE body ==> 'needle'}), '1', 'the W0 overflow row is found');
	# the catalog step: the version's functions arrive through ALTER EXTENSION .. UPDATE (R22)
	my ($upd_out, $upd_err);
	$new->psql('postgres', 'ALTER EXTENSION pg_bitbm25 UPDATE', stdout => \$upd_out, stderr => \$upd_err, on_error_die => 1);
	is($n->(q{SELECT extversion FROM pg_extension WHERE extname = 'pg_bitbm25'}), '0.1.1', 'the catalog is at 0.1.1');
	like($upd_err, qr/WARNING:  pg_bitbm25 0\.1\.1: restart Postgres before any bitbm25 index is written, unless it was restarted after the new library was installed/, 'the update tells the operator to restart Postgres before any write (M5, item D)');
	# \df: the contract's signatures (the plan's Interface contract: the argument, the result, the volatility and the parallel safety)
	my $sig = sub { $n->(qq{SELECT pg_get_function_identity_arguments(p.oid) || ' -> ' || pg_get_function_result(p.oid) || ' ' || p.provolatile::text || p.proparallel::text FROM pg_proc p WHERE p.pronamespace = 'bitbm25'::regnamespace AND p.proname = '$_[0]'}) };
	is($sig->('segment_count'), 'index regclass -> bigint ss', 'segment_count(index regclass) bigint, stable and parallel safe');
	my @cols = qw(attempts merges no_run deferred_planning skipped_busy output_over_cap interrupted publish_busy refused errored left_over_cap left_excluded left_barrier left_under_target left_singleton left_not_cached left_damaged left_over_budget release_deferred probes maps prepares examined_bytes extended_blocks publish_wait_ms plan_ms merge_lock_wait_ms flushed_segments flushed_bytes structure_waits structure_wait_ms publication_waits);
	my %real = map { $_ => 1 } qw(publish_wait_ms plan_ms merge_lock_wait_ms structure_wait_ms);
	is($sig->('backend_merges'), ' -> TABLE(' . join(', ', map { "$_ " . ($real{$_} ? 'double precision' : 'bigint') } @cols) . ') vr', 'backend_merges() returns the contract\'s 32 columns, volatile and parallel restricted');
	is($n->(q{SELECT bitbm25.segment_count('t_a'::regclass) = (bitbm25.index_info('t_a'::regclass)->'segments'->>'count')::int8}), 't', 'segment_count reads the manifest');
	$n->(q{ALTER INDEX t_b SET (merge_on_insert = true)});
	$n->($more->(5000) . q{; VACUUM t});
	is($n->(q{SELECT attempts >= 0 AND attempts = merges + no_run + deferred_planning + skipped_busy + output_over_cap + interrupted + publish_busy + refused + errored FROM bitbm25.backend_merges()}), 't', 'backend_merges answers after the update');
	$new->stop;
}

# (b) a standby answers exactly over pre-analyzed records, inline and overflow.
{
	my $primary = PostgreSQL::Test::Cluster->new('primary');
	$primary->init(allows_streaming => 1);
	$primary->append_conf('postgresql.conf', 'autovacuum = off');
	$primary->start;
	my $p = sub { $primary->safe_psql('postgres', $_[0]) };
	$p->($setup);
	$p->(q{ALTER INDEX t_b SET (pending_analyzed = true)});
	$primary->backup('base');
	my $standby = PostgreSQL::Test::Cluster->new('standby');
	$standby->init_from_backup($primary, 'base', has_streaming => 1);
	$standby->start;
	$p->($more->(1000));
	$p->(q{INSERT INTO t VALUES (2000, bitbm25.test_entropy_text(3, 200000) || ' needle', 1, NULL)});
	like($p->(q{SELECT array_to_string(bitbm25.test_pending_kinds('t_b'::regclass), ',')}), qr/analyzed\+overflow$/, 'the primary holds pre-analyzed records, one an overflow');
	$primary->wait_for_replay_catchup($standby);
	is($standby->safe_psql('postgres', "SELECT bitbm25.test_twin_bits('t_a'::regclass, 't_b'::regclass, $qarray)"), 'ok', 'the standby answers exactly before the flush');
	$p->('VACUUM t');
	$primary->wait_for_catchup($standby, 'replay', $primary->lsn('insert')); # the flush's WAL has no xid
	is($standby->safe_psql('postgres', "SELECT bitbm25.test_twin_bits('t_a'::regclass, 't_b'::regclass, $qarray)"), 'ok', 'and after the primary flushed them');
	$standby->stop;
	$primary->stop;
}

# (e) raw rows past the position limits (C16), with the limit lowered to 1,000 positions.
{
	my $node = PostgreSQL::Test::Cluster->new('limits');
	$node->init;
	$node->append_conf('postgresql.conf', 'autovacuum = off');
	$node->start;
	my $q = sub { $node->safe_psql('postgres', $_[0]) };
	my $err = sub { my ($ret, $out, $e) = $node->psql('postgres', "\\set VERBOSITY verbose\n$_[0]"); return $e };
	my $eleven = "ARRAY['a','b','c','d','e','f','g','h','i','j','k']";
	$q->(qq{
		CREATE EXTENSION pg_bitbm25;
		CREATE TABLE p (id int, tags text[]);
		CREATE INDEX p_idx ON p USING bitbm25 (tags) WITH (tokenizer = 'whitespace', position_gaps = 'preserve', positions = true, max_mutable_segment_size = 67108864, pending_analyzed = false);
		INSERT INTO p VALUES (1, ARRAY['seed']);
	});
	# 2: a W0-era record: written with the limit unset, kept pending
	$q->("INSERT INTO p VALUES (100, $eleven)");
	my $tid = $q->(q{SELECT ctid FROM p WHERE id = 100});
	$node->append_conf('postgresql.conf', 'bitbm25.test_position_limit = 1000');
	$node->restart;
	# 1: a new raw row past the limit is refused, and nothing else is touched
	$q->(q{CREATE TABLE p1 (LIKE p); CREATE INDEX p1_idx ON p1 USING bitbm25 (tags) WITH (tokenizer = 'whitespace', position_gaps = 'preserve', positions = true, max_mutable_segment_size = 67108864, pending_analyzed = false); INSERT INTO p1 VALUES (1, ARRAY['seed'])});
	like($err->("BEGIN; INSERT INTO p1 VALUES (2, $eleven); COMMIT;"), qr/row-positions-over-limit/, 'a raw row past the limit is refused');
	$q->(q{SELECT bitbm25.test_set_pending_rows('p1_idx'::regclass, 20000)});
	my $flushes = $q->(q{INSERT INTO p1 VALUES (3, ARRAY['x']); SELECT bitbm25.backend_flushes()});
	is($flushes, '1', 'another session flushes');
	is($q->(q{SELECT count(*) FROM p1 WHERE tags ==> 'seed OR x'}), '2', 'and queries');
	$q->(q{VACUUM p1; SELECT bitbm25.verify('p1_idx'::regclass)});
	pass('VACUUM and verify are clean');
	# 2, continued: every reader of the stored row raises the same error
	for my $case (['a query', q{SELECT count(*) FROM p WHERE tags ==> 'a'}],
		['a flush', q{SELECT bitbm25.test_set_pending_rows('p_idx'::regclass, 20000); INSERT INTO p VALUES (2, ARRAY['x'])}],
		['VACUUM', q{VACUUM p}],
		['REINDEX', q{REINDEX INDEX p_idx}]) {
		my $e = $err->($case->[1]);
		like($e, qr/row-positions-over-limit/, "$case->[0] raises row-positions-over-limit");
		like($e, qr/p_idx/, "$case->[0] names the index");
		like($e, qr/\Q$tid\E/, "$case->[0] names the row");
		like($e, qr/REINDEX/, "$case->[0] hints REINDEX");
	}
	$q->(q{DELETE FROM p WHERE id = 100});
	$q->(q{REINDEX INDEX p_idx});
	is($q->(q{SELECT count(*) FROM p WHERE tags ==> 'seed'}), '1', 'once the row is deleted, REINDEX succeeds and the index answers');
	$node->stop;
}

# (d) the captured descriptor (C12; I10): a build parked after its view's capture, while another
# session publishes a newer descriptor (a new jsonb path) and appends a row under it, decodes under
# the descriptor it captured and answers with the captured view: the parked reference's own
# answer equals the answer before the change. Raw and pre-analyzed records, reuse off and on (a
# full build each: a fresh backend). The parallel claimant (the pending part built from the
# leader's entries) is preservation: W0's claimant already decodes under the leader's descriptor.
# (g) an inserter's wait for the structure lock (a descriptor's publication) against a holder that
# releases on a signal: timed by measure_waits.
{
	my $node = PostgreSQL::Test::Cluster->new('captured');
	$node->init;
	$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nmax_worker_processes = 16");
	$node->start;
	my $q = sub { $node->safe_psql('postgres', $_[0]) };
	$q->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points});
	SKIP: {
		skip 'needs an install built with injection points', 21 if $q->(q{SELECT to_regproc('bitbm25.test_reference_check') IS NULL}) eq 't';
		$q->(q{
			CREATE TABLE d (id int, body text, doc jsonb);
			INSERT INTO d SELECT g, 'w' || g % 10 || ' apple', jsonb_build_object('a', g) FROM generate_series(1, 300) g;
			CREATE INDEX d_raw ON d USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864, pending_analyzed = false);
			CREATE INDEX d_an ON d USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864, pending_analyzed = true);
			INSERT INTO d SELECT g, 'w' || g % 10 || ' apple pending', jsonb_build_object('a', g, 'b', g % 3) FROM generate_series(301, 400) g;
		});
		my $n = 0;
		for my $index ('d_raw', 'd_an') {
			for my $reuse ('off', 'on') {
				$n++;
				my $pre = $q->("SELECT bitbm25.test_search_bits('$index'::regclass, 'apple', 1000)");
				my $a = $node->background_psql('postgres', on_error_stop => 0);
				$a->query_safe("SET bitbm25.enable_pending_reuse = $reuse");
				$a->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-pending-before-decode', 'wait')});
				$a->query_until(qr/started/, "\\echo started\nSELECT bitbm25.test_reference_check('$index'::regclass, 'apple');\n");
				$node->wait_for_event('client backend', 'bitbm25-pending-before-decode');
				$q->("INSERT INTO d VALUES (1000 + $n, 'w1 apple late', jsonb_build_object('new$n', $n))");
				like($q->("SELECT split_part(bitbm25.test_pending_json('$index'::regclass), ';', 1)"), qr/\bnew$n\b/, "$index, reuse $reuse: the new path's descriptor is published");
				# the reference reads the list a second time: detached first, so only the build parks
				$q->(q{SELECT injection_points_detach('bitbm25-pending-before-decode')});
				$q->(q{SELECT injection_points_wakeup('bitbm25-pending-before-decode')});
				my $out = $a->query(q{SELECT 'done'});
				my $stderr = $a->{stderr};
				$a->quit;
				unlike($stderr, qr/ERROR/, "$index, reuse $reuse: no error") or diag($stderr);
				like($out, qr/^\Qok $pre\E$/m, "$index, reuse $reuse: the parked build answers with the captured view, as before the change");
			}
		}
		# the parallel claimant
		$q->(q{
			CREATE TABLE dp (id int, body text, doc jsonb) WITH (parallel_workers = 2);
			INSERT INTO dp SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100, jsonb_build_object('a', g) FROM generate_series(1, 20000) g;
			SET maintenance_work_mem = '64MB';
			CREATE INDEX dp_idx ON dp USING bitbm25 (body, doc) WITH (tokenizer = 'whitespace', target_segment_count = 8, max_mutable_segment_size = 67108864);
			INSERT INTO dp SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100, jsonb_build_object('a', g) FROM generate_series(20001, 20500) g;
			ANALYZE dp;
		});
		my $par = 'SET max_parallel_workers_per_gather = 4; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0; SET min_parallel_table_scan_size = 0; '
		  . 'SET bitbm25.max_parallel_workers = 4; SET bitbm25.parallel_min_matches = 0; SET bitbm25.parallel_pending_bytes = 0;';
		# a plain scan (an aggregate above it keeps the plan serial); rows compared sorted
		my $sql = q{SELECT id, bitbm25.score(ctid) FROM dp WHERE body ==> 'w1 OR w2'};
		my $want = join("\n", sort split /\n/, $q->($sql));
		like($q->("$par EXPLAIN (COSTS OFF) $sql"), qr/Gather/, 'the claimant case plans a parallel scan');
		my $a = $node->background_psql('postgres', on_error_stop => 0);
		$a->query_safe($par);
		# the leader's own view built now, so the claimant's read is the first to park
		$a->query_safe($sql);
		$q->(q{SELECT injection_points_attach('bitbm25-pending-before-decode', 'wait')});
		$a->query_until(qr/started/, "\\echo started\n$sql;\n");
		$node->poll_query_until('postgres', q{SELECT count(*) > 0 FROM pg_stat_activity WHERE wait_event = 'bitbm25-pending-before-decode'}) or die 'no claimant parked';
		$q->(q{INSERT INTO dp VALUES (30000, 'w1 late', jsonb_build_object('claimant', 1))});
		$q->(q{SELECT injection_points_detach('bitbm25-pending-before-decode')});
		$q->(q{SELECT injection_points_wakeup('bitbm25-pending-before-decode')});
		my $out = $a->query(q{SELECT 'done'});
		my $stderr = $a->{stderr};
		$a->quit;
		unlike($stderr, qr/ERROR/, 'the parked claimant: no error') or diag($stderr);
		is(join("\n", sort grep { /^\d+\|/ } split /\n/, $out), $want, 'the parked claimant builds under the leader\'s descriptor: the answer before the change');

		# (g)
		$q->(q{CREATE TABLE f (id int, body text, doc jsonb); CREATE INDEX f_idx ON f USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864)});
		my $driver = $node->background_psql('postgres');
		$driver->query_safe(q{SELECT pg_advisory_lock(42)});
		my $holder = $node->background_psql('postgres');
		$holder->query_until(qr/started/, "\\echo started\nSELECT bitbm25.measure_hold_structure_lock('f_idx'::regclass, 42, 0);\n");
		$node->poll_query_until('postgres', q{SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted}) or die 'the holder never waited';
		my $ins = $node->background_psql('postgres');
		is($ins->query_safe(q{SELECT waits || ',' || flushes FROM bitbm25.measure_waits()}), '0,0', 'a fresh backend has waited for nothing');
		my $ipid = $ins->query_safe('SELECT pg_backend_pid()');
		$ins->query_until(qr/started/, "\\echo started\nINSERT INTO f VALUES (1, 'w1', '{\"fresh\": 1}');\n");
		# (it polls for the lock: its wait event, not pg_locks, shows it; Task 8)
		$node->poll_query_until('postgres', qq{SELECT count(*) = 1 FROM pg_stat_activity WHERE pid = $ipid AND wait_event = 'Bitbm25StructureLock'}) or die 'the inserter never waited';
		$driver->query_safe(q{SELECT pg_advisory_unlock(42)});
		my $released = $holder->query(q{SELECT 'held'});
		like($released, qr/^\d+(\.\d+)?$/m, 'the holder reports its release time');
		my ($waits, $us, $extend) = split /,/, $ins->query_safe(q{SELECT waits || ',' || wait_us || ',' || extend_waits FROM bitbm25.measure_waits()});
		is($waits, 1, 'the inserter waited once');
		is($extend, 1, 'to publish its new path');
		cmp_ok($us, '>', 0, 'its wait is timed');
		is($q->(q{SELECT count(*) FROM f WHERE body ==> 'w1'}), '1', 'and its row was added');
		$_->quit for ($driver, $holder, $ins);
	}
	$node->stop;
}

# (c) downgrade: W0 refuses a pre-analyzed record with index-corrupted, and the server stays up;
# it reads the raw records this binary writes (pending_analyzed off with rows whose length bounds
# their positions, since off stores other rows analyzed: pg/README.md, "How it stores and
# maintains the index"; texts, values, a jsonb path's typed columns, a long body's overflow chain)
# and answers as this binary does.
SKIP: {
	skip 'BITBM25_PREV_INSTALL is not set (the previous release install, R3)', 11 unless $prev;
	my $new = PostgreSQL::Test::Cluster->new('newer');
	$new->init(allows_streaming => 1);
	$new->append_conf('postgresql.conf', 'autovacuum = off');
	$new->start;
	$new->safe_psql('postgres', q{
		CREATE EXTENSION pg_bitbm25;
		CREATE TABLE d1 (id int, body text); CREATE INDEX d1_idx ON d1 USING bitbm25 (body) WITH (pending_analyzed = true);
		CREATE TABLE d2 (id int, body text); CREATE INDEX d2_idx ON d2 USING bitbm25 (body) WITH (pending_analyzed = true);
		INSERT INTO d1 VALUES (1, 'inline analyzed');
		INSERT INTO d2 VALUES (1, bitbm25.test_entropy_text(4, 200000));
		ALTER INDEX d1_idx RESET (pending_analyzed); ALTER INDEX d2_idx RESET (pending_analyzed);
		CREATE TABLE d3 (id int, body text, n int, doc jsonb); CREATE INDEX d3_idx ON d3 USING bitbm25 (body, n, doc);
		INSERT INTO d3 VALUES (1, 'w1 w2', 3, '{"a": 1}'), (2, NULL, NULL, '{"a": "x"}'), (3, '', 5, NULL);
		INSERT INTO d3 VALUES (4, 'w1 ' || bitbm25.test_entropy_text(9, 200000), 9, '{"a": "x y"}');
		CHECKPOINT;
	});
	is($new->safe_psql('postgres', q{SELECT array_to_string(bitbm25.test_pending_kinds('d3_idx'::regclass), ',')}), 'raw,raw,raw,raw+overflow', 'd3 holds raw records, one with an overflow chain');
	my @raw = (q{SELECT array_agg(id ORDER BY id) FROM d3 WHERE body ==> 'w1'}, q{SELECT array_agg(id ORDER BY id) FROM d3 WHERE doc->>'a' ==> 'x' AND n IS DISTINCT FROM 3});
	my %want = map { $_ => $new->safe_psql('postgres', $_) } @raw;
	$new->backup('newer');
	$new->stop;
	my $old = PostgreSQL::Test::Cluster->new('w0again', install_path => $prev);
	$old->init_from_backup($new, 'newer');
	$old->start;
	my $started = $old->safe_psql('postgres', 'SELECT pg_postmaster_start_time()');
	# the newer catalog gives ==> a support function that W0's library lacks: it says so. (What W0 does with the
	# index is asked without it, as in a database that wasn't updated.)
	my (undef, undef, $lacks) = $old->psql('postgres', q{SELECT count(*) FROM d3 WHERE body ==> 'w1'});
	like($lacks, qr/could not find function "bitbm25_match_support"/, "W0 refuses a ==> of the newer catalog");
	$old->safe_psql('postgres', q{UPDATE pg_proc SET prosupport = 0 WHERE prosupport = 'bitbm25.match_support'::regproc});
	for my $t ('d1', 'd2') {
		my ($ret, $out, $e) = $old->psql('postgres', "\\set VERBOSITY verbose\nSELECT count(*) FROM $t WHERE body ==> 'inline'");
		like($e, qr/index-corrupted/, "W0 reads $t\'s record as index-corrupted");
		like($e, qr/2147483648/, "its DETAIL names 2147483648 + paths");
		note($e);
		is($old->safe_psql('postgres', 'SELECT 1'), '1', "the server answers after $t");
	}
	is($old->safe_psql('postgres', $_), $want{$_}, "W0 reads the raw records: $_ ($want{$_})") for @raw;
	is($old->safe_psql('postgres', 'SELECT pg_postmaster_start_time()'), $started, 'no backend crashed');
	my $log = slurp_file($old->logfile);
	unlike($log, qr/out of memory|terminated by signal/, 'the log has no out of memory and no crash');
	$old->stop;
}

# (h) mixed versions (C4): a W0 primary and a standby running this binary, made by pg_basebackup;
# the primary inserts, flushes and inserts again many times, a reuse-on session on the standby
# queries after each catch-up, and with writes paused and replay caught up the standby's (id,
# score bits) for 20 queries equal the primary's.
SKIP: {
	skip 'BITBM25_PREV_INSTALL is not set (the previous release install, R3)', 3 unless $prev;
	my $old = PostgreSQL::Test::Cluster->new('h_w0', install_path => $prev);
	$old->init(allows_streaming => 1);
	$old->append_conf('postgresql.conf', 'autovacuum = off');
	$old->start;
	my $o = sub { $old->safe_psql('postgres', $_[0]) };
	$o->(q{
		CREATE EXTENSION pg_bitbm25;
		CREATE TABLE h (id int, body text, doc jsonb);
		INSERT INTO h SELECT g, 'w' || g % 20 || ' w' || g % 7 || ' base', jsonb_build_object('a', g) FROM generate_series(1, 500) g;
		CREATE INDEX h_idx ON h USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864);
	});
	$old->backup('h_base');
	my $standby = PostgreSQL::Test::Cluster->new('h_new');
	$standby->init_from_backup($old, 'h_base', has_streaming => 1);
	$standby->start;
	my $r = $standby->background_psql('postgres', on_error_stop => 0);
	$r->set_query_timer_restart();
	$r->query_safe('SET bitbm25.enable_pending_reuse = on');
	my @hq = map { "w$_ OR v" . ($_ % 5) } 0 .. 19;
	my $id = 1000;
	my $clean = 1;
	for my $round (1 .. 8) {
		for my $batch (1 .. 3) {
			$o->("INSERT INTO h SELECT g, 'w' || g % 20 || ' v' || g % 5 || ' r$round', jsonb_build_object('b', g % 3) FROM generate_series($id, $id + 39) g");
			$id += 40;
			$old->wait_for_replay_catchup($standby);
			$r->query("SELECT count(*) FROM h WHERE body ==> 'w$batch OR v$round'");
			$clean &&= $r->{stderr} !~ /ERROR/;
		}
		$o->('VACUUM h') if $round % 2 == 0;
	}
	ok($clean, 'the standby\'s reuse-on session queried after every catch-up without an error') or diag($r->{stderr});
	$old->wait_for_catchup($standby, 'replay', $old->lsn('insert')); # VACUUM's last WAL too (no xid)
	my ($same, $first) = (1, '');
	for my $w (@hq) {
		my $sql = "SELECT id || ':' || encode(float4send(bitbm25.score(ctid)), 'hex') FROM h WHERE body ==> '$w' ORDER BY bitbm25.score(ctid) DESC, id";
		my ($a, $b) = ($o->($sql), $r->query_safe($sql));
		next if $a eq $b;
		($same, $first) = (0, $w) if $same;
	}
	ok($same, 'the standby\'s (id, score bits) equal the W0 primary\'s for 20 queries') or diag("first difference: $first");
	isnt($r->query_safe(q{SELECT count(*) FROM h WHERE body ==> 'v1'}), '0', 'and the pending rows are found');
	$r->quit;
	$standby->stop;
	$old->stop;
}

# (f) the in-progress standby check (C4; parent ruling (b)). On a standby with hot_standby_feedback
# off, a reader R parks before reading X, the second of the list's pages (at least three, records
# all one length: raw rows of fixed-length text). On the primary the list is flushed past its old
# tail and its pages recycled, the empty list renumbered to X's ordinal - 1, and rows of the same
# length appended into the captured blocks (test_pending_alloc_blocks) until the list ends at the
# captured tail: the replacement has the captured shape. The generation advances by the flushes
# 2^32 appended pages would imply. R wakes, reads the replacement, and the completion check refuses it: a
# serial query opens its view again and answers for its snapshot, and a parallel worker, which must read the
# range its leader named, raises 40001 (replica-page-reused), and a retry is exact. Flushes are an inserter's (the row count set over
# the threshold) and pages recycle through test_recycle (VACUUM's Recycle swap): a VACUUM of the
# heap would mark the new rows' pages all-visible, whose replay conflicts with R's snapshot and
# cancels R for another reason.
{
	my $primary = PostgreSQL::Test::Cluster->new('f_primary');
	$primary->init(allows_streaming => 1);
	$primary->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nmax_worker_processes = 16\nmax_wal_senders = 10");
	$primary->start;
	my $p = sub { $primary->safe_psql('postgres', $_[0]) };
	$p->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points});
	SKIP: {
		skip 'needs an install built with injection points', 60 if $p->(q{SELECT to_regproc('bitbm25.test_pending_pages') IS NULL}) eq 't';
		$primary->backup('f_base');
		my $new_standby = sub {
			my ($name) = @_;
			my $s = PostgreSQL::Test::Cluster->new($name);
			$s->init_from_backup($primary, 'f_base', has_streaming => 1);
			$s->append_conf('postgresql.conf', "hot_standby_feedback = off\nshared_preload_libraries = 'injection_points'\nmax_worker_processes = 16");
			$s->start;
			return $s;
		};
		my $standby = $new_standby->('f_standby');
		my $body = q{'r' || lpad(g::text, 7, '0') || ' w' || g % 10 || ' ' || repeat('fill ', 60)};
		my $query = sub { my ($t) = @_; "SELECT id || ':' || encode(float4send(bitbm25.score(ctid)), 'hex') FROM $t WHERE body ==> 'fill OR w3' ORDER BY id" };
		# a plain scan for the parallel case (a computed select list keeps the scan serial); rows
		# compared sorted, scores as float4's exact text
		my $plain = sub { my ($t) = @_; "SELECT id, bitbm25.score(ctid) FROM $t WHERE body ==> 'fill OR w3'" };
		my $canon = sub { join("\n", sort grep { /^\d+[:|]/ } split /\n/, $_[0]) };
		# one worker, the leader not participating: planned for two (a plan of one worker alone
		# costs what the serial scan does, and the planner keeps that), launched as one
		# (max_parallel_workers), so the one worker claims every part, the kind-2 one too
		my $par = 'SET max_parallel_workers_per_gather = 2; SET bitbm25.max_parallel_workers = 2; SET max_parallel_workers = 1; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0; '
		  . 'SET min_parallel_table_scan_size = 0; SET bitbm25.parallel_min_matches = 0; SET parallel_leader_participation = off; SET bitbm25.parallel_pending_bytes = 0;';

		# a call that counts its terms' rows in the pending list, a record at a time, building nothing
		my $snippet = sub { my ($t) = @_; "SELECT '0:' || bitbm25.snippets_bound('fill xxxxxxxxxx w3 yyyyyyyyyy base', '<b>', '</b>', 10, 0, 0, 'score', ARRAY['fill OR w3 OR base'], '${t}_idx'::regclass, 1::int2, NULL)::text" };

		# one case on table $t: %o names its variant (skip_check, promote, other_chain, kind2,
		# inside, snippet), and $s the standby it runs on
		my $case = sub {
			my ($t, $s, %o) = @_;
			my $idx = "${t}_idx";
			my $what = join(',', sort grep { $o{$_} } keys %o) || 'plain';
			my $sql = $o{kind2} ? $plain->($t) : $o{snippet} ? $snippet->($t) : $query->($t);
			my $base = $o{kind2} ? 20000 : 300;
			$p->(qq{
				CREATE TABLE $t (id int, body text);
				INSERT INTO $t SELECT g, 'w' || g % 10 || ' fill base' FROM generate_series(1, $base) g;
				SET maintenance_work_mem = '64MB';
				CREATE INDEX $idx ON $t USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864, pending_analyzed = false, target_segment_count = 3);
				INSERT INTO $t SELECT g, $body FROM generate_series(100001, 100080) g;
				ANALYZE $t;
			});
			$primary->wait_for_replay_catchup($s);
			my @pages = map { [split /\|/] } split /\n/, $s->safe_psql('postgres', "SELECT ordinal, block, lower FROM bitbm25.test_pending_pages('$idx'::regclass)");
			cmp_ok(scalar @pages, '>=', 3, "$what: the list has at least three pages");
			my $rows = 80;
			my $sum = 0;
			$sum += $_->[2] for @pages;
			my $len = $sum / $rows;
			is($len, int($len), "$what: every record is $len bytes");
			my ($k, $n_tail) = ($pages[0][2] / $len, $pages[-1][2] / $len);
			# X, the list's second page, read on the primary (not from @pages, the standby's walk)
			my ($ox, $x) = split /\|/, $p->("SELECT ordinal, block FROM bitbm25.test_pending_pages('$idx'::regclass) OFFSET 1 LIMIT 1");
			my @captured = map { $_->[1] } @pages[1 .. $#pages];

			# R parks before reading X
			my $r = $s->background_psql('postgres', on_error_stop => 0);
			$r->set_query_timer_restart();
			my $rpid = $r->query_safe('SELECT pg_backend_pid()');
			$r->query_safe("\\set VERBOSITY verbose\nSET log_min_messages = debug1");
			my $log0 = -s $s->logfile;
			$r->query_safe('SET bitbm25.test_skip_completion_check = on') if $o{skip_check};
			if ($o{kind2}) {
				$r->query_safe($par);
				$r->query_safe($sql); # the leader's own view prewarmed: it never reads X itself
				like($r->query_safe("EXPLAIN (COSTS OFF) $sql"), qr/Gather/, "$what: a parallel plan");
				$r->query_safe("SET bitbm25.test_pause_worker = 1; SET bitbm25.test_pending_target_block = $x");
				$s->safe_psql('postgres', q{SELECT injection_points_attach('bitbm25-pending-before-page', 'wait')});
			} else {
				$r->query_safe("SET bitbm25.test_pending_target_block = $x");
				$r->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-pending-before-page', 'wait')});
			}
			$r->query_until(qr/started/, "\\echo started\n$sql;\n");
			if ($o{kind2}) {
				$s->poll_query_until('postgres', q{SELECT count(*) = 1 FROM pg_stat_activity WHERE wait_event = 'bitbm25-pending-before-page'}) or die 'no participant parked';
				is($s->safe_psql('postgres', q{SELECT backend_type || ',' || (leader_pid = } . $rpid . q{)::text FROM pg_stat_activity WHERE wait_event = 'bitbm25-pending-before-page'}),
					'parallel worker,true', "$what: the parked process is R's parallel worker");
				my ($head, $tail) = split /\|/, $s->safe_psql('postgres', "SELECT head >> 16, tail >> 16 FROM bitbm25.measure_manifest_state('$idx'::regclass)");
				ok($head < $ox && $ox <= $tail, "$what: X (ordinal $ox) is in the kind-2 range the standby's metapage names, past its head page ($head), not past its tail page ($tail)");
			} else {
				$s->wait_for_event('client backend', 'bitbm25-pending-before-page');
			}

			# the replacement, on the primary
			my @tids;
			my $flush = sub { $p->("SELECT bitbm25.test_set_pending_rows('$idx'::regclass, 16384); INSERT INTO $t SELECT g, $body FROM generate_series($_[0], $_[0]) g; SELECT bitbm25.test_set_pending_rows('$idx'::regclass, 0)") };
			if ($o{other_chain}) {
				$flush->(200001); # the list leaves X, so another chain's stamp there damages nothing
				$p->("SELECT bitbm25.test_corrupt_stamp('$idx'::regclass, $x)");
			} elsif (!$o{inside}) {
				$flush->(200001);
				my $fill = $k - $n_tail - 1;
				$p->("INSERT INTO $t SELECT g, $body FROM generate_series(200002, 200001 + $fill) g") if $fill > 0;
				$flush->(300001); # the old tail page full: this row starts a new page, the list moves off it
				$p->('SELECT pg_current_xact_id()');
				$p->("SELECT bitbm25.test_recycle('$idx'::regclass)");
				is($p->("SELECT bool_and(bitbm25.test_is_free('$idx'::regclass, b)) FROM unnest(ARRAY[" . join(',', @captured) . "]) b"), 't', "$what: X and every later captured block are free");
				my @empty = map { [split /\|/] } split /\n/, $p->("SELECT ordinal, block, lower FROM bitbm25.test_pending_pages('$idx'::regclass)");
				$p->("SELECT bitbm25.test_set_pending_ordinal('$idx'::regclass, " . ($ox - 1) . ")");
				my $r_n = $empty[-1][2] / $len;
				my $to_x = $k - $r_n;
				my $n = $to_x + (@captured - 1) * $k + $n_tail;
				$p->("SET bitbm25.test_pending_alloc_blocks = '" . join(',', @captured) . "'; INSERT INTO $t SELECT g, $body FROM generate_series(400001, 400000 + $n) g");
				my @now = map { [split /\|/] } split /\n/, $p->("SELECT ordinal, block, lower FROM bitbm25.test_pending_pages('$idx'::regclass)");
				is(join(';', map { join(',', @$_) } @now[1 .. $#now]), join(';', map { join(',', @$_) } @pages[1 .. $#pages]), "$what: the replacement has the captured shape, page by page");
				@tids = map { /\((\d+,\d+)\)/ ? $1 : () } split /\n/, $p->("SELECT ctid FROM $t WHERE id > 400000 + $to_x ORDER BY id");
			}
			my $blocks = $p->("SELECT bitbm25.test_blocks('$idx'::regclass)");
			my $n = $o{inside} ? int(2**31 / $blocks) - 2 : int((2**32 + $blocks - 1) / $blocks);
			$p->("SELECT bitbm25.test_advance_generation('$idx'::regclass, $n)");
			# to the insert position: a test hook's Generic WAL commits with no xid and so isn't
			# flushed at commit, and the flush position replay catches up to may precede it
			$primary->wait_for_catchup($s, 'replay', $primary->lsn('insert'));
			$s->promote if $o{promote};

			# R wakes
			$s->safe_psql('postgres', q{SELECT injection_points_detach('bitbm25-pending-before-page'); SELECT injection_points_wakeup('bitbm25-pending-before-page')});
			$s->safe_psql('postgres', q{SELECT bitbm25.test_release_worker(1)}) if $o{kind2};
			my $out = $r->query(q{SELECT 'woke'});
			my $err = $r->{stderr};
			if ($o{skip_check}) {
				unlike($err, qr/ERROR/, "$what: no completion check, no error") or diag($err);
				my %read = map { $_ => 1 } ($r->query_safe('SELECT bitbm25.test_last_pending_tids()') =~ /\((\d+,\d+)\)/g);
				my @missed = grep { !$read{$_} } @tids;
				ok(@tids > 0 && !@missed, "$what: R decoded the replacement rows (" . scalar(@tids) . ' of them)') or diag("missed @missed");
			} elsif ($o{inside}) {
				unlike($err, qr/ERROR/, "$what: inside the window, no retry") or diag($err);
				is($canon->($out), $canon->($p->($sql)), "$what: and the answer exact");
			} else {
				my $again = () = slurp_file($s->logfile, $log0) =~ /DEBUG:  bitbm25: reading index $idx again.*\n/g;
				if ($o{kind2}) {
					like($err, qr/ERROR:\s+40001: replay may have reused pages/, "$what: R raises replica-page-reused (40001)") or diag($err);
					unlike($err, qr/index-corrupted/, "$what: not index-corrupted");
					is($again, 0, "$what: a worker reads its leader's range and no other");
				} else {
					# its rows are its snapshot's, and their scores those of the statistics the index has now
					unlike($err, qr/ERROR/, "$what: R opens its view again, with no error") or diag($err);
					is($canon->($out), join("\n", grep { /^(\d+)/ && $1 <= 100080 } split /\n/, $canon->($p->($sql))), "$what: and answers exactly for its snapshot");
					is($again, 1, "$what: after reading the index again once");
				}
				$r->{stderr} = ''; # the woken statement's error, read with 'woke'
				$r->query_safe('RESET bitbm25.test_pending_target_block; RESET bitbm25.test_pause_worker');
				is($canon->($r->query_safe($sql)), $canon->($p->($sql)), "$what: the same statement after it is exact");
			}
			$r->quit;
		};

		$case->('f1', $standby);
		$case->('f2', $standby, skip_check => 1);
		$case->('f3', $standby, kind2 => 1);
		$case->('f4', $standby, kind2 => 1, skip_check => 1);
		$case->('f5', $standby, inside => 1);
		$case->('f8', $standby, snippet => 1);
		# 8: a fresh large-index reader: same generation accepted at any size
		$primary->wait_for_replay_catchup($standby);
		is($standby->safe_psql('postgres', q{SET bitbm25.test_validity_blocks = '4294967295'; } . $query->('f5')), $p->($query->('f5')), 'a fresh reader of a 2^32 - 1 block index: exact, no retry');
		$standby->stop;
		# 6: promotion while R is parked; then X replaced by another chain's page
		my $s6 = $new_standby->('f_promoted');
		$case->('f6', $s6, promote => 1);
		$s6->stop;
		my $s7 = $new_standby->('f_promoted_chain');
		$case->('f7', $s7, promote => 1, other_chain => 1);
		$s7->stop;
	}
	$primary->stop;
}

done_testing();
