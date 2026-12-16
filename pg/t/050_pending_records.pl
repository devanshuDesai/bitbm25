# Pending records across binaries and servers (write-path plan R3): an index written by the previous
# release (W0) read and extended with pre-analyzed records, a standby reading them, raw rows past
# the engine's position limits, the previous release refusing a pre-analyzed record cleanly, a
# parked build decoding under the descriptor its view captured (Task 3, C12), and an inserter's
# structure-lock wait timed (Task 3's measure observers). The cases that need W0's install are
# skipped without BITBM25_PREV_INSTALL (a copy of pgrx's 18.7 install with W0 installed into it,
# R3); those that need injection points, on an install without them.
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
	skip 'BITBM25_PREV_INSTALL is not set (the previous release install, R3)', 6 unless $prev;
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
	$primary->wait_for_replay_catchup($standby);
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
		skip 'needs an install built with injection points', 20 if $q->(q{SELECT to_regproc('bitbm25.test_reference_check') IS NULL}) eq 't';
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
		$ins->query_until(qr/started/, "\\echo started\nINSERT INTO f VALUES (1, 'w1', '{\"fresh\": 1}');\n");
		$node->poll_query_until('postgres', q{SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'page' AND relation = 'f_idx'::regclass AND NOT granted}) or die 'the inserter never waited';
		$driver->query_safe(q{SELECT pg_advisory_unlock(42)});
		my $released = $holder->query(q{SELECT 'held'});
		like($released, qr/^\d+(\.\d+)?$/m, 'the holder reports its release time');
		my ($waits, $us) = split /,/, $ins->query_safe(q{SELECT waits || ',' || wait_us FROM bitbm25.measure_waits()});
		is($waits, 1, 'the inserter waited once');
		cmp_ok($us, '>', 0, 'its wait is timed');
		is($q->(q{SELECT count(*) FROM f WHERE body ==> 'w1'}), '1', 'and its row was added');
		$_->quit for ($driver, $holder, $ins);
	}
	$node->stop;
}

# (c) downgrade: W0 refuses a pre-analyzed record with index-corrupted, and the server stays up;
# it reads the raw records this binary writes (pending_analyzed off: texts, values, a jsonb path's
# typed columns, a long body's overflow chain) and answers as this binary does.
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

done_testing();
