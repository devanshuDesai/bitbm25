# Cache files and the server's durability settings (D3 review I1, M2, M3, M6; spec "Cache files"):
# (a) the stamp names fsync: under fsync = off every start of the server wipes the cache (nothing
#     was synced, and only a new start follows an OS crash), turning fsync on or off wipes it, and
#     under fsync = on the cache outlives a restart;
# (b) an unlogged index's files are never synced, so its cache directory is new at every start of
#     the server, and an index reset to its init fork after a crash publishes under a new
#     incarnation each time, never into a directory an earlier reset used;
# (c) an autovacuum worker that builds a cache file a query is waiting for is cancelled as
#     Postgres cancels an autovacuum that blocks a lock, and the waiter builds the file.
# (d) with no room left for custom wait events, every cache file write still runs (reported under
#     the generic Extension wait event);
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $q = q{SELECT id FROM t WHERE body ==> 'w1 OR flushed' ORDER BY bitbm25.score(ctid) DESC LIMIT 10};
my $setup = q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 20000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
	ANALYZE t;
};
# a new connection's first query on `$table`: the cache files its backend built over the whole
# statement, planning included (EXPLAIN's Cache Files Built counts the scan's alone, and planning
# opens the index's view first)
sub built
{
	my ($node, $table) = @_;
	my $out = $node->safe_psql('postgres', ($q =~ s/FROM t /FROM $table /r) . "; SELECT bitbm25.test_cache_files()");
	my (undef, $n) = (split /\n/, $out)[-1] =~ /^(\d+) (\d+)$/;
	return $n;
}

# ---- (a) the stamp names fsync ----
my $node = PostgreSQL::Test::Cluster->new('cache_durability');
$node->init;    # (fsync = off, as every test node)
$node->start;
$node->safe_psql('postgres', $setup);
built($node, 't');
is(built($node, 't'), '0', '(a) the cache is built');
$node->restart;
is(built($node, 't'), '1', '(a) fsync = off: a restart wipes the cache');
is(built($node, 't'), '0', '(a) which the first query built again');
$node->safe_psql('postgres', q{ALTER SYSTEM SET fsync = on; SELECT pg_reload_conf()});
$node->poll_query_until('postgres', q{SELECT current_setting('fsync') = 'on'});
is(built($node, 't'), '1', '(a) turning fsync on wipes the cache');
$node->restart;
is(built($node, 't'), '0', '(a) fsync = on: a restart keeps the cache');
$node->safe_psql('postgres', q{ALTER SYSTEM SET fsync = off; SELECT pg_reload_conf()});
$node->poll_query_until('postgres', q{SELECT current_setting('fsync') = 'off'});
is(built($node, 't'), '1', '(a) turning fsync off wipes the cache');
$node->stop;

# ---- (b) unlogged indexes ----
my $u = PostgreSQL::Test::Cluster->new('cache_unlogged');
$u->init;
$u->append_conf('postgresql.conf', "fsync = on\nrestart_after_crash = on");
$u->start;
$u->safe_psql('postgres', $setup =~ s/CREATE TABLE t/CREATE UNLOGGED TABLE t/r);
my $dir = sub { $u->safe_psql('postgres', q{SELECT bitbm25.test_cache_dir('t_idx'::regclass)}) };
my $flush = sub { $u->safe_psql('postgres', "INSERT INTO t VALUES ($_[0], 'flushed w1 ' || repeat('pad ', 35000))") };
built($u, 't');
my $d0 = $dir->();
$u->restart;
isnt($dir->(), $d0, '(b) after a restart an unlogged index\'s cache is in a new directory');
is(built($u, 't'), '1', '(b) and its first query builds its file');
# a crash of a backend: the postmaster resets every unlogged relation to its init fork
my $crash = sub {
	my $s = $u->background_psql('postgres');
	my $pid = $s->query_safe('SELECT pg_backend_pid()');
	kill 'KILL', $pid;
	eval { $s->quit };
	$u->poll_query_until('postgres', 'SELECT 1', '1') or die 'the server did not come back';
};
my @dirs;
for my $round (1 .. 2)
{
	$crash->();
	is($u->safe_psql('postgres', 'SELECT count(*) FROM t'), '0', "(b) crash $round: the unlogged table is empty");
	$flush->(100000 + $round);
	is(built($u, 't'), '0', "(b) crash $round: the flush wrote its file");
	push @dirs, $dir->();
	$u->safe_psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass)});
}
isnt($dirs[1], $dirs[0], '(b) each reset index publishes under a new incarnation, never in an earlier reset\'s directory');
is($u->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'flushed'}), '1', '(b) and answers from its own rows');
$u->stop;

# ---- (c) an autovacuum worker as the builder ----
my $av = PostgreSQL::Test::Cluster->new('cache_autovacuum');
$av->init;
$av->append_conf('postgresql.conf', "shared_preload_libraries = 'injection_points'\nautovacuum = off\nautovacuum_naptime = '1s'\ndeadlock_timeout = '20ms'");
$av->start;
$av->safe_psql('postgres', $setup . q{
	CREATE EXTENSION injection_points;
	ALTER TABLE t SET (autovacuum_vacuum_threshold = 0, autovacuum_vacuum_scale_factor = 0, autovacuum_analyze_threshold = 1000000000);
	DELETE FROM t WHERE id <= 100;
});
my $aq = q{SELECT bitbm25.test_search('t_idx'::regclass, 'w1 OR w2', 10)};
my $want = $av->safe_psql('postgres', $aq);
my $anode = $av->safe_psql('postgres', q{SELECT pg_relation_filenode('t_idx')});
unlink glob($av->data_dir . "/bitbm25_cache/*/*/$anode-*/*.seg") or die 'no cache file of t_idx';
my $point = 'bitbm25-cache-build-after-copy';
$av->safe_psql('postgres', "SELECT injection_points_attach('$point', 'wait')");
$av->safe_psql('postgres', q{ALTER SYSTEM SET autovacuum = on; SELECT pg_reload_conf()});
$av->wait_for_event('autovacuum worker', $point);
$av->safe_psql('postgres', q{ALTER SYSTEM SET autovacuum = off; SELECT pg_reload_conf()});
$av->safe_psql('postgres', "SELECT injection_points_detach('$point')");
my $log = -s $av->logfile;
my $s = $av->background_psql('postgres', on_error_stop => 0);
$s->query_safe(q{SET statement_timeout = '60s'});
my ($answer) = $s->query("$aq; SELECT bitbm25.test_cache_files()");
my $serr = $s->{stderr};
$s->quit;
my @lines = split /\n/, $answer // '';
my (undef, $abuilt) = ($lines[-1] // '') =~ /^(\d+) (\d+)$/;
is($serr, '', '(c) the waiting query raised nothing');
is($lines[-2], $want, '(c) it answers');
is($abuilt, '1', '(c) having built the file itself');
ok($av->log_contains(qr/canceling autovacuum task/, $log), '(c) the autovacuum worker that held the file was cancelled');
my @left = glob($av->data_dir . '/bitbm25_cache/*/*/*/*.tmp.*');
is(scalar(@left), 0, "(c) leaving no temporary file (@left)");
# (bounded: where the autovacuum worker is never cancelled it stays parked at $point holding the
# file's lock, and an unbounded verify would wait for it forever)
my ($vrc, $vout, $verr) = $av->psql('postgres', q{SET statement_timeout = '60s'; SELECT bitbm25.verify('t_idx'::regclass)});
is($verr, '', '(c) the index verifies');
$av->stop;
# ---- (d) no room for custom wait events ----
my $w = PostgreSQL::Test::Cluster->new('cache_wait_events');
$w->init;
$w->start;
# every slot filled before the cache registers its events
$w->safe_psql('postgres', 'CREATE EXTENSION pg_bitbm25');
cmp_ok($w->safe_psql('postgres', 'SELECT bitbm25.test_fill_wait_events()'), '>', 0, '(d) the custom wait events are full');
is($w->safe_psql('postgres', q{SELECT count(*) FROM pg_wait_events WHERE name LIKE 'Bitbm25Cache%'}), '0', '(d) before the cache registered any');
my ($rc, $out, $err) = $w->psql('postgres', $setup =~ s/CREATE EXTENSION pg_bitbm25;//r);
is($err, '', '(d) a build writes its cache file');
($rc, $out, $err) = $w->psql('postgres', q{INSERT INTO t VALUES (100001, 'flushed w1 ' || repeat('pad ', 35000))});
is($err, '', '(d) a flush writes its cache file');
($rc, $out, $err) = $w->psql('postgres', q{INSERT INTO t SELECT g, 'w1 small' FROM generate_series(1, 50) g; VACUUM t});
is($err, '', '(d) a VACUUM merges and writes its cache files');
unlink glob($w->data_dir . '/bitbm25_cache/*/*/*/*.seg');
cmp_ok(built($w, 't'), '>=', 1, '(d) a query builds missing files');
is($w->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'flushed'}), '1', '(d) and answers');
$w->stop;

done_testing();
