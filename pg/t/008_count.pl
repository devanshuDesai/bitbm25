# count(*) after VACUUM: answered from the visibility map with no heap fetches, and exact; and
# exact again once rows change and pages lose their all-visible bit (spec "Count").
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('count');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'w' || (g % 50) || ' x' || (g % 7) || ' y' || (g % 3) FROM generate_series(1, 30000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	VACUUM (FREEZE) t;
});
my %truth = (
	'w3' => q{body LIKE 'w3 %'},
	'x2 y1' => q{body LIKE '% x2 %' AND body LIKE '% y1'},
	'w1 OR x5' => q{body LIKE 'w1 %' OR body LIKE '% x5 %'},
	'y0 AND NOT x0' => q{body LIKE '% y0' AND body NOT LIKE '% x0 %'},
);
like($node->safe_psql('postgres', q{EXPLAIN SELECT count(*) FROM t WHERE body ==> 'w3'}), qr/Custom Scan \(bitbm25 count\)/, 'the count is the custom scan');
sub check {
	my ($label, $expect_no_fetches) = @_;
	my $total = 0;
	for my $q (sort keys %truth) {
		my $out = $node->safe_psql('postgres', qq{SELECT count(*) FROM t WHERE body ==> '$q'; SELECT bitbm25.test_heap_fetches();});
		my ($got, $fetches) = split /\n/, $out;
		my $want = $node->safe_psql('postgres', qq{SELECT count(*) FROM t WHERE $truth{$q}});
		is($got, $want, "$label: count of '$q'");
		is($fetches, '0', "$label: '$q' counted without heap fetches") if $expect_no_fetches;
		$total += $fetches;
	}
	ok($total > 0, "$label: pages no longer all-visible are fetched") unless $expect_no_fetches;
}
check('vacuumed', 1);
# deletes only: new row versions reach the index with the pending list (Task 21)
$node->safe_psql('postgres', q{DELETE FROM t WHERE id % 11 = 0});
check('after deletes', 0);
# SERIALIZABLE: the count takes the table's predicate lock, as the scan does
is($node->safe_psql('postgres', q{BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT count(*) FROM t WHERE body ==> 'w3' \gset
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock' AND relation = 't'::regclass AND pid = pg_backend_pid(); COMMIT;}), '1', 'a serializable count holds the predicate lock');
# rows of many lengths, so the engine's length order spreads each of its blocks over the whole
# table: one page losing its bit costs the fetches of that page's rows, not of every block's
$node->safe_psql('postgres', q{
	CREATE TABLE s (id int, body text);
	INSERT INTO s SELECT g, 'w' || (g % 5) || repeat(' f', g % 40) FROM generate_series(1, 30000) g;
	CREATE INDEX s_idx ON s USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	VACUUM (FREEZE) s;
	DELETE FROM s WHERE id = 1;
});
my ($got, $fetches) = split /\n/, $node->safe_psql('postgres', q{SELECT count(*) FROM s WHERE body ==> 'w1'; SELECT bitbm25.test_heap_fetches();});
is($got, $node->safe_psql('postgres', q{SELECT count(*) FROM s WHERE body LIKE 'w1%'}), 'spread rows: the count is exact');
my $on_page = $node->safe_psql('postgres', q{SELECT count(*) FROM s WHERE (ctid::text::point)[0] = 0 AND body LIKE 'w1%'});
cmp_ok($fetches, '<=', $on_page + 1, "spread rows: only the changed page's rows are fetched");
# a grouped aggregate's estimated state counts each row's visibility on pages not all-visible
# (covering_tests::estimate_counts_visibility): once VACUUM has made every page all-visible, the
# aggregate is computed in the index under 64kB of work_mem
$node->safe_psql('postgres', q{
	CREATE TABLE g (id int, body text, cat text COLLATE "C");
	INSERT INTO g SELECT g, 'x', 'c' || (g % 5) FROM generate_series(1, 50000) g;
	CREATE INDEX g_idx ON g USING bitbm25 (body, id, cat bitbm25_keyword_ops);
	VACUUM ANALYZE g;
});
my $grouped = q{SELECT cat, count(*), sum(id) FROM g WHERE body ==> 'x' GROUP BY cat ORDER BY cat};
like($node->safe_psql('postgres', "SET work_mem = '64kB'; EXPLAIN $grouped"), qr/Custom Scan \(bitbm25 count\)/, 'all-visible: the grouped aggregate is computed in the index');
is($node->safe_psql('postgres', "SET work_mem = '64kB'; $grouped"), $node->safe_psql('postgres', "SET bitbm25.enable_aggregate_scan = off; $grouped"), 'all-visible: and equals Postgres\'s');
$node->stop;
done_testing();
