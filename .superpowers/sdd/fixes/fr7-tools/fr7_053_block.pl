# fixes-fr7 (the controller's question on close3b's check17): t/053_pending_parts.pl's last block
# (I22's fresh reference over 12,000 pending rows of 9,000 bytes), FR7_REPS times (default 5) in
# one cluster, each statement timed. The reuse count, which close3b's run lost to its 180 s timer,
# also has its backend's CPU time read from ps before and after, and the load average beside it;
# where it runs past FR7_STALL seconds (default 240), a child samples that backend's stacks
# (`sample`, into FR7_OUT). Each repetition asserts what the block asserts. Copied into a copy's
# pg/t/ and run by fr7-tools/fr7-053.sh.
use strict;
use warnings FATAL => 'all';
use POSIX ();
use Time::HiRes qw(time);
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('parts');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nmax_worker_processes = 16");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
$q->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points});
my ($out, $reps, $stall, $tag) = ($ENV{FR7_OUT} // '.', $ENV{FR7_REPS} // 5, $ENV{FR7_STALL} // 240, $ENV{FR7_TAG} // 'x');
# ps's cputime, [[h:]m:]s.ss, in seconds
my $cpu = sub {
	my $t = `ps -o time= -p $_[0]`;
	$t =~ s/\s//g;
	my $s = 0;
	$s = $s * 60 + $_ for split /:/, $t;
	return $s;
};
my $load = sub { my $l = `sysctl -n vm.loadavg`; $l =~ s/[{}\n]//g; $l =~ s/^\s+|\s+$//g; return $l };
my $timed = sub { my $t0 = time; my @r = $_[0]->(); return (time - $t0, @r) };

for my $k (1 .. $reps) {
	my ($tins) = $timed->(sub { $q->(qq{
		CREATE TABLE fr$k (id int, body text);
		INSERT INTO fr$k VALUES (0, 'seed');
		CREATE INDEX fr${k}_idx ON fr$k USING bitbm25 (body) WITH (max_mutable_segment_size = 2147483647);
		INSERT INTO fr$k SELECT g, 'w' || g % 10 || ' ' || bitbm25.test_entropy_text(g, 9000) FROM generate_series(1, 12000) g;
	}) });
	my $a = $node->background_psql('postgres', on_error_stop => 0);
	$a->set_query_timer_restart();
	my $pid = $a->query_safe('SELECT pg_backend_pid()');
	my ($gen) = $a->query_safe(qq{SELECT generation FROM bitbm25.measure_manifest_state('fr${k}_idx'::regclass)});
	my $tail = $a->query_safe(qq{SELECT ordinal << 16 | lower FROM bitbm25.test_pending_pages('fr${k}_idx'::regclass) ORDER BY ordinal DESC LIMIT 1});
	my $fresh = sub { $q->("SELECT peak || ',' || complete FROM bitbm25.measure_single_reference('fr${k}_idx'::regclass, $gen, -1, $tail)") };
	my ($tref0, $r0) = $timed->($fresh);
	my ($none, $c0) = split /,/, $r0;
	is($c0, 'true', "rep $k: the fresh reference is complete with A holding no parts");
	$a->query_safe('SET bitbm25.enable_pending_reuse = on');
	my ($cpu0, $load0, $done) = ($cpu->($pid), $load->(), "$out/fr7-053-done-$$-$k");
	my $child = fork();
	die "fork: $!" unless defined $child;
	if ($child == 0) {
		sleep $stall;
		exec('sample', $pid, '10', '-file', "$out/fr7-053-stack-$tag-$k.txt") unless -e $done;
		POSIX::_exit(0);
	}
	my ($tcount) = $timed->(sub { $a->query_safe(qq{SELECT count(*) FROM fr$k WHERE body ==> 'w1'}) });
	my ($cpu1, $load1) = ($cpu->($pid), $load->());
	open(my $mark, '>', $done) or die "$done: $!";
	close($mark);
	kill 'KILL', $child;
	waitpid($child, 0);
	unlink $done;
	my $held = $a->query_safe(qq{SELECT sum(cached_len) FROM bitbm25.test_pending_parts('fr${k}_idx'::regclass)});
	cmp_ok($held, '>=', 100_000_000, "rep $k: A holds 100 MB of parts ($held bytes)");
	my ($tref1, $r1) = $timed->($fresh);
	my ($some, $c1) = split /,/, $r1;
	is($c1, 'true', "rep $k: and complete with A holding them");
	cmp_ok(abs($some - $none), '<=', 64 * 1024, "rep $k: its peak is the same within 64 kB ($none, $some)");
	diag(sprintf('fr7-053 rep %d: insert %.1fs, ref0 %.1fs, count %.1fs wall %.1fs backend cpu (load %s -> %s), ref1 %.1fs',
		$k, $tins, $tref0, $tcount, $cpu1 - $cpu0, $load0, $load1, $tref1));
	$a->quit;
	$q->("DROP TABLE fr$k");
}

$node->stop;
done_testing();
