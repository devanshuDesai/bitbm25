# Cache files under concurrency (lead decision 24, D3; spec "Cache files"):
# (a) the publisher writes a segment's cache file before the segment is visible: after a flush, and
#     after a VACUUM merge's swap (the VACUUM paused there), a fresh backend's first query builds
#     nothing; a merge's file is written in full before the structure lock (and synced there:
#     cache_tests counts that), and renamed into place before its swap, where a racing sweep leaves
#     it; a publication that fails between the two removes its file;
# (b) a file that must still be built has one builder: the others wait for its lock as for any
#     Postgres lock (pg_locks, pg_blocking_pids, wait event Lock:page), their wait ends on
#     lock_timeout or a cancel, and a builder cancelled mid-build leaves its file to the next
#     waiter; writing and syncing a file report wait events of their own; a sweep that fails is
#     logged and never fails the query that ran it;
# (c) a publication, a flush's or a merge's, that crashes after writing its file and before its swap
#     leaves a stray, and the crash loses its chain id's allocation, since no publisher flushes WAL. The
#     index answers as before, a sweep leaves the stray, and the publication that takes the id again
#     clears its path first: a stray of the very same name, whatever its bytes are, is never read;
# (d) a crash that loses a published file's directory entry, which nothing syncs after a flush or a
#     merge, or the whole directory, costs a build by the first query: the index answers as before.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use File::Path qw(rmtree);

my $node = PostgreSQL::Test::Cluster->new('cache_files');
$node->init;
# (fsync on: under fsync = off every server start wipes the cache, and (c) restarts the server)
# (the WAL writer and the background writer all but off: (c) crashes with a chain id's WAL unflushed)
$node->append_conf('postgresql.conf', "autovacuum = off\nfsync = on\nwal_writer_delay = 10s\nbgwriter_lru_maxpages = 0\nshared_preload_libraries = 'injection_points'");
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
$sql->(q{
	CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;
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

my $tnode = $sql->(q{SELECT pg_relation_filenode('t_idx')});
my $files = sub { join(' ', sort map { s{.*/}{}r } glob("$cache/*/*/*/*.seg")) };
my $temps = sub { [glob("$cache/*/*/$tnode-*/*.tmp.*")] };
my $in_manifest = sub { $sql->(q{SELECT bitbm25.test_segments('t_idx'::regclass)}) };
my $pause = sub {
	my ($s, @points) = @_;
	$s->query_safe("SELECT injection_points_set_local()");
	$s->query_safe("SELECT injection_points_attach('$_', 'wait')") for @points;
};
my $resume = sub { $sql->("SELECT injection_points_detach('$_[0]'); SELECT injection_points_wakeup('$_[0]')") };

# a merge: its file finished before the structure lock, installed before its swap
$flushing->(100006);
$flushing->(100007);
$vacuum = $node->background_psql('postgres');
$pause->($vacuum, 'bitbm25-merge-locked', 'bitbm25-merge-installed');
$vacuum->query_until(qr/go/, "\\echo go\nVACUUM t;\n");
$node->wait_for_event('client backend', 'bitbm25-merge-locked');
my @tmp = @{ $temps->() };
is(scalar(@tmp), 1, '(a) at the structure lock, the merge\'s file is a temporary one') or diag("@tmp");
my $tsize = -s $tmp[0];
my $listed = $in_manifest->();
my $published = $files->();
$resume->('bitbm25-merge-locked');
$node->wait_for_event('client backend', 'bitbm25-merge-installed');
my @new = grep { index(" $published ", " $_ ") < 0 } split / /, $files->();
is(scalar(@new), 1, '(a) before its swap, the merge\'s file is in place') or diag("@new");
is($in_manifest->(), $listed, '(a) and the manifest doesn\'t list it yet');
my ($merged_file) = glob("$cache/*/*/$tnode-*/$new[0]");
is(-s $merged_file, $tsize, '(a) the temporary file was whole at the structure lock (as large as the file installed)');
$sql->(q{SELECT bitbm25.test_sweep('t_idx'::regclass)});
ok(-e $merged_file, '(a) a sweep racing the merge leaves its installed file');
$resume->('bitbm25-merge-installed');
$vacuum->query_until(qr/done/, "\\echo done\n");
$vacuum->quit;
cmp_ok($in_manifest->(), '<', $listed, '(a) the VACUUM merged');
($explained, $mapped, $built) = first_query();
is($built, '0', '(a) after the merge, a fresh backend builds no cache file');

# a publication failing between its file's install and its swap removes the file
for my $case (['bitbm25-merge-installed', 'VACUUM t'], ['bitbm25-flush-ranges-before-swap', "INSERT INTO t VALUES (100010, 'flushed w1 ' || repeat('pad ', 35000))"])
{
	my ($point, $stmt) = @$case;
	$flushing->(100008) if $point =~ /merge/;
	$flushing->(100009) if $point =~ /merge/;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'error')");
	my $before = $files->();
	$s->query($stmt);
	like($s->{stderr}, qr/error triggered for injection point $point/, "(a) the publication failed at $point");
	$s->quit;
	is($files->(), $before, "(a) and removed the file it had installed ($point)");
	is(scalar(@{ $temps->() }), 0, "(a) leaving no temporary file ($point)");
}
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
# a session searching u_idx behind the builder `$builder`, seen waiting for its lock as Postgres
# waits for any lock (unless `$unseen`: a wait that ends at once); (session, pid)
sub waiter
{
	my ($builder, $setup, $unseen) = @_;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	my $pid = $s->query_safe('SELECT pg_backend_pid()');
	$s->query_safe($setup) if $setup;
	$s->query_until(qr/started/, "\\echo started\n$uq;\n");
	return ($s, $pid) if $unseen;
	ok($node->poll_query_until('postgres', "SELECT wait_event_type = 'Lock' AND wait_event = 'page' FROM pg_stat_activity WHERE pid = $pid"),
		'(b) the second backend waits for the builder\'s lock: wait event Lock:page');
	is($sql->("SELECT count(*) FROM pg_locks WHERE pid = $pid AND locktype = 'page' AND relation = 'u_idx'::regclass AND NOT granted"), '1',
		'(b) pg_locks shows its page lock on u_idx not granted');
	is($sql->("SELECT $builder = ANY (pg_blocking_pids($pid))"), 't', '(b) pg_blocking_pids names the builder');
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
my ($b, $bpid) = waiter($apid);
$release->();
my ($a_result, $a_built) = finish($a);
my ($b_result, $b_built) = finish($b);
is($a_result, $want, '(b) the builder answers');
is($b_result, $want, '(b) the waiter answers');
is($a_built + $b_built, 1, "(b) one build between them (builder $a_built, waiter $b_built)");

# the waiter's wait ends on lock_timeout, which runs only while it waits for a lock (the builder
# holds its lock until released; statement_timeout only ends a wait that lock_timeout doesn't) ...
($a, $apid) = paused_builder();
($b, $bpid) = waiter($apid, q{SET lock_timeout = '10ms'; SET statement_timeout = '60s'}, 1);
my (undef, undef, $b_err) = finish($b);
like($b_err, qr/canceling statement due to lock timeout/, '(b) lock_timeout ends the wait');
$release->();
finish($a);

# ... and on a cancel
($a, $apid) = paused_builder();
($b, $bpid) = waiter($apid);
$sql->("SELECT pg_cancel_backend($bpid)");
(undef, undef, $b_err) = finish($b);
like($b_err, qr/canceling statement due to user request/, '(b) a cancel ends the wait');
$release->();
finish($a);

# a builder cancelled mid-build: the waiter takes over and builds the file itself
($a, $apid) = paused_builder();
($b, $bpid) = waiter($apid);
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
	'Bitbm25CacheFileSync Bitbm25CacheFileWrite Bitbm25StructureLock',
	'(b) the extension\'s wait events are registered with the cache\'s: writing a file, making it durable (a builder\'s waiters wait as for a lock), and an inserter polling for the structure lock');

# a sweep that fails is logged, and the query that ran it answers
my $udir = $node->data_dir . '/' . $sql->(q{SELECT bitbm25.test_cache_dir('u_idx'::regclass)});
my $fake = "$udir/0-00000000.seg";    # (a chain id handed out long ago: a sweep leaves a later one)
open(my $fh, '>', $fake) or die "$fake: $!";
close($fh);
my $sw = $node->background_psql('postgres', on_error_stop => 0);
$sw->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-sweep-reread', 'error')});
my $log = -s $node->logfile;
my ($swept) = $sw->query($uq);
is($swept, $want, '(b) a query whose sweep failed answers');
is($sw->{stderr}, '', '(b) with no error');
$sw->quit;
ok($node->log_contains(qr/bitbm25: could not sweep the cache of index u_idx: error triggered for injection point bitbm25-sweep-reread/, $log), '(b) the sweep\'s failure is in the server log');
ok(-e $fake, '(b) (the unlisted file waits for the next sweep)');
$sql->(q{SELECT bitbm25.test_sweep('u_idx'::regclass)});
ok(!-e $fake, '(b) which removes it');

# a cancel that arrives during a sweep cancels the query that ran it, as PL/pgSQL's WHEN OTHERS
# never catches one (D3 review round 2, m1)
open($fh, '>', $fake) or die "$fake: $!";
close($fh);
$sw = $node->background_psql('postgres', on_error_stop => 0);
my $swpid = $sw->query_safe('SELECT pg_backend_pid()');
$sw->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-sweep-reread', 'wait')});
$sw->query_until(qr/started/, "\\echo started\n$uq;\n");
$node->wait_for_event('client backend', 'bitbm25-sweep-reread');
$sql->("SELECT pg_cancel_backend($swpid)");
my ($cancelled, undef, $sw_err) = finish($sw);
like($sw_err, qr/canceling statement due to user request/, '(b) a cancel during the sweep cancels the query');
is($cancelled, undef, '(b) which answers nothing');
$sql->(q{SELECT bitbm25.test_sweep('u_idx'::regclass)});
ok(!-e $fake, '(b) (the next sweep removes the unlisted file)');

# ---- (c) a publication that crashed after writing its file ----
my $tq = q{SELECT bitbm25.test_search('t_idx'::regclass, 'w1 OR flushed OR w3', 20)};
my $next_id = sub { $sql->(q{SELECT bitbm25.test_next_chain_id('t_idx'::regclass)}) };
for my $case (
	[ 'flush', 'bitbm25-flush-ranges-before-swap', "INSERT INTO t VALUES (100004, 'orphan w1 ' || repeat('pad ', 35000))" ],
	[ 'merge', 'bitbm25-merge-installed', 'VACUUM t' ])
{
	my ($who, $point, $stmt) = @$case;
	if ($who eq 'merge') { $flushing->($_) for 100012, 100013 }
	my $orphans = $sql->(q{SELECT count(*) FROM t WHERE body ==> 'orphan'});
	my $twant = $sql->($tq);
	$sql->('CHECKPOINT');
	my $published = $files->();
	my $crash = $node->background_psql('postgres');
	$crash->query_safe("SELECT injection_points_attach('$point', 'wait')");
	$crash->query_until(qr/go/, "\\echo go\n$stmt;\n");
	$node->wait_for_event('client backend', $point);
	my @stray = grep { index(" $published ", " $_ ") < 0 } split / /, $files->();
	is(scalar(@stray), 1, "(c) the $who wrote its cache file before its swap") or diag("@stray");
	my ($id) = ($stray[0] // '') =~ /^(\d+)-/;
	$sql->(q{SELECT bitbm25.test_sweep('t_idx'::regclass)});
	is(join(' ', grep { index(" $published ", " $_ ") < 0 } split / /, $files->()), $stray[0], "(c) a sweep racing the $who leaves its installed file");
	$node->stop('immediate');
	eval { $crash->quit };
	# what the crash of an operating system may leave of a file under a name the server forgot
	my ($path) = glob("$cache/*/*/$tnode-*/$stray[0]");
	my $size = -s $path;
	open(my $sfh, '+<', $path) or die "$path: $!";
	seek($sfh, int($size / 2), 0);
	print $sfh 'XXXXXXXX';
	close($sfh);
	$node->start;
	cmp_ok($next_id->(), '<=', $id, "(c) the $who\'s crash lost its chain id: it will be handed out again");
	is($sql->($tq), $twant, "(c) after the $who\'s crash the index answers as before");
	$sql->(q{SELECT bitbm25.test_sweep('t_idx'::regclass)});
	ok(-e $path, '(c) a sweep leaves the stray to the publication that takes its id');
	my $log = -s $node->logfile;
	$sql->($stmt);
	cmp_ok($next_id->(), '>', $id, "(c) the $who run again took the id");
	my $cleared = $node->log_contains(qr/removed the cache file \S*\Q$stray[0]\E, which a crash had left/, $log);
	if ($who eq 'merge') { ok($cleared, '(c) and the very name, which it cleared') }
	else
	{
		# (the row can land elsewhere in the table, which gives its segment another CRC, and name)
		$sql->(q{SELECT bitbm25.test_sweep('t_idx'::regclass)});
		ok($cleared || !-e $path, '(c) and cleared its name, or left the stray to a sweep, which takes it now');
	}
	(undef, undef, my $built) = first_query();
	is($built, '0', "(c) its file is in place");
	$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
	is($sql->(q{SELECT count(*) FROM t WHERE body ==> 'orphan'}), $orphans + ($who eq 'flush'), "(c) the $who run again is published, and answers from its own bytes");
}

# ---- (d) a crash that loses a directory entry ----
# (what an operating system's crash can do to a name that no sync of the directory followed, done
# here by hand between the crash and the restart: the segment is published, its file absent)
for my $case ([ 'a flushed segment\'s file', 1 ], [ 'the index\'s cache directory', 0 ])
{
	my ($what, $one) = @$case;
	my $published = $files->();
	$flushing->($one ? 100014 : 100015);
	my @new = grep { index(" $published ", " $_ ") < 0 } split / /, $files->();
	is(scalar(@new), 1, '(d) the flush wrote its file');
	my $n = $segments->('t_idx');
	my $twant = $sql->($tq);
	$node->stop('immediate');
	my ($file) = glob("$cache/*/*/$tnode-*/$new[0]");
	$one ? unlink($file) : rmtree($file =~ s{/[^/]*$}{}r);
	ok(!-e $file, "(d) the crash lost $what");
	$node->start;
	my (undef, undef, $built) = first_query();
	is($built, $one ? 1 : $n, "(d) the first query after losing $what built what was missing");
	is($sql->($tq), $twant, '(d) and the index answers as before');
	$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
}
$node->stop;
done_testing();
