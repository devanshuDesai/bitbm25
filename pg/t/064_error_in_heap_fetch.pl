# An ERROR of the heap while an aggregate computed in the index fetches a row there: a page that
# can't be read. heapam lets the last page go before it reads the next, and keeps its number, so the
# fetch must not be ended as the error unwinds: a second ERROR ("buffer ... is not owned by resource
# owner") took the first one's place and jumped over the Rust frames that the first was unwinding.
# After it, the session said "panicking" for good, and each index build there failed. For a count
# and for an aggregate: the page's own error, in the same backend, and what follows it in that session
# (a build, a cancel, the same aggregate over a sound table) is as in any other.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use Time::HiRes qw(time);

my $node = PostgreSQL::Test::Cluster->new('error_in_heap_fetch');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nmax_parallel_workers_per_gather = 0\nmax_parallel_maintenance_workers = 0");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };

# no VACUUM: no page is all-visible, so each match is looked up in the heap
$q->(q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE sound (id int, body text);
	INSERT INTO sound SELECT g, 'w' || g % 10 || ' ' || repeat('x', 100) FROM generate_series(1, 1000) g;
	CREATE TABLE hurt (LIKE sound);
	INSERT INTO hurt SELECT * FROM sound;
	CREATE INDEX sound_idx ON sound USING bitbm25 (body, id);
	CREATE INDEX hurt_idx ON hurt USING bitbm25 (body, id);
	CHECKPOINT;
});
my %statement = (
	count => q{SELECT count(*) FROM %s WHERE body ==> 'w1'},
	sum => q{SELECT sum(id) FROM %s WHERE body ==> 'w1'},
);
my %want = (count => 100, sum => 49600);
for my $name (sort keys %statement) {
	my $sql = sprintf $statement{$name}, 'hurt';
	like($q->("EXPLAIN (COSTS OFF) $sql"), qr/bitbm25 count/, "$name: computed in the index");
	is($q->($sql), $want{$name}, "$name: right while the page is sound");
}

# the heap's second page: its header is no page's
my $file = $node->data_dir . '/' . $q->(q{SELECT pg_relation_filepath('hurt')});
$node->stop;
open my $fh, '+<:raw', $file or die "$file: $!";
seek $fh, 8192, 0 or die $!;
print $fh "\xff" x 64 or die $!;
close $fh or die $!;
$node->start;

for my $name (sort keys %statement) {
	my $log = -s $node->logfile;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->set_query_timer_restart();
	# `$sql` in this session: its output and its stderr
	my $run = sub {
		$s->{stderr} = '';
		my $out = eval { $s->query($_[0]) };
		return defined $out ? ($out, $s->{stderr}) : ('', "psql died: $@");
	};
	my ($pid) = $run->('SELECT pg_backend_pid()');
	for my $try (1, 2) {
		my (undef, $err) = $run->(sprintf $statement{$name}, 'hurt');
		like($err, qr/invalid page in block 1 of relation/, "$name, try $try: the page's error");
		unlike($err, qr/not owned by resource owner/, "$name, try $try: and no other");
	}
	my ($out, $err) = $run->("CREATE INDEX sound_$name ON sound USING bitbm25 (body)");
	is($err, '', "$name: an index is built in the same session");
	($out, $err) = $run->(sprintf $statement{$name}, 'sound');
	is($out, $want{$name}, "$name: and a sound table's rows are counted") or diag($err);
	($out, $err) = $run->('SELECT pg_backend_pid()');
	is($out, $pid, "$name: the same backend") or diag($err);

	$s->{stderr} = '';
	$s->query_until(qr/sleeping/, "\\echo sleeping\nSELECT pg_sleep(30);\n");
	$node->poll_query_until('postgres', "SELECT wait_event = 'PgSleep' FROM pg_stat_activity WHERE pid = $pid") or die 'never seen sleeping';
	my $t0 = time;
	$q->("SELECT pg_cancel_backend($pid)");
	(undef, $err) = $run->(q{SELECT 'woke'});
	like($err, qr/canceling statement due to user request/, "$name: a cancel is heard");
	cmp_ok(time - $t0, '<', 20, "$name: and at once");
	eval { $s->quit };
	ok(!$node->log_contains(qr/TRAP:|terminated by signal|reinitializing/, $log), "$name: no crash and no restart");
}

$node->stop;
done_testing();
