# Cache files under concurrency (lead decision 24, D3; spec "Cache files"):
# (a) the publisher writes a segment's cache file before the segment is visible: after a flush, and
#     after a VACUUM merge's swap (the VACUUM paused there), a fresh backend's first query builds
#     nothing;
# (b) a file that must still be built has one builder: the others wait for it under the wait event
#     Bitbm25CacheFileWait, their wait ends on statement_timeout or a cancel, and a builder
#     cancelled mid-build leaves its file to the next waiter; writing and syncing a file report wait
#     events of their own;
# (c) a publication that crashes after writing its file and before its swap leaves an orphan the
#     sweep removes, and the index answers as before.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use File::Path qw(rmtree);

my $node = PostgreSQL::Test::Cluster->new('cache_files');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'");
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
$sql->(q{
	CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points; CREATE TABLE wal_flush (x int);
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 20000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
	CREATE TABLE u (id int, body text);
	INSERT INTO u SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 20000) g;
	CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	ANALYZE t; ANALYZE u;
});
my $cache = $node->data_dir . '/bitbm25_cache';
my $segments = sub { $sql->("SELECT bitbm25.index_info('$_[0]'::regclass)->'segments'->>'count'") };
my $flushing = sub { $sql->("INSERT INTO t VALUES ($_[0], 'flushed w1 ' || repeat('pad ', 35000))") };
my $q = q{SELECT id FROM t WHERE body ==> 'w1 OR flushed' ORDER BY bitbm25.score(ctid) DESC LIMIT 10};

# a new connection's first query: (EXPLAIN's Cache Files Built, this backend's files mapped and built
# over the whole statement, planning included)
sub first_query
{
	my $out = $sql->("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) $q; SELECT bitbm25.test_cache_files()");
	my ($explained) = $out =~ /Cache Files Built: (\d+)/;
	my ($mapped, $built) = (split /\n/, $out)[-1] =~ /^(\d+) (\d+)$/;
	return ($explained, $mapped, $built);
}

# ---- (a) the publisher writes the file ----
# (nothing that opens the index's view, as index_info does, runs between a publication and the
# first query: it would build the file itself)
$sql->($q);
$flushing->(100001);
my ($explained, $mapped, $built) = first_query();
is($built, '0', '(a) after a flush, a fresh backend builds no cache file');
is($explained, '0', '(a) and EXPLAIN reports Cache Files Built: 0');
cmp_ok($mapped, '>=', 2, '(a) it maps both segments\' files');
is($segments->('t_idx'), '2', '(a) the insert had flushed');

$flushing->(100002);
$flushing->(100003);
my $before = $segments->('t_idx');
my $vacuum = $node->background_psql('postgres');
$vacuum->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-merge-after-swap', 'wait')});
$vacuum->query_until(qr/go/, "\\echo go\nVACUUM t;\n");
$node->wait_for_event('client backend', 'bitbm25-merge-after-swap');
($explained, $mapped, $built) = first_query();
is($built, '0', '(a) after a merge, a fresh backend builds no cache file (before the VACUUM has mapped it)');
is($explained, '0', '(a) and EXPLAIN reports Cache Files Built: 0');
cmp_ok($segments->('t_idx'), '<', $before, '(a) VACUUM had merged, and waits after its swap');
cmp_ok($mapped, '>=', $segments->('t_idx'), '(a) the first query mapped every segment\'s file');
$sql->(q{SELECT injection_points_detach('bitbm25-merge-after-swap'); SELECT injection_points_wakeup('bitbm25-merge-after-swap')});
$vacuum->query_until(qr/done/, "\\echo done\n");
$vacuum->quit;
$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});

# ---- (b) one builder per file ----
my $uq = q{SELECT bitbm25.test_search('u_idx'::regclass, 'w1 OR w2', 10)};
my $want = $sql->($uq);
is($segments->('u_idx'), '1', '(b) u_idx has one segment');
my $unode = $sql->(q{SELECT pg_relation_filenode('u_idx')});
my $point = 'bitbm25-cache-build-after-copy';
# u_idx's cache files deleted (the cache's stamp kept: a fresh cache's first backends may wipe it once)
my $wipe = sub { unlink glob("$cache/*/*/$unode-*/*.seg") or die "no cache file of u_idx" };

# a session whose next search builds u_idx's file and stops at $point, holding it; (session, pid)
sub paused_builder
{
	$wipe->();
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	my $pid = $s->query_safe('SELECT pg_backend_pid()');
	$s->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
	$s->query_until(qr/started/, "\\echo started\n$uq;\n");
	$node->wait_for_event('client backend', $point);
	return ($s, $pid);
}
# a session searching u_idx behind the builder, seen waiting; (session, pid)
sub waiter
{
	my ($setup) = @_;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	my $pid = $s->query_safe('SELECT pg_backend_pid()');
	$s->query_safe($setup) if $setup;
	$s->query_until(qr/started/, "\\echo started\n$uq;\n");
	ok($node->poll_query_until('postgres', "SELECT wait_event_type = 'Extension' AND wait_event = 'Bitbm25CacheFileWait' FROM pg_stat_activity WHERE pid = $pid"),
		'(b) the second backend waits for the builder, under the wait event Bitbm25CacheFileWait');
	return ($s, $pid);
}
# a session's search finished: (its result, the cache files its backend built, its stderr)
sub finish
{
	my ($s) = @_;
	my ($out) = $s->query('SELECT bitbm25.test_cache_files()');
	my $err = $s->{stderr};
	$s->quit;
	my @lines = split /\n/, $out;
	my (undef, $built) = ($lines[-1] // '') =~ /^(\d+) (\d+)$/;
	return (@lines >= 2 ? $lines[-2] : undef, $built, $err);
}
my $release = sub { $sql->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')") };

# two backends racing on a missing file: one build
my ($a, $apid) = paused_builder();
my ($b, $bpid) = waiter();
$release->();
my ($a_result, $a_built) = finish($a);
my ($b_result, $b_built) = finish($b);
is($a_result, $want, '(b) the builder answers');
is($b_result, $want, '(b) the waiter answers');
is($a_built + $b_built, 1, "(b) one build between them (builder $a_built, waiter $b_built)");

# the waiter's wait ends on statement_timeout ...
($a, $apid) = paused_builder();
($b, $bpid) = waiter(q{SET statement_timeout = '2s'});
my (undef, undef, $b_err) = finish($b);
like($b_err, qr/canceling statement due to statement timeout/, '(b) statement_timeout ends the wait');
$release->();
finish($a);

# ... and on a cancel
($a, $apid) = paused_builder();
($b, $bpid) = waiter();
$sql->("SELECT pg_cancel_backend($bpid)");
(undef, undef, $b_err) = finish($b);
like($b_err, qr/canceling statement due to user request/, '(b) a cancel ends the wait');
$release->();
finish($a);

# a builder cancelled mid-build: the waiter takes over and builds the file itself
($a, $apid) = paused_builder();
($b, $bpid) = waiter();
$sql->("SELECT injection_points_detach('$point')");
$sql->("SELECT pg_cancel_backend($apid)");
my (undef, undef, $a_err) = finish($a);
like($a_err, qr/canceling statement due to user request/, '(b) the builder was cancelled');
($b_result, $b_built) = finish($b);
is($b_result, $want, '(b) the waiter answers');
is($b_built, 1, '(b) having built the file itself');
my @left = glob("$cache/*/*/*/*.tmp.*");
is(scalar(@left), 0, "(b) the cancelled builder left no temporary file (@left)");

# eight backends at once on a missing file: one build
$wipe->();
my @s = map { $node->background_psql('postgres') } 1 .. 8;
$_->query_until(qr/started/, "\\echo started\n$uq;\n") for @s;
my $total = 0;
for my $s (@s)
{
	my ($result, $n) = finish($s);
	is($result, $want, '(b) a racing backend answers') or last;
	$total += $n;
}
is($total, 1, '(b) eight backends racing on one missing file built it once');
is($sql->(q{SELECT string_agg(name, ' ' ORDER BY name) FROM pg_wait_events WHERE type = 'Extension' AND name LIKE 'Bitbm25%'}),
	'Bitbm25CacheFileSync Bitbm25CacheFileWait Bitbm25CacheFileWrite',
	'(b) the cache\'s wait events are registered: writing a file, making it durable, waiting for its builder');

# ---- (c) a publication that crashed after writing its file ----
my $tq = q{SELECT bitbm25.test_search('t_idx'::regclass, 'w1 OR flushed OR w3', 20)};
my $twant = $sql->($tq);
my $files = sub { join(' ', sort map { s{.*/}{}r } glob("$cache/*/*/*/*.seg")) };
my $published = $files->();
my $crash = $node->background_psql('postgres');
$crash->query_safe(q{SELECT injection_points_attach('bitbm25-flush-ranges-before-swap', 'wait')});
$crash->query_until(qr/go/, "\\echo go\nINSERT INTO t VALUES (100004, 'orphan w1 ' || repeat('pad ', 35000));\n");
$node->wait_for_event('client backend', 'bitbm25-flush-ranges-before-swap');
isnt($files->(), $published, '(c) the flush wrote its cache file before its swap');
$sql->('INSERT INTO wal_flush VALUES (1)');
$node->stop('immediate');
eval { $crash->quit };
$node->start;
isnt($files->(), $published, '(c) the crashed flush left its file: an orphan');
is($sql->($tq), $twant, '(c) after the crash the index answers as before');
$sql->(q{SELECT bitbm25.test_sweep('t_idx'::regclass)});
is($files->(), $published, '(c) which a sweep removes');
$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
$flushing->(100005);
is($sql->(q{SELECT count(*) FROM t WHERE body ==> 'orphan'}), '0', '(c) the crashed row was never committed');
is($sql->(q{SELECT count(*) FROM t WHERE body ==> 'flushed'}), '4', '(c) a later flush publishes as usual');
$node->stop;
done_testing();
