# Copies and moves of a database that has a bitbm25 index of each kind (MovedDatabase.pm), on one
# server. (a) A dump restored, as SQL and by four jobs, answers as its source does once its indexes are
# built again. (b) CREATE DATABASE ... TEMPLATE, by both strategies, gives a database whose indexes have
# the source's OIDs, files and incarnations: it answers as the source does, each goes on without the
# other's writes, a VACUUM holding the locks of the one's index blocks nothing in the other, and DROP
# DATABASE leaves the source whole. (c) ALTER DATABASE ... SET TABLESPACE. (d) The cache files of a
# database that was dropped, or moved out of a tablespace, go with the next sweep, whichever database
# runs it. (e) A crash right after a copy written to WAL.
use strict;
use warnings FATAL => 'all';
use FindBin;
use lib $FindBin::RealBin;
use MovedDatabase;
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('copies');
# (allows_streaming: a copy by wal_log is written to WAL; fsync: with it off, a start wipes the cache)
$node->init(allows_streaming => 1);
$node->append_conf('postgresql.conf', "autovacuum = off\nfsync = on\nshared_buffers = 32MB\nshared_preload_libraries = 'injection_points'\nmax_parallel_workers_per_gather = 0");
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
for (qw(apart elsewhere))
{
	$sql->("CREATE TABLESPACE $_ LOCATION '" . PostgreSQL::Test::Utils::tempdir_short() . "'");
}
$sql->("CREATE DATABASE $_") for qw(app plain);
setup($node, $_, 'apart') for qw(app plain);
my $oid = sub { $sql->("SELECT oid FROM pg_database WHERE datname = '$_[0]'") };
my %spc = split /[|\n]/, $sql->('SELECT spcname, oid FROM pg_tablespace');
# the tablespaces in which `$db` has cache files, by its OID
my $cached = sub { my ($db) = @_; return join ' ', map { m{^(\d+)/$db$} ? $1 : () } split / /, cache_dirs($node) };
my $spaces = sub { return join ' ', sort map { $spc{$_} } @_ };
# the last look for databases that are gone, two hours ago: the next session's sweep looks again
my $hours_pass = sub {
	my $then = time - 7200;
	utime($then, $then, $node->data_dir . '/bitbm25_cache/SWEPT') == 1 or die 'no look was noted';
};

# ---- (a) a dump restored ----
reindex($node, 'plain'); # a restore builds its indexes of live rows alone
my $plain = answers($node, 'plain');
for my $format (qw(sql directory))
{
	my $as = "from_$format";
	dump_and_restore($node, 'plain', $node, $as, $format);
	is(definitions($node, $as), definitions($node, 'plain'), "(a) $as: the indexes keep their definitions");
	same_answers(answers($node, $as), $plain, "(a) $as");
	verified($node, $as, "(a) $as");
	lives_on($node, $as, "(a) $as", 10001);
}
is($node->safe_psql('from_sql', q{SELECT to_regclass('docs_bad') IS NULL}), 't', '(a) an invalid index is not dumped');

# ---- (b) a database copied from a template ----
my $dir = sub { $node->safe_psql($_[0], q{SELECT bitbm25.test_cache_dir('docs_idx'::regclass)}) };
for my $strategy (qw(wal_log file_copy))
{
	my $copy = "by_$strategy";
	my $before = answers($node, 'app');
	$sql->("CREATE DATABASE $copy TEMPLATE app STRATEGY $strategy");
	my ($app_oid, $copy_oid) = map { $oid->($_) } 'app', $copy;
	is($dir->($copy), $dir->('app') =~ s{/$app_oid/}{/$copy_oid/}r, "(b) $copy: only the database tells the copy's cache directory from the source's");
	same_answers(answers($node, $copy), $before, "(b) $copy");
	verified($node, $copy, "(b) $copy");
	lives_on($node, $copy, "(b) $copy", 10001);
	same_answers(answers($node, 'app'), $before, "(b) the source of $copy, after the copy's writes");
	is($cached->($copy_oid), $spaces->(qw(apart pg_default)), "(b) $copy has cache files of its own");

	$sql->("DROP DATABASE $copy");
	$hours_pass->();
	same_answers(answers($node, 'app'), $before, "(b) the source of $copy, after the copy is dropped");
	is($cached->($copy_oid), '', "(d) $copy dropped: its cache files are gone");
	is($cached->($app_oid), $spaces->(qw(apart pg_default)), "(d) and the source's are not");
}

# a VACUUM of the source's docs, parked with docs_idx's merge lock and structure lock held
$node->safe_psql('app', 'CREATE EXTENSION injection_points');
$sql->('CREATE DATABASE beside TEMPLATE app');
my $point = 'bitbm25-bulkdelete-after-flush';
$node->safe_psql('app', 'DELETE FROM docs WHERE id % 13 = 0');
my $vacuum = $node->background_psql('app');
$vacuum->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
$vacuum->query_until(qr/go/, "\\echo go\nVACUUM docs;\n");
$node->wait_for_event('client backend', $point);
{
	local $ENV{PGOPTIONS} = '-c lock_timeout=30s';
	write_to($node, 'beside', 10001);
	is($node->psql('beside', 'VACUUM docs'), 0, "(b) the copy's VACUUM doesn't wait for the source's");
}
$node->safe_psql('app', "SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')");
$vacuum->query_until(qr/done/, "\\echo done\n");
$vacuum->quit;
lives_on($node, 'beside', '(b) the copy beside a VACUUM of its source', 20001);
lives_on($node, 'app', '(b) the source after its own', 20001);

# ---- (c) the database moved to another tablespace ----
my $app = $oid->('app');
my $before = answers($node, 'app');
$sql->('ALTER DATABASE app SET TABLESPACE elsewhere');
$hours_pass->();
same_answers(answers($node, 'app'), $before, '(c) the database moved');
verified($node, 'app', '(c) the database moved');
is($cached->($app), $spaces->(qw(apart elsewhere)), '(d) its cache files are where it is now, and no longer where it was');
lives_on($node, 'app', '(c) the database moved', 30001);

# (d) a tablespace whose volume is away, as when the server starts before it is mounted: no database of it
# is gone, whatever another database's sweep finds
{
	my $home = $sql->(q{SELECT pg_tablespace_location(oid) FROM pg_tablespace WHERE spcname = 'elsewhere'});
	my $there = answers($node, 'app');
	$sql->('CHECKPOINT');
	rename($home, "$home.away") or die "$home: $!";
	$hours_pass->();
	same_answers(answers($node, 'plain'), $plain, '(d) beside a tablespace that is away');
	is($cached->($app), $spaces->(qw(apart elsewhere)), '(d) which keeps its cache');
	rename("$home.away", $home) or die "$home: $!";
	same_answers(answers($node, 'app'), $there, '(d) and its database answers when it is back');
}

# ---- (e) a crash after a copy by wal_log, before any checkpoint ----
$before = answers($node, 'app', 'an unlogged table');
$sql->('CREATE DATABASE crashed TEMPLATE app STRATEGY wal_log');
$node->stop('immediate');
$node->start;
same_answers(answers($node, 'crashed', 'an unlogged table'), $before, '(e) a copy replayed from WAL');
is($node->safe_psql('crashed', q{SELECT count(*) FROM quick}), '0', '(e) its unlogged table is empty, as after any crash');
verified($node, 'crashed', '(e) a copy replayed from WAL');
lives_on($node, 'crashed', '(e) a copy replayed from WAL', 40001);

# ---- (d) nothing of a dropped database stays, from any tablespace ----
$sql->('DROP DATABASE app');
delete $plain->{'an unlogged table'}; # (emptied by the crash)
answers($node, 'plain', 'an unlogged table');
isnt($cached->($app), '', '(d) app dropped: no sweep looks for its files before an hour is over');
$hours_pass->();
same_answers(answers($node, 'plain', 'an unlogged table'), $plain, '(d) then another database answers as before');
is($cached->($app), '', '(d) and its queries sweep the cache files of app from every tablespace');

# (d) the look is made though its time can't be noted, as on a full disk, where the space is wanted most
{
	my $gone = $oid->('crashed');
	my $noted = $node->data_dir . '/bitbm25_cache/SWEPT';
	$sql->('DROP DATABASE crashed');
	isnt($cached->($gone), '', '(d) crashed dropped: its cache files are still there');
	unlink($noted) or die "$noted: $!";
	mkdir($noted) or die "$noted: $!"; # (a file can't be written over a directory, by root neither)
	$hours_pass->();
	same_answers(answers($node, 'plain', 'an unlogged table'), $plain, '(d) then another database answers with SWEPT not writable');
	is($cached->($gone), '', '(d) and its queries sweep the cache files of crashed all the same');
	rmdir($noted) or die "$noted: $!";
}
$node->stop;
done_testing();
