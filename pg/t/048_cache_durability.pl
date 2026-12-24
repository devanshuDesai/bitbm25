# Cache files and the server's durability settings (D3 review I1, M2, M3, M6; spec "Cache files"):
# (a) the stamp names fsync: under fsync = off every start of the server wipes the cache (nothing
#     was synced, and only a new start follows an OS crash), turning fsync on or off wipes it, and
#     under fsync = on the cache outlives a restart;
# (b) an unlogged index's files are never synced, so its cache directory is new at every start of
#     the server, and an index reset to its init fork after a crash publishes under a new
#     incarnation each time, never into a directory an earlier reset used;
# (c) a VACUUM never takes or waits for a cache file's builder lock (D3 review round 2, I1): a
#     query that needs the file an autovacuum worker is building builds it itself and cancels no
#     autovacuum, which finishes; a VACUUM that needs the file a query is building builds it
#     itself, never waiting for the query; of two such builds the later never replaces the file
#     the earlier put in place, which others may have mapped (review round 3, I1); a VACUUM that
#     finds a file damaged replaces it;
# (d) with no room left for custom wait events, every cache file write still runs (reported under
#     the generic Extension wait event);
# (e) no publisher waits for a WAL sync: not a flush, a bulk INSERT of several, a VACUUM that merges, an
#     inserter's merge or a build (Postgres 18, which counts each backend's own);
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
	# (a connection can succeed before the postmaster has noticed the kill: wait until it starts over)
	my $at = -s $u->logfile;
	kill 'KILL', $pid;
	$u->wait_for_log(qr/all server processes terminated; reinitializing/, $at);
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

# ---- (c) a VACUUM never takes or waits for a builder lock ----
my $av = PostgreSQL::Test::Cluster->new('cache_autovacuum');
$av->init;
$av->append_conf('postgresql.conf', "shared_preload_libraries = 'injection_points'\nautovacuum = off\nautovacuum_naptime = '1s'\ndeadlock_timeout = '20ms'");
$av->start;
# vacuum_index_cleanup = on: the worker's VACUUM bulk deletes, which reads every segment's file (a
# cleanup with nothing to merge reads none), where 100 dead rows of 20000, on under 2% of t's
# pages, would otherwise skip index vacuuming
$av->safe_psql('postgres', $setup . q{
	CREATE EXTENSION injection_points;
	ALTER TABLE t SET (autovacuum_vacuum_threshold = 0, autovacuum_vacuum_scale_factor = 0, autovacuum_analyze_threshold = 1000000000, vacuum_index_cleanup = on);
	DELETE FROM t WHERE id <= 100;
});
my $aq = q{SELECT bitbm25.test_search('t_idx'::regclass, 'w1 OR w2', 10)};
my $want = $av->safe_psql('postgres', $aq);
my $anode = $av->safe_psql('postgres', q{SELECT pg_relation_filenode('t_idx')});
my $awipe = sub { unlink glob($av->data_dir . "/bitbm25_cache/*/*/$anode-*/*.seg") or die 'no cache file of t_idx' };
my $vacuums = sub { $av->safe_psql('postgres', q{SELECT autovacuum_count FROM pg_stat_user_tables WHERE relname = 't'}) };
# t_idx's cache files, each with its inode
my $inodes = sub { return { map { $_ => (stat $_)[1] } glob($av->data_dir . "/bitbm25_cache/*/*/$anode-*/*.seg") } };
my $point = 'bitbm25-cache-build-after-copy';
# an autovacuum worker builds the missing file and stops at $point, its copy made
$awipe->();
my $before = $vacuums->();
my $log = -s $av->logfile;
$av->safe_psql('postgres', "SELECT injection_points_attach('$point', 'wait')");
$av->safe_psql('postgres', q{ALTER SYSTEM SET autovacuum = on; SELECT pg_reload_conf()});
$av->wait_for_event('autovacuum worker', $point);
$av->safe_psql('postgres', q{ALTER SYSTEM SET autovacuum = off; SELECT pg_reload_conf()});
$av->safe_psql('postgres', "SELECT injection_points_detach('$point')");
# a query that needs that file (a query that waited for a lock the worker holds would cancel it
# after deadlock_timeout)
my $s = $av->background_psql('postgres', on_error_stop => 0);
$s->query_safe(q{SET statement_timeout = '60s'});
my ($answer) = $s->query("$aq; SELECT bitbm25.test_cache_files()");
my $serr = $s->{stderr};
$s->quit;
my @lines = split /\n/, $answer // '';
my (undef, $abuilt) = ($lines[-1] // '') =~ /^(\d+) (\d+)$/;
is($serr, '', '(c) a query that needs the file the autovacuum worker is building raised nothing');
is($lines[-2], $want, '(c) it answers');
is($abuilt, '1', '(c) having built the file itself');
is($av->safe_psql('postgres', "SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'autovacuum worker' AND wait_event = '$point'"),
	'1', '(c) while the autovacuum worker is still building it');
my $by_query = $inodes->();
$av->psql('postgres', "SELECT injection_points_wakeup('$point')");    # (an error if it is gone)
ok($av->poll_query_until('postgres', qq{SELECT autovacuum_count > $before FROM pg_stat_user_tables WHERE relname = 't'}),
	'(c) the autovacuum worker finishes its VACUUM');
ok(!$av->log_contains(qr/canceling autovacuum task/, $log), '(c) and no autovacuum was cancelled');
# (no merge rewrites t_idx's one segment here: 100 dead rows of 20000)
is_deeply($inodes->(), $by_query, '(c) the file the query built is still the one in place: the worker used it, replacing no file a backend maps');
my @left = glob($av->data_dir . '/bitbm25_cache/*/*/*/*.tmp.*');
is(scalar(@left), 0, "(c) leaving no temporary file (@left)");
# the worker's bulk delete took rows 1–100 out of t_idx: what a query answers from here on
$want = $av->safe_psql('postgres', $aq);

# a query builds the missing file and stops at $point, holding its builder lock; a VACUUM that
# needs the file builds it itself (bounded: one that waited for the query's lock would wait until
# the query is woken, which this test does only after the VACUUM)
$av->safe_psql('postgres', 'DELETE FROM t WHERE id <= 200');
$awipe->();
my $b = $av->background_psql('postgres', on_error_stop => 0);
$b->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
$b->query_until(qr/started/, "\\echo started\n$aq;\n");
$av->wait_for_event('client backend', $point);
my ($vrc, $vout, $verr) = $av->psql('postgres', q{SET lock_timeout = '1s'; VACUUM (INDEX_CLEANUP ON) t; SELECT bitbm25.test_cache_files()});
is($verr, '', '(c) a VACUUM (bulk delete and cleanup) that needs the file a query is building never waits for it');
like($vout, qr/^\d+ [1-9]\d*$/, '(c) it built the file itself');
my $by_vacuum = $inodes->();
$av->safe_psql('postgres', "SELECT injection_points_wakeup('$point')");
my ($bout) = $b->query('SELECT 1');
my $berr = $b->{stderr};
$b->quit;
is($berr, '', '(c) the query that was building it raised nothing');
like($bout, qr/^\Q$want\E/, '(c) and answers');
# (no merge rewrites the segment: 200 dead rows of 20000, under dead_percent_threshold)
is_deeply($inodes->(), $by_vacuum, '(c) the file the VACUUM built is still the one in place: the query used it');
@left = glob($av->data_dir . '/bitbm25_cache/*/*/*/*.tmp.*');
is(scalar(@left), 0, "(c) leaving no temporary file (@left)");
# (bounded: where a VACUUM still waited for a builder, the worker or query it waited for may be
# parked at $point)
my ($vrc2, $vout2, $verr2) = $av->psql('postgres', q{SET statement_timeout = '60s'; SELECT bitbm25.verify('t_idx'::regclass)});
is($verr2, '', '(c) the index verifies');
# a VACUUM that finds a file damaged builds it and replaces it: the one file a build replaces is
# one its builder judged damaged (a bulk delete checksums every segment's file; a cleanup with
# nothing to merge reads none)
my ($dfile) = glob($av->data_dir . "/bitbm25_cache/*/*/$anode-*/*.seg");
my ($drel) = $dfile =~ m{(bitbm25_cache/.*)$};
my $dino = (stat $dfile)[1];
open(my $dfh, '+<', $dfile) or die "$dfile: $!";
print $dfh 'XXXXXXXX';
close($dfh);
$log = -s $av->logfile;
$av->safe_psql('postgres', 'DELETE FROM t WHERE id <= 300');
my ($drc, $dout, $derr) = $av->psql('postgres', q{SET statement_timeout = '60s'; VACUUM (INDEX_CLEANUP ON) t; SELECT bitbm25.test_cache_files()});
is($derr, '', '(c) a VACUUM that finds a cache file damaged raised nothing');
like($dout, qr/^\d+ [1-9]\d*$/, '(c) it built the file itself');
ok($av->log_contains(qr/rebuilding damaged cache file \Q$drel\E/, $log), '(c) having judged it damaged');
isnt((stat $dfile)[1], $dino, '(c) and replaced it');
open($dfh, '<', $dfile) or die "$dfile: $!";
read($dfh, my $head, 8);
close($dfh);
isnt($head, 'XXXXXXXX', '(c) with its bytes whole');
like($av->safe_psql('postgres', "$aq; SELECT bitbm25.test_cache_files()"), qr/\n\d+ 0$/, '(c) which the next query maps, building none');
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

# ---- (e) no publisher waits for WAL ----
SKIP: {
	skip 'Postgres counts the WAL syncs of each backend from 18 on', 11 if $w->safe_psql('postgres', 'SHOW server_version_num') < 180000;
	my $x = PostgreSQL::Test::Cluster->new('cache_wal');
	$x->init;
	# (commits asynchronous, so a sync is a publisher's)
	$x->append_conf('postgresql.conf', "fsync = on\nwal_sync_method = fdatasync\nsynchronous_commit = off\nautovacuum = off");
	$x->start;
	$x->safe_psql('postgres', $setup);
	my $s = $x->background_psql('postgres');
	my $syncs = sub {
		$s->query_safe('SELECT pg_stat_force_next_flush()');
		return $s->query_safe(q{SELECT coalesce(sum(fsyncs), 0) FROM pg_stat_get_backend_io(pg_backend_pid()) WHERE object = 'wal'});
	};
	my $flushes = sub { $s->query_safe('SELECT bitbm25.backend_flushes()') };
	my $flushing = sub { "INSERT INTO t SELECT g, 'flushed w1 ' || repeat('pad ', 35000) FROM generate_series(1, $_[0]) g" };
	my $n = $syncs->();
	$s->query_safe(q{SET synchronous_commit = on; INSERT INTO t VALUES (0, 'small'); SET synchronous_commit = off});
	cmp_ok($syncs->(), '>', $n, '(e) a synchronous commit is counted');
	my $quiet = sub {
		my ($what, $sql) = @_;
		my $before = $syncs->();
		$s->query_safe($sql);
		is($syncs->() - $before, 0, "(e) $what waits for no WAL");
	};
	my $f = $flushes->();
	$quiet->('an INSERT that flushes', $flushing->(1));
	is($flushes->() - $f, 1, '(e) (it flushed)');
	$f = $flushes->();
	$quiet->('an INSERT that flushes five times', $flushing->(5));
	is($flushes->() - $f, 5, '(e) (it did)');
	my $count = sub { $s->query_safe(q{SELECT bitbm25.segment_count('t_idx'::regclass)}) };
	my $segs = $count->();
	$s->query_safe(q{INSERT INTO t VALUES (1, 'pending')});
	$quiet->('a VACUUM that flushes and merges', 'VACUUM t');
	cmp_ok($count->(), '<', $segs, '(e) (it merged)');
	$s->query_safe('ALTER INDEX t_idx SET (merge_on_insert = true)');
	$quiet->('an INSERT that flushes and merges', $flushing->(5));
	cmp_ok($s->query_safe('SELECT merges FROM bitbm25.backend_merges()'), '>', 0, '(e) (it merged)');
	$quiet->('CREATE INDEX', q{CREATE INDEX t_idx2 ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace')});
	$s->quit;
	$x->safe_psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass), bitbm25.verify('t_idx2'::regclass)});
	pass('(e) both indexes verify');
	$x->stop;
}
$w->stop;

done_testing();
