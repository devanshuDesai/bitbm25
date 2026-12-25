# An aggregate computed in the index that passes its memory writes Postgres's temporary files
# (pg/src/scan/spill.rs). What becomes of the files, and of the answer, when the statement ends early
# or the index changes under it: (a) a cancel, (b) a terminated backend, (c) temp_file_limit, (d) a
# savepoint rolled back, (e) a cursor closed, read to its end, and left open by an abort, (f) a
# rescan, (g) parallel settings, (h) temp_tablespaces, (i) a cancel's promptness, (j) VACUUM between
# the index's view and the visibility map, and while the rows are written, on a primary and (k) on a
# standby, (l) rows added and flushed while the rows are written. T61_CASES=<regex on a case's letter> runs the matching cases only (a development aid).
#
# The servers Postgres's tests run on have assertions: a file closed twice, or by another than its
# resource owner, ends the backend there. A file that a statement leaves to its resource owner on
# success is a WARNING in the log, which the last test reads.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use Math::BigInt;

my $cases = $ENV{T61_CASES};
sub wanted { return !defined $cases || $_[0] =~ /$cases/ }

my $node = PostgreSQL::Test::Cluster->new('primary');
$node->init(allows_streaming => 1);
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nrestart_after_crash = off");
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;
	CREATE TABLE t (id int, body text, k int, n numeric(10, 2));
	INSERT INTO t SELECT g, 'x w' || g % 5, g * 7919 % 30011, g % 1000 / 8.0 FROM generate_series(1, 40000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body, id, k, n) WITH (tokenizer = 'whitespace');
	VACUUM ANALYZE t;
});
# plans with enough memory, runs with little: every aggregate below writes temporary files
my $set = q{SET work_mem = '64MB'; SET max_parallel_workers_per_gather = 0; SET bitbm25.test_agg_budget = 262144;};
my $agg = q{SELECT k, count(*), sum(n) FROM t WHERE body ==> 'x' GROUP BY k};
sub digest { return "SELECT count(*) || ' ' || sum(hashtextextended(a::text, 0)) FROM ($_[0]) a" }
my $own = $node->safe_psql('postgres', 'SET bitbm25.enable_aggregate_scan = off; ' . digest($agg));
like($own, qr/^30011 /, "Postgres's own answer");
like($node->safe_psql('postgres', "$set EXPLAIN (ANALYZE) $agg"), qr/Custom Scan \(bitbm25 count\).*Batches: \d+  Memory Usage: \d+kB  Disk Usage: \d+kB/s, 'the aggregate spills');
is($node->safe_psql('postgres', $set . digest($agg)), $own, 'and equals it');

# the temporary files on `$n`, of tablespace `$ts` or the default one
sub files { my ($n, $ts) = @_; return $n->safe_psql('postgres', defined $ts ? "SELECT count(*) FROM pg_ls_tmpdir($ts)" : 'SELECT count(*) FROM pg_ls_tmpdir()') }
is(files($node), 0, 'no file is left');

# a session of `$n` with `$set`, errors shown with their SQLSTATE
sub session {
	my ($n) = @_;
	my $s = $n->background_psql('postgres', on_error_stop => 0);
	$s->set_query_timer_restart();
	$s->query_safe('\set VERBOSITY verbose');
	$s->query_safe($set);
	return $s;
}
# what `$sql` printed on `$s`'s stderr
sub try {
	my ($s, $sql) = @_;
	$s->{stderr} = '';
	$s->query($sql);
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}
# starts `$sql` in `$s` and waits until it is parked at `$point`
sub park {
	my ($n, $s, $point, $sql) = @_;
	$s->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
	$s->query_until(qr/started/, "\\echo started\n$sql;\n\\echo finished\n");
	$n->wait_for_event('client backend', $point);
}
sub wake { my ($n, $point) = @_; $n->safe_psql('postgres', "SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')") }
# what a parked statement of `$s` printed once it ended: its output and its errors
sub finished {
	my ($s) = @_;
	my $out = $s->query_until(qr/finished/, '');
	my $err = $s->{stderr};
	$s->{stderr} = '';
	$out =~ s/\s*finished\s*//;
	return ($out, $err);
}
my @points = ('bitbm25-agg-spill-pass', 'bitbm25-agg-spill-batch');

# (a) a cancel while the rows are written, and while a tape is read back
if (wanted('a')) {
	for my $point (@points) {
		my $s = session($node);
		my $pid = $s->query_safe('SELECT pg_backend_pid()');
		park($node, $s, $point, digest($agg));
		cmp_ok(files($node), '>', 0, "(a) files at $point");
		$node->safe_psql('postgres', "SELECT pg_cancel_backend($pid)");
		my ($out, $err) = finished($s);
		like($err, qr/ERROR:  57014: canceling statement due to user request/, "(a) canceled at $point");
		is(files($node), 0, '(a) and its files are gone');
		$node->safe_psql('postgres', "SELECT injection_points_detach('$point')");
		is($s->query_safe(digest($agg)), $own, '(a) the next statement works');
		$s->quit;
	}
}

# (b) the same with the backend terminated
if (wanted('b')) {
	for my $point (@points) {
		my $s = session($node);
		my $pid = $s->query_safe('SELECT pg_backend_pid()');
		park($node, $s, $point, digest($agg));
		cmp_ok(files($node), '>', 0, "(b) files at $point");
		$node->safe_psql('postgres', "SELECT pg_terminate_backend($pid, 60000)");
		is(files($node), 0, "(b) terminated at $point, its files are gone");
		eval { $s->quit };
		is($node->safe_psql('postgres', $set . digest($agg)), $own, '(b) and the server works');
	}
}

# (c) Postgres's limit, in its own words (17 writes the setting's name without quotes)
if (wanted('c')) {
	my $s = session($node);
	$s->query_safe(q{SET temp_file_limit = '64kB'});
	like(try($s, digest($agg)), qr/ERROR:  53400: temporary file size exceeds "?temp_file_limit"? \(64kB\)/, '(c) temp_file_limit fails the statement');
	is(files($node), 0, '(c) and no file is left');
	$s->query_safe('RESET temp_file_limit');
	is($s->query_safe(digest($agg)), $own, '(c) the next statement works');
	$s->quit;
}

# (d) an error inside a savepoint: the files go with it, not with the transaction
if (wanted('d')) {
	my $s = session($node);
	$s->query_safe(q{BEGIN; SAVEPOINT a; SET LOCAL temp_file_limit = '64kB'});
	like(try($s, digest($agg)), qr/ERROR:  53400/, '(d) the spill fails inside a savepoint');
	$s->query_safe('ROLLBACK TO a');
	is(files($node), 0, '(d) its files are gone while the transaction is open');
	is($s->query_safe(digest($agg)), $own, '(d) a second spill in it is right');
	$s->query_safe('COMMIT');
	$s->quit;
}

# (e) a cursor: closed early, read to its end, and open as its transaction aborts
if (wanted('e')) {
	my $s = session($node);
	my $declare = "SET LOCAL cursor_tuple_fraction = 1; DECLARE c CURSOR FOR $agg";
	my $rows = sub { my $out = $s->query_safe($_[0]); my @r = split /\n/, $out; return scalar @r };
	$s->query_safe("BEGIN; $declare");
	is($rows->('FETCH 10 FROM c'), 10, '(e) ten rows of a cursor');
	cmp_ok(files($node), '>', 0, '(e) the rest wait in files');
	$s->query_safe('CLOSE c');
	is(files($node), 0, '(e) which go with the cursor');
	$s->query_safe("COMMIT; BEGIN; $declare");
	is($rows->('FETCH ALL FROM c'), 30011, '(e) every row of a cursor');
	is(files($node), 0, '(e) no file waits for its end');
	$s->query_safe("COMMIT; BEGIN; $declare");
	is($rows->('FETCH 10 FROM c'), 10, '(e) ten rows again');
	$s->query_safe('ROLLBACK');
	is(files($node), 0, '(e) an abort deletes the files too');
	$s->query_safe("BEGIN; $declare");
	is($rows->('FETCH 10 FROM c'), 10, '(e) and again');
	like(try($s, 'SELECT 1 / 0'), qr/ERROR:  22012/, '(e) an error of another statement');
	$s->query_safe('ROLLBACK');
	is(files($node), 0, '(e) does it as well');
	# a FETCH after a savepoint that is rolled back: the cursor's files aren't the savepoint's
	$s->query_safe("BEGIN; $declare");
	is($rows->('FETCH 10 FROM c'), 10, '(e) before a savepoint');
	$s->query_safe('SAVEPOINT a');
	is($rows->('FETCH 10000 FROM c'), 10000, '(e) in it');
	$s->query_safe('ROLLBACK TO a');
	is($rows->('FETCH ALL FROM c'), 20001, '(e) and after it was rolled back');
	$s->query_safe('COMMIT');
	# WITH HOLD: the commit runs it again from its first row (SCROLL) or to its end, and its files go then
	for my $scroll ('NO SCROLL', 'SCROLL') {
		$s->query_safe("BEGIN; SET LOCAL cursor_tuple_fraction = 1; DECLARE c $scroll CURSOR WITH HOLD FOR SELECT hashtextextended(a::text, 0) FROM ($agg) a");
		my @got = split /\n/, $s->query_safe('FETCH 10 FROM c');
		cmp_ok(files($node), '>', 0, "(e) files of a $scroll cursor WITH HOLD");
		$s->query_safe('COMMIT');
		is(files($node), 0, '(e) which the commit deletes');
		push @got, split /\n/, $s->query_safe('FETCH ALL FROM c');
		my $sum = Math::BigInt->bzero;
		$sum->badd($_) for @got;
		is(@got . " $sum", $own, '(e) every row, once');
		$s->query_safe('CLOSE c');
	}
	$s->quit;
}

# (f) run again for each outer row, before the last row of the run before is read: each run's files go
# with it, and each answers for its own row
if (wanted('f')) {
	my $sql = q{SELECT v.i, a.k, a.c, f.files FROM (VALUES (0), (1), (2), (3), (4)) v(i)
		CROSS JOIN LATERAL (SELECT k, count(*) AS c, sum(n) FROM t WHERE body ==> ('w' || v.i) GROUP BY k LIMIT 3) a
		CROSS JOIN LATERAL (SELECT count(*) AS files FROM pg_ls_tmpdir((1663 + 0 * a.k)::oid)) f};    # (of pg_default, asked again for each row)
	my $nested = "$set SET enable_material = off; SET enable_memoize = off;";
	like($node->safe_psql('postgres', "$nested EXPLAIN (ANALYZE) $sql"), qr/Custom Scan \(bitbm25 count\)[^\n]*loops=5\).*Batches: \d+/s, '(f) five runs of a spilled aggregate');
	my @rows = map { [ split /\|/ ] } split /\n/, $node->safe_psql('postgres', "$nested $sql");
	note("(f) $_->[0]: $_->[1] with $_->[3] files") for @rows;
	is(scalar @rows, 15, '(f) three rows of each');
	my %files;
	$files{ $_->[0] } = $_->[3] for @rows;
	cmp_ok($files{0}, '>', 0, '(f) with files');
	# (how often a run splits its rows varies by one with its hash)
	cmp_ok($files{4}, '<=', $files{0} + 1, "(f) the last run has as many as the first: none is left of those between");
	my $each = q{SELECT v.i, a.* FROM (VALUES (0), (1), (2), (3), (4)) v(i) CROSS JOIN LATERAL (SELECT count(DISTINCT k), md5(array_agg(id ORDER BY id)::text), count(*) FROM t WHERE body ==> ('w' || v.i)) a ORDER BY 1};
	is($node->safe_psql('postgres', "$set SET bitbm25.test_agg_budget = 65536; $each"), $node->safe_psql('postgres', "SET bitbm25.enable_aggregate_scan = off; $each"), '(f) each run answers for its row');
	is(files($node), 0, '(f) no file is left');
}

# (g) settings that put everything they can under a Gather
if (wanted('g')) {
	my $parallel = q{SET debug_parallel_query = on; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0; SET min_parallel_table_scan_size = 0; SET max_parallel_workers_per_gather = 4;};
	my $plan = $node->safe_psql('postgres', "$set $parallel EXPLAIN (COSTS OFF) $agg");
	like($plan, qr/Custom Scan \(bitbm25 count\)/, '(g) the aggregate scan');
	unlike($plan, qr/Gather/, '(g) under no Gather');
	is($node->safe_psql('postgres', $set . $parallel . digest($agg)), $own, '(g) equals');
	my $hash = "$parallel SET enable_sort = off;";
	my $every = 'SELECT k, count(*), sum(n) FROM t GROUP BY k';    # (each row holds x)
	like($node->safe_psql('postgres', "$hash EXPLAIN (COSTS OFF) $every"), qr/Gather.*HashAggregate|HashAggregate.*Gather/s, "(g) Postgres's parallel HashAggregate");
	is($node->safe_psql('postgres', $hash . digest($every)), $own, '(g) gives the same');
}

# (h) temp_tablespaces
if (wanted('h')) {
	my $dir = PostgreSQL::Test::Utils::tempdir;
	$node->safe_psql('postgres', "CREATE TABLESPACE ts LOCATION '$dir'");
	my $ts = $node->safe_psql('postgres', q{SELECT oid FROM pg_tablespace WHERE spcname = 'ts'});
	for my $in ('', 'ts') {
		my $s = session($node);
		$s->query_safe("SET temp_tablespaces = '$in'");
		park($node, $s, 'bitbm25-agg-spill-batch', digest($agg));
		is((files($node) > 0) . '|' . (files($node, $ts) > 0), $in eq '' ? '1|' : '|1', "(h) temp_tablespaces = '$in': the files are there, and there alone");
		wake($node, 'bitbm25-agg-spill-batch');
		my ($out, $err) = finished($s);
		is("$out|$err", "$own|", '(h) the answer');
		$s->quit;
	}
	is(files($node, $ts), 0, '(h) no file is left');
	$node->safe_psql('postgres', 'DROP TABLESPACE ts');    # (a standby on this machine can't have its own)
}

# (i) a cancel that comes with the n-th call on the tapes is seen within a few more, while the rows are
# written and while they are read back. (How many calls a run makes varies by a twentieth with its
# hash's seed: the last cancel comes well before any run's end.)
if (wanted('i')) {
	my $s = session($node);
	my $calls = sub { return $s->query_safe('SELECT bitbm25.test_agg_tape_calls()') };    # (the last run's)
	is($s->query_safe(digest($agg)), $own, '(i) a whole run');
	my $all = $calls->();
	cmp_ok($all, '>', 400, '(i) takes many calls');
	for my $n (20, int($all / 2), int($all * 3 / 4)) {
		$s->query_safe("SET bitbm25.test_cancel_in_spill = $n");
		like(try($s, digest($agg)), qr/ERROR:  57014/, "(i) a cancel at call $n of $all");
		$s->query_safe('SET bitbm25.test_cancel_in_spill = 0');
		cmp_ok($calls->(), '<=', $n + 10, '(i) is seen soon after');
	}
	is(files($node), 0, '(i) no file is left');
	$s->quit;
}

# A table whose every third row was deleted before the statement's snapshot, some of them rows that a key
# would raise on, and not vacuumed: the index holds them and the visibility map marks no page of theirs.
sub dead_rows {
	my ($t) = @_;
	$node->safe_psql('postgres', qq{
		CREATE TABLE $t (id int, body text, f float8) WITH (vacuum_truncate = off);
		INSERT INTO $t SELECT g, 'x', CASE WHEN g % 3000 = 0 THEN 'NaN'::float8 ELSE g END FROM generate_series(1, 40000) g;
		CREATE INDEX ${t}_idx ON $t USING bitbm25 (body, id, f) WITH (tokenizer = 'whitespace', dead_percent_threshold = 0);
		VACUUM ANALYZE $t;
		DELETE FROM $t WHERE id % 3 = 0;
	});
}
my %asked = (
	'groups' => 'SELECT id, count(*), max(f) FROM T WHERE body ==> \'x\' GROUP BY id',
	'one group' => 'SELECT count(DISTINCT id), count(*), sum(id) FROM T WHERE body ==> \'x\'',
	'a key that raises' => 'SELECT width_bucket(f, 0, 40000, 20000), count(DISTINCT id) FROM T WHERE body ==> \'x\' GROUP BY 1',
);
# On `$n`, a primary or its standby: a statement parked with its view of the index open, before it reads
# the visibility map, or with some rows written; then the dead rows leave the index and the heap, whose
# pages are marked all-visible. Its rows are its snapshot's, none of the dead ones, and none twice.
sub vacuumed_under {
	my ($n, $case, $prefix) = @_;
	my $i = 0;
	for my $point ('bitbm25-count-before-vm', 'bitbm25-agg-spill-pass') {
		for my $what (sort keys %asked) {
			my $t = $prefix . $i++;
			dead_rows($t);
			my $sql = digest($asked{$what} =~ s/\bT\b/$t/r);
			my $want = $node->safe_psql('postgres', "SET bitbm25.enable_aggregate_scan = off; $sql");
			$node->wait_for_catchup($n, 'replay', $node->lsn('insert')) if $n != $node;
			my $s = session($n);
			$s->query_safe('SELECT bitbm25.test_count_passes()');    # (each call counts from the last one)
			park($n, $s, $point, $sql);
			$node->safe_psql('postgres', "VACUUM $t; VACUUM $t");
			$node->wait_for_catchup($n, 'replay', $node->lsn('insert')) if $n != $node;
			wake($n, $point);
			my ($out, $err) = finished($s);
			is("$out|$err", "$want|", "($case) $what, vacuumed at $point");
			cmp_ok($s->query_safe('SELECT bitbm25.test_count_passes()'), '>', 1, "($case) after another run");
			is(files($n), 0, "($case) no file is left");
			$s->quit;
		}
	}
}
# (j) on the primary
vacuumed_under($node, 'j', 'vp') if wanted('j');

# (k) on a standby, which spills too
if (wanted('k')) {
	$node->backup('base');
	my $standby = PostgreSQL::Test::Cluster->new('standby');
	$standby->init_from_backup($node, 'base', has_streaming => 1);
	$standby->append_conf('postgresql.conf', "hot_standby_feedback = off\nmax_standby_streaming_delay = 600s");
	$standby->start;
	is($standby->safe_psql('postgres', $set . digest($agg)), $own, "(k) a spilled aggregate on a standby equals the primary's");
	vacuumed_under($standby, 'k', 'vs');
	unlike(slurp_file($standby->logfile), qr/WARNING|TRAP|PANIC/, '(k) and leaves nothing to its resource owner');
	$standby->stop;
}

# (l) rows added and flushed to the index while a statement writes its files: it starts over on the new
# index, and its answer is its snapshot's
if (wanted('l')) {
	$node->safe_psql('postgres', q{
		CREATE TABLE f (id int, body text);
		INSERT INTO f SELECT g, 'x' FROM generate_series(1, 40000) g;
		CREATE INDEX f_idx ON f USING bitbm25 (body, id) WITH (tokenizer = 'whitespace');
		VACUUM ANALYZE f;
	});
	for my $sql ('SELECT id, count(*) FROM f WHERE body ==> \'x\' GROUP BY id', 'SELECT count(DISTINCT id), sum(id) FROM f WHERE body ==> \'x\'') {
		my $want = $node->safe_psql('postgres', 'SET bitbm25.enable_aggregate_scan = off; ' . digest($sql));
		my $s = session($node);
		$s->query_safe('SELECT bitbm25.test_count_passes()');
		park($node, $s, 'bitbm25-agg-spill-pass', digest($sql));
		$node->safe_psql('postgres', q{INSERT INTO f SELECT g, 'x' FROM generate_series(100001, 101000) g; VACUUM f});    # (which flushes them)
		wake($node, 'bitbm25-agg-spill-pass');
		my ($out, $err) = finished($s);
		is("$out|$err", "$want|", '(l) the answer of the snapshot');
		is($s->query_safe('SELECT bitbm25.test_count_passes()'), 2, '(l) after one more run');
		is(files($node), 0, '(l) no file is left');
		isnt($s->query_safe(digest($sql)), $want, '(l) the next statement sees the new rows');
		$s->quit;
	}
}

unlike(slurp_file($node->logfile), qr/WARNING|TRAP|PANIC|was terminated by signal/, 'no statement left a file to its resource owner, and no backend crashed');
$node->stop;
done_testing();
