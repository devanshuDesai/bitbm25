# pg_upgrade: a database with a bitbm25 index of each kind (MovedDatabase.pm) goes to a new cluster by
# the steps of docs/versioning.md ("Upgrade with pg_upgrade"), whose commands this test runs as they
# are written there, once for each way pg_upgrade moves the files. Every query then answers with the
# rows and scores it gave in the old cluster, and the indexes go on through writes, VACUUM and REINDEX.
#
# Without a setting, the old cluster is of the version under test, which pg_upgrade allows: the pages
# move, and every object but relations, types and databases gets a new OID, as between two versions.
# BITBM25_OLD_INSTALL, an install of the older Postgres (17, for 18) with pg_bitbm25 in it, adds the
# upgrade from that one, with an index in a tablespace, which pg_upgrade refuses within one version, and
# a dump of the old server restored on the new. Build pg_bitbm25 for both with the same features, since
# pg_upgrade needs every C function of the old install in the new library. An earlier pg_bitbm25 there
# is updated by the script that pg_upgrade writes.
use strict;
use warnings FATAL => 'all';
use FindBin;
use lib $FindBin::RealBin;
use IPC::Run;
use MovedDatabase;
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

# the procedure's commands and its query, and the prewarm script it calls
my ($procedure) = slurp_file("$FindBin::RealBin/../../docs/versioning.md") =~ /^#### Upgrade with `pg_upgrade`\n(.*?)^#### /ms or die 'no procedure in docs/versioning.md';
my ($paths, $check, $upgrade, $update, $analyze, $prewarm) = $procedure =~ /^ *```sh\n(.*?)^ *```/gms;
my ($verify) = $procedure =~ /^ *```sql\n(.*?)^ *```/ms;
die 'the procedure lacks a step' unless $verify && $prewarm && $paths =~ /PGBINOLD.*PGDATAOLD/s;
my ($script) = slurp_file("$FindBin::RealBin/../../docs/operations.md") =~ /^```bash\n(#!.*?bitbm25 cache files of every database.*?)^```/ms or die 'no prewarm script in docs/operations.md';
my $bin = PostgreSQL::Test::Utils::tempdir();
append_to_file("$bin/prewarm.sh", $script);
chmod 0755, "$bin/prewarm.sh" or die "chmod: $!";
$prewarm =~ s{/usr/local/bin/bitbm25-prewarm\.sh}{$bin/prewarm.sh} or die 'the procedure runs another prewarm script';

# `$command` as an operator's shell runs it, with `%env`: its exit status and output
sub shell
{
	my ($command, %env) = @_;
	local %ENV = (%ENV, %env);
	my ($in, $out) = ('', '');
	print "# Running: $command\n";
	IPC::Run::run(['bash', '-ec', $command], '<', \$in, '>&', \$out);
	print $out;
	return ($? >> 8, $out);
}

my $n = 0;
my $checked = 0;

# One upgrade from an install (undef: the one under test) by `$mode`.
sub upgrade
{
	my ($install, $mode) = @_;
	$n++;
	my $new = PostgreSQL::Test::Cluster->new("new_$n");
	return if $mode eq '--swap' && $new->pg_version < 18;
	my $old = PostgreSQL::Test::Cluster->new("old_$n", $install ? (install_path => $install) : ());
	my $what = 'from ' . $old->pg_version . " by $mode";
	# the two must agree on checksums, on by default since 18: on in both, but for one mode
	my $sums = sub { $mode ne '--link' ? ['-k'] : $_[0]->pg_version < 18 ? [] : ['--no-data-checksums'] };
	$old->init(extra => $sums->($old));
	$new->init(extra => $sums->($new));
	$_->append_conf('postgresql.conf', "autovacuum = off\nmax_parallel_workers_per_gather = 0") for $old, $new;

	$old->start;
	my $spc = $install ? 'apart' : undef;
	$old->safe_psql('postgres', "CREATE TABLESPACE $spc LOCATION '" . PostgreSQL::Test::Utils::tempdir_short() . "'") if $spc;
	$old->safe_psql('postgres', 'CREATE DATABASE app');
	setup($old, 'app', $spc);
	my $before = answers($old, 'app');
	my $definitions = definitions($old, 'app');
	like(aggregate_plan($old, 'app'), qr/bitbm25 count/, "$what: the old cluster computes the aggregate in the index");
	my $collation = q{SELECT oid FROM pg_collation WHERE collname = 'own'};
	my $file = q{SELECT pg_relation_filepath('docs_idx'), oid FROM pg_class WHERE relname = 'docs_idx'};
	my $installed = q{SELECT extversion FROM pg_extension WHERE extname = 'pg_bitbm25'};
	my $objects = q{SELECT count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid AND d.refclassid = 'pg_extension'::regclass WHERE e.extname = 'pg_bitbm25' AND d.deptype = 'e'};
	my %was = map { $_ => $old->safe_psql('app', $_) } $collation, $file, $installed, $objects;
	$old->stop;

	my $dir = PostgreSQL::Test::Utils::tempdir();
	chdir $dir or die "chdir: $!"; # pg_upgrade writes its scripts where it runs
	my %env = (
		PGBINOLD => $old->config_data('--bindir'), PGBINNEW => $new->config_data('--bindir'),
		PGDATAOLD => $old->data_dir, PGDATANEW => $new->data_dir,
		PGPORTOLD => $old->port, PGPORTNEW => $new->port,
		PGSOCKETDIR => $new->host, PGHOST => $new->host, PGPORT => $new->port);
	my $with_mode = sub { $_[0] =~ s/\n*\z/ $mode/r };

	# a new cluster that can't load the library: --check says so and changes nothing
	if (!$checked++)
	{
		$new->append_conf('postgresql.conf', "dynamic_library_path = '$dir'");
		my ($status, $out) = shell($with_mode->($check), %env);
		isnt($status, 0, "$what: --check refuses a new cluster without the library");
		like($out, qr/references loadable libraries that are missing from the\s+new installation/, "$what: and says what is missing");
		my ($list) = $out =~ /^\s*(\S+loadable_libraries\.txt)/m;
		like($list ? slurp_file($list) : '', qr/could not load library "\S*pg_bitbm25"/, "$what: naming pg_bitbm25");
		$new->append_conf('postgresql.conf', q{dynamic_library_path = '$libdir'});
	}
	my ($status) = shell($with_mode->($check), %env);
	is($status, 0, "$what: --check passes");
	($status) = shell($with_mode->($upgrade), %env);
	is($status, 0, "$what: pg_upgrade") or do { diag(slurp_file($_)) for glob($new->data_dir . '/pg_upgrade_output.d/*/log/*'); return };
	is(cache_dirs($new), '', "$what: the indexes it built on empty tables left no cache files");

	$new->start;
	is($new->safe_psql('app', $file), $was{$file}, "$what: the index keeps its OID and file");
	isnt($new->safe_psql('app', $collation), $was{$collation}, "$what: a collation gets another OID");
	is($new->safe_psql('app', q{SELECT to_regclass('docs_bad') IS NULL}), 't', "$what: an invalid index is left behind");
	is(definitions($new, 'app'), $definitions, "$what: the indexes keep their definitions");
	is($new->safe_psql('app', $installed), $was{$installed}, "$what: the extension keeps its version");
	is($new->safe_psql('app', $objects), $was{$objects}, "$what: and every object of it");

	my $offered = $new->safe_psql('app', q{SELECT default_version FROM pg_available_extensions WHERE name = 'pg_bitbm25'});
	is(-e 'update_extensions.sql' ? 1 : 0, $offered ne $was{$installed} ? 1 : 0, "$what: pg_upgrade writes the script that updates an earlier pg_bitbm25");
	if (-e 'update_extensions.sql')
	{
		($status) = shell($update, %env);
		is($status, 0, "$what: which runs");
		is($new->safe_psql('app', $installed), $offered, "$what: and updates it to $offered");
	}
	($status) = shell($new->pg_version < 18 ? $analyze =~ s/ --missing-stats-only//r : $analyze, %env);
	is($status, 0, "$what: vacuumdb");
	($status) = shell($prewarm, %env);
	is($status, 0, "$what: the prewarm script");
	like($new->safe_psql('app', q{SELECT count(*) FROM docs WHERE body ==> 'w7'; SELECT bitbm25.test_cache_files()}), qr/^\d+\n[1-9]\d* 0$/, "$what: after which a query builds no cache file");
	my ($ret, $out, $err) = $new->psql('app', $verify);
	is($ret, 0, "$what: the procedure's verify") or diag($err);
	is(scalar(split /\n/, $out), 9, "$what: checks each index") or diag($out);
	same_answers(answers($new, 'app'), $before, $what);
	like(aggregate_plan($new, 'app'), qr/bitbm25 count/, "$what: the new cluster computes the aggregate in the index");
	is($new->safe_psql('app', q{SELECT c ->> 'collation' FROM jsonb_array_elements(bitbm25.index_info('coll_idx'::regclass) -> 'columns') c WHERE c ->> 'name' = 'k'}), 'own', "$what: index_info names the collation");
	verified($new, 'app', $what);
	lives_on($new, 'app', $what, 10001);

	# --copy leaves the old cluster as it was: its dump, restored on the new server
	if ($install && $mode eq '--copy')
	{
		$old->start;
		is_deeply(answers($old, 'app'), $before, "$what: the old cluster still answers");
		reindex($old, 'app'); # (a restore builds its indexes of live rows alone)
		dump_and_restore($old, 'app', $new, 'restored', 'directory');
		same_answers(answers($new, 'restored'), answers($old, 'app'), "$what, dumped and restored");
		verified($new, 'restored', "$what, dumped and restored");
		$old->stop;
	}
	$new->stop;
	chdir $PostgreSQL::Test::Utils::tmp_check;
	$_->clean_node for $old, $new;
}

upgrade(undef, $_) for '--copy', '--link', '--swap';
SKIP:
{
	my $install = $ENV{BITBM25_OLD_INSTALL};
	skip 'BITBM25_OLD_INSTALL is not set (an install of an older Postgres with pg_bitbm25)', 1 unless $install;
	upgrade($install, $_) for '--copy', '--link', '--swap';
}
done_testing();
