# A Postgres ERROR raised while the index holds a buffer's content lock (write-path plan Task 9
# Step 0, ruling R34, reviews C7 and C11). errfinish zeroes InterruptHoldoffCount before its
# longjmp, so the buffer released as the Rust frames unwind must not resume interrupts once more
# than they were held. The point `bitbm25-extend-locked`, at the start of `extend` (under the
# exclusive metapage in both callers), raises a native ERROR (injection_points' `error` action):
# (a) VACUUM's cleanup flush claims pages, extending a fresh index's file;
# (b) a fresh index's first pending append extends it;
# each with its positive control, the point never attached. After each: the same backend, no TRAP
# and no restart, the hold-off count 0, a pg_sleep cancelled within 5 s, and, the point detached,
# the statement succeeds and verify is clean. (A crash's restart keeps pg_postmaster_start_time:
# the server log is what shows one.)
# Temporary indexes, whose local buffers take no content lock (C11):
# (c) inserts past a flush, a VACUUM and queries; (d) (a)'s and (b)'s ERRORs: the count stays 0
#     and a cancel is serviced.
# (e) A Rust raise and (f) a native ERROR, each caught by `catching` under the locked metapage (a
#     shared buffer; (f) is the cache sweep's case): the count is as before, no TRAP, a cancel is
#     serviced.
# Needs an install built with injection points (the point and the test functions): skipped
# otherwise.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use Time::HiRes qw(time);

my $node = PostgreSQL::Test::Cluster->new('error_under_buffer');
$node->init;
# restart_after_crash as servers have it (the test clusters' is off): a backend's crash restarts
# the server, and the cases after it still run
$node->append_conf('postgresql.conf', "autovacuum = off\nrestart_after_crash = on\nshared_preload_libraries = 'injection_points'");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
$q->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points});
if ($q->(q{SELECT to_regproc('bitbm25.test_holdoff_count') IS NULL}) eq 't' && !$ENV{BITBM25_INJECTION}) {
	$node->stop;
	plan skip_all => 'needs an install built with injection points';
}
my $point = 'bitbm25-extend-locked';

# A session of its own and its backend's pid.
sub session {
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->set_query_timer_restart();
	return ($s, $s->query_safe('SELECT pg_backend_pid()'));
}

# `$sql` in session `$s`: its output and its stderr; a psql that died (its backend gone) is an
# output of '' and the reason.
sub run_in {
	my ($s, $sql) = @_;
	$s->{stderr} = '';
	my $out = eval { $s->query($sql) };
	return defined $out ? ($out, $s->{stderr}) : ('', "psql died: $@");
}

# Whether a cancel is serviced in session `$s`: a pg_sleep(30) there ends within 5 s of
# pg_cancel_backend from another session, with the cancel's error. Also how it went.
sub cancel_serviced {
	my ($s, $pid) = @_;
	$s->{stderr} = '';
	eval { $s->query_until(qr/sleeping/, "\\echo sleeping\nSELECT pg_sleep(30);\n") } or return (0, "psql died: $@");
	$node->poll_query_until('postgres', "SELECT wait_event = 'PgSleep' FROM pg_stat_activity WHERE pid = $pid") or return (0, 'never seen sleeping');
	my $t0 = time;
	$q->("SELECT pg_cancel_backend($pid)");
	my (undef, $err) = run_in($s, q{SELECT 'woke'});
	my $secs = time - $t0;
	return ($secs < 5 && $err =~ /canceling statement due to user request/, sprintf('%.1f s, stderr: %s', $secs, $err));
}

# What a case does: a fresh table `$t` (temporary with `$temp`) and its index, in the session.
my %shape = (
	# (a) rows pending under the threshold; VACUUM's cleanup flush claims pages for their segment
	flush => {
		setup => sub { "INSERT INTO $_[0] SELECT g, 'w' || g % 10 || ' pending' FROM generate_series(1, 100) g" },
		stmt => sub { "VACUUM $_[0]" },
		check => sub { "SELECT count(*) || ' ' || (bitbm25.index_info('$_[0]_idx'::regclass)->'pending'->>'rows') FROM $_[0] WHERE body ==> 'pending'" },
		want => '100 0',
	},
	# (b) the first row of a fresh index: its append takes the list's first page
	append => {
		setup => sub { '' },
		stmt => sub { "INSERT INTO $_[0] VALUES (1, 'w1 first')" },
		check => sub { "SELECT count(*) FROM $_[0] WHERE body ==> 'first'" },
		want => '1',
	},
);

# One case: `$shape`'s statement on a fresh table `$t`, with the point attached (`$attach`) in
# that session or never.
sub error_case {
	my ($name, $t, $shape, $temp, $attach) = @_;
	my $c = $shape{$shape};
	my ($s, $pid) = session();
	my $log = -s $node->logfile;
	my $create = $temp ? 'CREATE TEMP TABLE' : 'CREATE TABLE';
	$s->query_safe("$create $t (id int, body text); CREATE INDEX ${t}_idx ON $t USING bitbm25 (body)");
	my $setup = $c->{setup}->($t);
	$s->query_safe($setup) if $setup;
	$s->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'error')") if $attach;

	my ($out, $err) = run_in($s, $c->{stmt}->($t));
	if ($attach) {
		like($err, qr/ERROR:  error triggered for injection point \Q$point\E/, "$name: the statement fails with the point's ERROR");
	} else {
		is($err, '', "$name: the statement succeeds");
	}
	($out, $err) = run_in($s, 'SELECT pg_backend_pid()');
	is($out, $pid, "$name: the same backend answers") or diag($err);
	$node->poll_query_until('postgres', 'SELECT true');
	ok(!$node->log_contains(qr/TRAP:|terminated by signal|reinitializing/, $log), "$name: no TRAP, no crash, no restart in the server log");
	($out, $err) = run_in($s, 'SELECT bitbm25.test_holdoff_count()');
	is($out, '0', "$name: the hold-off count is 0") or diag($err);
	my ($ok, $how) = cancel_serviced($s, $pid);
	ok($ok, "$name: a cancel is serviced within 5 s") or diag($how);
	if ($attach) {
		run_in($s, "SELECT injection_points_detach('$point')");
		($out, $err) = run_in($s, $c->{stmt}->($t));
		is($err, '', "$name: detached, the statement succeeds");
	}
	($out, $err) = run_in($s, $c->{check}->($t));
	is($out, $c->{want}, "$name: its rows are found") or diag($err);
	($out, $err) = run_in($s, "SELECT bitbm25.verify('${t}_idx'::regclass)");
	is($err, '', "$name: verify is clean");
	eval { $s->quit };
}

error_case('(a) control', 'a0', 'flush', 0, 0);
error_case('(a)', 'a', 'flush', 0, 1);
error_case('(b) control', 'b0', 'append', 0, 0);
error_case('(b)', 'b', 'append', 0, 1);

# (c) a temporary index's ordinary work: inserts past a flush (at the smallest flush size), a
# DELETE and a VACUUM, queries
{
	my ($s, $pid) = session();
	$s->query_safe(q{
		CREATE TEMP TABLE c (id int, body text);
		CREATE INDEX c_idx ON c USING bitbm25 (body) WITH (max_mutable_segment_size = 131072);
		INSERT INTO c SELECT g, 'w' || g % 10 || ' ' || repeat('pad', 100) FROM generate_series(1, 2000) g;
	});
	cmp_ok($s->query_safe(q{SELECT bitbm25.index_info('c_idx'::regclass)->'segments'->>'count'}), '>', 0, '(c) the inserts flushed');
	$s->query_safe(q{DELETE FROM c WHERE id % 3 = 0; VACUUM c});
	is($s->query_safe(q{SELECT (SELECT count(*) FROM c WHERE body ==> 'w1') = (SELECT count(*) FROM c WHERE body LIKE 'w1 %')}), 't', '(c) queries find the rows');
	$s->query_safe(q{SELECT bitbm25.verify('c_idx'::regclass)});
	my ($out, $err) = run_in($s, 'SELECT bitbm25.test_holdoff_count()');
	is($out, '0', '(c) the hold-off count is 0') or diag($err);
	my ($ok, $how) = cancel_serviced($s, $pid);
	ok($ok, '(c) a cancel is serviced within 5 s') or diag($how);
	$s->quit;
}

# (d) the ERRORs of (a) and (b) on temporary indexes
error_case('(d) flush', 'd_flush', 'flush', 1, 1);
error_case('(d) append', 'd_append', 'append', 1, 1);

# (e) a Rust raise and (f) Postgres's own ERROR (a read past the index file's end), each caught by
# `catching` under the locked metapage, in a transaction that stays open meanwhile. (f) is the cache
# sweep's case: its reads of the metapage and the manifest run under `catching` (cache.rs).
$q->(q{
	CREATE TABLE e (id int, body text);
	CREATE INDEX e_idx ON e USING bitbm25 (body);
	INSERT INTO e SELECT g, 'w' || g % 10 FROM generate_series(1, 10) g;
});
for my $c (['(e)', 'false', qr/^raised under the metapage$/], ['(f)', 'true', qr/could not read block/]) {
	my ($name, $native, $want) = @$c;
	my ($s, $pid) = session();
	my $log = -s $node->logfile;
	$s->query_safe('BEGIN');
	my ($before) = run_in($s, 'SELECT bitbm25.test_holdoff_count()');
	like($before // '', qr/^\d+$/, "$name: the hold-off count before the call is a number");
	my ($out, $err) = run_in($s, "SELECT bitbm25.test_raise_under_buffer('e_idx'::regclass, $native)");
	like($out, $want, "$name: the error is caught") or diag($err);
	($out, $err) = run_in($s, 'SELECT bitbm25.test_holdoff_count()');
	is($out, $before, "$name: the hold-off count is as before the call") or diag($err);
	$node->poll_query_until('postgres', 'SELECT true');
	ok(!$node->log_contains(qr/TRAP:|terminated by signal|reinitializing/, $log), "$name: no TRAP, no crash, no restart in the server log");
	# liveness only: the subtransaction's abort would release a content lock the drop had kept
	my $timed_out = 0;
	my ($ret) = $node->psql('postgres', "INSERT INTO e VALUES (11, 'w1 after $name')", timeout => 30, timed_out => \$timed_out);
	ok(!$timed_out && $ret == 0, "$name: liveness: another session's INSERT completes while the transaction is open");
	run_in($s, 'COMMIT');
	my ($ok, $how) = cancel_serviced($s, $pid);
	ok($ok, "$name: a cancel is serviced within 5 s") or diag($how);
	eval { $s->quit };
}
is($q->(q{SELECT count(*) FROM e WHERE body ==> 'w1'}), '3', '(e), (f): every row is found');

$node->stop;
done_testing();
