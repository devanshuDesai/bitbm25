# VACUUM's cleanup: it flushes, merges as the engine's merge_plan says within its memory, and
# recycles pages (spec "VACUUM"). Results stay exact through every round, and the index stops
# growing once retired pages come back.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use File::Path qw(rmtree);

my $node = PostgreSQL::Test::Cluster->new('merge');
$node->init;
$node->append_conf('postgresql.conf', 'autovacuum = off');
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
$sql->(q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
my @queries = ('a1', 'a2 b3', 'a0 OR c7', '[b1, b2] AND NOT a3', 'c250 OR c251');
# Row scans, ordered scans and counts agree with the table and the engine (bitbm25.test_check).
sub check {
	my ($label) = @_;
	my $bad = join('; ', grep { $_ ne 'ok' } map { $sql->("SELECT bitbm25.test_check('t_idx'::regclass, '$_')") } @queries);
	is($bad, '', "$label: results are exact");
}
my $rows = q{g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300) || repeat(' d' || (g % 17), g % 4)};

# merges_keep_results
my $unmerged = 0;
for my $round (1 .. 20) {
	my $from = $round * 2000;
	$sql->("INSERT INTO t SELECT $rows FROM generate_series($from + 1, $from + 2000) g; DELETE FROM t WHERE id % 13 = $round % 13; VACUUM t;");
	check("round $round") if $round % 4 == 0 || $round < 3;
	$unmerged += $sql->(q{SELECT bitbm25.test_merge_plan('t_idx'::regclass)});
}
is($unmerged, 0, 'merges_keep_results: after every VACUUM, merge_plan has nothing left to merge');
cmp_ok($sql->(q{SELECT bitbm25.test_segments('t_idx'::regclass)}), '<', 12, 'and the segments stay few');
is($sql->(q{SELECT bitbm25.test_pending_rows('t_idx'::regclass)}), '0', 'VACUUM flushed the pending rows');
$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});

# retired_cache_files_deleted, scratch_dir_empty_after
$sql->(q{SELECT count(*) FROM t WHERE body ==> 'a1'});    # maps every segment
$sql->("INSERT INTO t SELECT $rows FROM generate_series(100001, 130000) g; VACUUM t; VACUUM t;");
my $segments = $sql->(q{SELECT bitbm25.test_segments('t_idx'::regclass)});
$sql->(q{SELECT count(*) FROM t WHERE body ==> 'a1'});
my @files = glob($node->data_dir . '/bitbm25_cache/*/*/*/*.seg');
is(scalar(@files), $segments, "retired_cache_files_deleted: $segments segments, as many cache files");
my @scratch = glob($node->data_dir . '/base/pgsql_tmp/*bitbm25*');
is(scalar(@scratch), 0, 'scratch_dir_empty_after');
check('after a large merge');

# vacuum_merge_seeds_cache: a merge writes its output's cache file, before any query
rmtree($node->data_dir . '/bitbm25_cache');
$sql->("INSERT INTO t SELECT $rows FROM generate_series(150001, 160000) g; VACUUM t;");
my @seeded = glob($node->data_dir . '/bitbm25_cache/*/*/*/*.seg');
cmp_ok(scalar(@seeded), '>=', 1, 'vacuum_merge_seeds_cache: the merged segment is mapped without a query');
check('after a seeded merge');

# over_budget_merge_skipped
$sql->("INSERT INTO t SELECT $rows FROM generate_series(200001, 240000) g;");
my ($ret, $out, $err) = $node->psql('postgres', q{SET maintenance_work_mem = '64kB'; VACUUM t;});
is($ret, 0, "over_budget_merge_skipped: VACUUM completes ($err)");
cmp_ok($sql->(q{SELECT bitbm25.test_merge_plan('t_idx'::regclass)}), '>', 0, 'the group it could not afford stays');
check('with a merge skipped');
$sql->(q{VACUUM t;});
is($sql->(q{SELECT bitbm25.test_merge_plan('t_idx'::regclass)}), '0', 'and a VACUUM with memory merges it');
check('after the merge');

# analyze_only_noop, index_cleanup_off
$sql->("INSERT INTO t SELECT $rows FROM generate_series(300001, 300500) g; DELETE FROM t WHERE id % 7 = 0;");
my $state = q{SELECT bitbm25.test_generation('t_idx'::regclass) || ' ' || bitbm25.test_pending_rows('t_idx'::regclass)};
my $before = $sql->($state);
$sql->(q{ANALYZE t;});
is($sql->($state), $before, 'analyze_only_noop');
$sql->(q{VACUUM (INDEX_CLEANUP OFF) t;});
is($sql->($state), $before, 'index_cleanup_off: nothing flushed or merged');
check('after a VACUUM without index cleanup');
$sql->(q{VACUUM t;});
check('and after the VACUUM that catches up');

# index_size_stable: updates of a tenth of the rows, then VACUUM, fifty times
$sql->(q{
	CREATE TABLE s (id int, body text);
	INSERT INTO s SELECT g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300) FROM generate_series(1, 20000) g;
	CREATE INDEX s_idx ON s USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
my ($at5, $max) = (0, 0);
for my $round (1 .. 50) {
	$sql->("UPDATE s SET body = body || ' u$round' WHERE id % 10 = $round % 10; VACUUM s;");
	my $size = $sql->(q{SELECT pg_relation_size('s_idx')});
	diag("round $round: $size bytes, " . $sql->(q{SELECT bitbm25.test_segments('s_idx'::regclass) || ' segments, ' || bitbm25.test_recycle_state('s_idx'::regclass)})) if $ENV{BITBM25_SIZES};
	$at5 = $size if $round == 5;
	$max = $size if $round > 5 && $size > $max;
}
cmp_ok($max, '<=', 2 * $at5, "index_size_stable: $max bytes at most, $at5 after round 5");
is($sql->(q{SELECT bitbm25.test_check('s_idx'::regclass, 'a1 OR u50')}), 'ok', 'and results are exact');
$sql->(q{SELECT bitbm25.verify('s_idx'::regclass)});

# a table emptied: segments with no row left are dropped, not merged
$sql->(q{DELETE FROM s; VACUUM s;});
is($sql->(q{SELECT bitbm25.test_segments('s_idx'::regclass) || ' ' || (SELECT count(*) FROM s WHERE body ==> 'a1')}), '0 0', 'an emptied table leaves no segment');
$sql->(q{INSERT INTO s VALUES (1, 'a1 again'); VACUUM s;});
is($sql->(q{SELECT bitbm25.test_check('s_idx'::regclass, 'a1')}), 'ok', 'and the index goes on');
$node->stop;
done_testing();
