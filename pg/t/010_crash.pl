# A crash at every point where pages are claimed, written or published (spec "WAL": allocation is
# claimed before it is written). After recovery the index answers exactly for the committed rows
# and passes verify; one VACUUM later, every page is accounted for: in the index's structures,
# free, retired, or still claimed — none lost.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('crash');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'");
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
$sql->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points; CREATE TABLE wal_flush (x int);});
my $rows = q{g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300)};
my @queries = ('a1', 'a2 b3', 'a0 OR c7', 'big', 'c250 OR c251');

# name of the point => [what is true before, the operation that reaches the point]
my $long = q{repeat('big ', 40000)};    # 160 kB: over the flush limit, and longer than a page
my @cases = (
	['bitbm25-flush-after-claim', "INSERT INTO t SELECT $rows FROM generate_series(1001, 1200) g", "INSERT INTO t VALUES (0, $long)"],
	['bitbm25-flush-after-write', "INSERT INTO t SELECT $rows FROM generate_series(1001, 1200) g", "INSERT INTO t VALUES (0, $long)"],
	['bitbm25-overflow-after-write', "INSERT INTO t VALUES (-1, $long)", "INSERT INTO t VALUES (0, $long)"],
	['bitbm25-merge-after-write', "INSERT INTO t SELECT $rows FROM generate_series(1001, 2500) g", 'VACUUM t'],
	['bitbm25-merge-before-swap', "INSERT INTO t SELECT $rows FROM generate_series(1001, 2500) g", 'VACUUM t'],
	['bitbm25-schema-after-write', '', "SELECT bitbm25.test_republish('t_idx'::regclass)"],
	['bitbm25-schema-after-swap', '', "SELECT bitbm25.test_republish('t_idx'::regclass)"],
	['bitbm25-bulkdelete-before-swap', "INSERT INTO t SELECT $rows FROM generate_series(1001, 1200) g; DELETE FROM t WHERE id % 3 = 0", 'VACUUM t'],
);
sub check {
	my ($label) = @_;
	my $bad = join('; ', grep { $_ ne 'ok' } map { $sql->("SELECT bitbm25.test_check('t_idx'::regclass, '$_')") } @queries);
	is($bad, '', "$label: results are exact");
	$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
}
# Each crash twice: with the writer's claim made durable first (another transaction's commit
# flushes the WAL that holds it), and at once, when the claim's own WAL record may be lost too.
for my $case (map { [@$_, 1], [@$_, 0] } @cases) {
	my ($name, $before, $operation, $durable) = @$case;
	my $point = $name;
	$name .= $durable ? ', claim durable' : ', at once';
	$sql->(qq{
		DROP TABLE IF EXISTS t;
		CREATE TABLE t (id int, body text);
		INSERT INTO t SELECT $rows FROM generate_series(1, 1000) g;
		CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
		@{[ $before ? "$before;" : '' ]}
	});
	my $committed = $sql->(q{SELECT count(*) FROM t});
	my $session = $node->background_psql('postgres');
	$session->query_safe("SELECT injection_points_attach('$point', 'wait')");
	$session->query_until(qr/go/, "\\echo go\n$operation;\n");
	$node->wait_for_event('client backend', $point);
	$sql->('INSERT INTO wal_flush VALUES (1)') if $durable;
	$node->stop('immediate');
	eval { $session->quit };
	$node->start;

	is($sql->(q{SELECT count(*) FROM t}), $committed, "$name: the table holds its committed rows");
	check("$name, after recovery");
	# (after a swap the claim is published: nothing is in flight)
	cmp_ok($sql->(q{SELECT in_flight FROM bitbm25.test_page_accounting('t_idx'::regclass)}), '>', 0, "$name: the crashed writer's claim is on record") if $durable && $point !~ /after-swap/;
	$sql->(q{VACUUM t;});
	my ($reachable, $free, $retired, $flying, $lost) = split /\|/, $sql->(q{SELECT * FROM bitbm25.test_page_accounting('t_idx'::regclass)});
	is($lost, '0', "$name: after one VACUUM no page is unaccounted ($reachable in use, $free free, $retired retired, $flying claimed)");
	is($flying, '0', "$name: and the crashed writer's claim is freed");
	$sql->(qq{INSERT INTO t SELECT $rows FROM generate_series(5001, 5300) g; DELETE FROM t WHERE id % 7 = 0; VACUUM t;});
	check("$name, after more work");
	is($sql->(q{SELECT unaccounted FROM bitbm25.test_page_accounting('t_idx'::regclass)}), '0', "$name: and still none");
}

# wal_level = minimal (this cluster's): an index built in its own transaction skips WAL and is
# synced at commit. Nothing of it may be in the WAL then, or a crash replays a stale page over
# the synced file: a fresh metapage, and an index that answers as if it were empty.
$node->append_conf('postgresql.conf', 'wal_skip_threshold = 0');
$node->reload;
is($sql->('SHOW wal_level'), 'minimal', 'the cluster runs at wal_level = minimal');
$sql->(qq{
	DROP TABLE IF EXISTS t;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT $rows FROM generate_series(1, 3000) g;
	CHECKPOINT;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
$node->stop('immediate');
$node->start;
check('an index built at wal_level = minimal, after a crash');
$sql->(qq{REINDEX INDEX t_idx; INSERT INTO wal_flush VALUES (2);});
$node->stop('immediate');
$node->start;
check('and rebuilt, after a crash');
$node->stop;
done_testing();
