# Copies and moves of a database that has a bitbm25 index of each kind (MovedDatabase.pm), on one
# server. (a) A dump restored, as SQL and by four jobs, answers as its source does once its indexes are
# built again. (b) CREATE DATABASE ... TEMPLATE, by both strategies, gives a database whose indexes have
# the source's OIDs, files and incarnations: it answers as the source does, each goes on without the
# other's writes, a VACUUM holding the locks of the one's index blocks nothing in the other, and DROP
# DATABASE leaves the source whole. (c) ALTER DATABASE ... SET TABLESPACE. (d) The cache files of a
# database that was dropped, or moved out of a tablespace, go with the next sweep, whichever database
# runs it. (e) A crash right after a copy written to WAL. (f) The cache directories of a database's only
# index, on a primary and its standby: they go with an hourly look once the index was dropped or moved to
# another tablespace, and those of a live index stay, after a rollback and a crash too.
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

# ---- (f) an index dropped or moved, with no other in its database to sweep for it ----
my $lead = PostgreSQL::Test::Cluster->new('lead');
$lead->init(allows_streaming => 1);
$lead->append_conf('postgresql.conf', "fsync = on\nautovacuum = off\nallow_in_place_tablespaces = on\nwal_keep_size = 1GB");
$lead->start;
$lead->safe_psql('postgres', $_) for "CREATE TABLESPACE there LOCATION ''", 'CREATE DATABASE one';
for my $db (qw(postgres one))
{
	$lead->safe_psql($db, q{
		CREATE EXTENSION pg_bitbm25;
		CREATE TABLE t AS SELECT 'w' || g % 7 AS body FROM generate_series(1, 700) g;
		CREATE INDEX t_idx ON t USING bitbm25 (body)});
}
$lead->backup('base');
my $follow = PostgreSQL::Test::Cluster->new('follow');
$follow->init_from_backup($lead, 'base', has_streaming => 1);
$follow->start;
my $one = $lead->safe_psql('postgres', q{SELECT oid FROM pg_database WHERE datname = 'one'});
my $search = q{SELECT count(*) FROM t WHERE body ==> 'w1'};
# where t_idx is, as <tablespace>/<relfilenumber>
my $at = sub { $lead->safe_psql('one', q{SELECT coalesce(nullif(c.reltablespace, 0), d.dattablespace) || '/' || c.relfilenode FROM pg_class c, pg_database d WHERE c.relname = 't_idx' AND d.datname = current_database()}) };
# the cache directories of database one on `$n`, as $at names them; its own are listed as <tablespace>/
my $held = sub { my ($n) = @_; return join ' ', sort map { m{/bitbm25_cache/(\d+)/$one(?:/(\d+)-[^/]+)?$} ? "$1/" . ($2 // '') : () } map { glob($n->data_dir . "/bitbm25_cache/*/$_") } $one, "$one/*" };
my $both = sub { my ($dir) = @_; return $dir =~ s{\d+$}{}r . " $dir" };
# an hourly look by another database's backend, after a checkpoint (which unlinks a dropped index's file)
my $look = sub {
	$lead->safe_psql('postgres', 'CHECKPOINT');
	$lead->wait_for_catchup($follow, 'replay', $lead->lsn('insert'));
	for my $n ($lead, $follow)
	{
		unlink($n->data_dir . '/bitbm25_cache/SWEPT');
		is($n->safe_psql('postgres', $search), '100', '(f) ' . $n->name . ': the other database answers');
	}
};
my $answers = sub {
	my ($what) = @_;
	$lead->wait_for_catchup($follow, 'replay', $lead->lsn('insert'));
	is($_->safe_psql('one', $search), '100', '(f) ' . $_->name . ": $what") for $lead, $follow;
};

$answers->('the index answers');
my $first = $at->();
my %reader = map { ($_->name => $_->background_psql('one')) } $lead, $follow;
is($reader{$_->name}->query_safe($search), '100', '(f) ' . $_->name . ': a session reads it') for $lead, $follow;
$lead->safe_psql('one', "BEGIN; ALTER INDEX t_idx SET TABLESPACE there; $search; ROLLBACK");
$lead->safe_psql('one', 'BEGIN; DROP INDEX t_idx; ROLLBACK');
$look->();
is($held->($_), $both->($first), '(f) ' . $_->name . ': a move and a drop rolled back: its directory stays, and no other') for $lead, $follow;
is($reader{$_->name}->query_safe($search), '100', '(f) ' . $_->name . ': and its reader reads on') for $lead, $follow;
$reader{$_->name}->quit for $lead, $follow;

# a temporary index's file has a name of its own
my $session = $lead->background_psql('one');
$session->query_safe(q{CREATE TEMP TABLE mine AS SELECT 'w1' AS body; CREATE INDEX mine_idx ON mine USING bitbm25 (body)});
is($session->query_safe(q{SELECT count(*) FROM mine WHERE body ==> 'w1'}), '1', '(f) a temporary index answers');
my $temporary = $first =~ s{\d+$}{}r . $session->query_safe(q{SELECT relfilenode FROM pg_class WHERE relname = 'mine_idx'});
$look->();
is($held->($lead), join(' ', $first =~ s{\d+$}{}r, sort $first, $temporary), "(f) a temporary index's directory stays");
$session->quit;

$lead->safe_psql('one', 'ALTER INDEX t_idx SET TABLESPACE there');
my $second = $at->();
isnt($second, $first, '(f) the index moved');
$lead->stop('immediate');
$lead->start;
$answers->('the index answers where it is now, after a crash');
$look->();
is($held->($_), $both->($second), '(f) ' . $_->name . ': only its directory there is left') for $lead, $follow;

$lead->safe_psql('one', 'DROP INDEX t_idx');
$look->();
is($held->($_), '', '(f) ' . $_->name . ': the last index dropped, nothing of the database is left') for $lead, $follow;
$follow->stop;
$lead->stop;
done_testing();
