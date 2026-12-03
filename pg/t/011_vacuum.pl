# VACUUM proper: dead rows leave the index's answers before the heap forgets them, so counts
# from the visibility map stay exact; several bulk-delete rounds in one VACUUM agree with one.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('vacuum');
$node->init;
$node->append_conf('postgresql.conf', 'autovacuum = off');
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'w' || (g % 50) || ' x' || (g % 7) || ' y' || (g % 3) FROM generate_series(1, 30000) g;
	-- (never rewritten for its deleted rows, so the exclusions stay to be counted)
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
});
my %truth = (
	'w3' => q{body LIKE 'w3 %'},
	'x2 y1' => q{body LIKE '% x2 %' AND body LIKE '% y1'},
	'w1 OR x5' => q{body LIKE 'w1 %' OR body LIKE '% x5 %'},
	'y0 AND NOT x0' => q{body LIKE '% y0' AND body NOT LIKE '% x0 %'},
);
# Counts and row scans equal LIKE's truth; with $no_fetches, the counts read no heap row.
sub check {
	my ($label, $no_fetches) = @_;
	$node->safe_psql('postgres', q{SELECT bitbm25.test_heap_fetches()});
	for my $q (sort keys %truth) {
		my $want = $node->safe_psql('postgres', "SELECT count(*) FROM t WHERE $truth{$q}");
		my $out = $node->safe_psql('postgres', "SELECT count(*) FROM t WHERE body ==> '$q'; SELECT bitbm25.test_heap_fetches()");
		my ($got, $fetches) = split /\n/, $out;
		is($got, $want, "$label: count of '$q'");
		is($fetches, '0', "$label: '$q' counted without the heap") if $no_fetches;
		is($node->safe_psql('postgres', "SELECT count(*), count(DISTINCT id) FROM (SELECT id FROM t WHERE body ==> '$q' OFFSET 0) x"), "$want|$want", "$label: rows of '$q'");
	}
}

# deleted rows, then VACUUM: the map says all-visible, and the index no longer holds them
$node->safe_psql('postgres', q{DELETE FROM t WHERE id % 10 < 3; VACUUM t;});
check('after delete and vacuum', 1);
is($node->safe_psql('postgres', q{SELECT bitbm25.test_excluded('t_idx'::regclass)}), '9000', 'the dead rows are excluded');
is($node->safe_psql('postgres', q{SELECT reltuples::bigint FROM pg_class WHERE relname = 't_idx'}), '21000', 'and the index reports the rows left');

# updated rows: old versions excluded, new versions (pending, then flushed by VACUUM) found
$node->safe_psql('postgres', q{UPDATE t SET body = 'w3 x2 y1' WHERE id % 10 = 5; INSERT INTO t SELECT g, 'w3 x9 y9' FROM generate_series(40001, 40500) g;});
check('after update, before vacuum', 0);
$node->safe_psql('postgres', q{VACUUM t;});
check('after update and vacuum', 1);
is($node->safe_psql('postgres', q{SELECT bitbm25.test_pending_rows('t_idx'::regclass)}), '0', 'VACUUM flushed the pending rows');

# a second VACUUM with nothing dead changes nothing
my $generation = $node->safe_psql('postgres', q{SELECT bitbm25.test_generation('t_idx'::regclass)});
$node->safe_psql('postgres', q{VACUUM t;});
check('after an idle vacuum', 1);

# several bulk-delete rounds: VACUUM's dead-TID store holds little under 64 kB
$node->safe_psql('postgres', q{
	CREATE TABLE r (id int, body text);
	INSERT INTO r SELECT g, 'r' || (g % 5) || ' ' || repeat('pad ', 50) FROM generate_series(1, 200000) g;
	CREATE INDEX r_idx ON r USING bitbm25 (body) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
	DELETE FROM r WHERE id % 2 = 0;
});
my ($ret, $out, $err) = $node->psql('postgres', q{SET maintenance_work_mem = '64kB'; VACUUM (VERBOSE) r;});
my ($rounds) = $err =~ /index scans: (\d+)/;
cmp_ok($rounds, '>', 1, "repeated_rounds_idempotent: VACUUM made $rounds bulk-delete rounds");
$node->safe_psql('postgres', q{SELECT bitbm25.test_heap_fetches()});
is($node->safe_psql('postgres', q{SELECT count(*) FROM r WHERE body ==> 'r1'; SELECT bitbm25.test_heap_fetches()}), "20000\n0", 'and counts are exact, from the map');
is($node->safe_psql('postgres', q{SELECT count(*) FROM (SELECT id FROM r WHERE body ==> 'pad' OFFSET 0) x}), '100000', 'and rows');
is($node->safe_psql('postgres', q{SELECT bitbm25.test_excluded('r_idx'::regclass)}), '100000', 'every dead row excluded once');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass); SELECT bitbm25.verify('r_idx'::regclass)});

# A table with two more indexes: a plain VACUUM vacuums them in parallel, and its leader runs
# ours inside that parallel operation, where no transaction id can be assigned.
$node->safe_psql('postgres', q{
	CREATE TABLE m (id int PRIMARY KEY, n int, body text);
	INSERT INTO m SELECT g, g % 1000, 'm' || (g % 5) || ' ' || repeat('pad ', 20) FROM generate_series(1, 100000) g;
	CREATE INDEX m_n ON m (n);
	CREATE INDEX m_idx ON m USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	DELETE FROM m WHERE id % 3 = 0;
	INSERT INTO m SELECT g, 0, 'm1 late' FROM generate_series(200001, 200500) g;
});
($ret, $out, $err) = $node->psql('postgres', q{SET min_parallel_index_scan_size = 0; VACUUM (VERBOSE, PARALLEL 2) m;});
is($ret, 0, "VACUUM of a table with other indexes succeeds") or diag($err);
like($err, qr/launched [1-9]\d* parallel vacuum worker/, 'and it was a parallel VACUUM');
is($node->safe_psql('postgres', q{SELECT count(*) FROM m WHERE body ==> 'm1'}), $node->safe_psql('postgres', q{SELECT count(*) FROM m WHERE body LIKE 'm1 %'}), 'counts are exact after it');
is($node->safe_psql('postgres', q{SELECT bitbm25.test_check('m_idx'::regclass, 'm1 OR late')}), 'ok', 'and results');
is($node->safe_psql('postgres', q{SELECT in_flight || ' ' || unaccounted FROM bitbm25.test_page_accounting('m_idx'::regclass)}), '0 0', 'and nothing is left claimed');

# REINDEX CONCURRENTLY builds a second index beside the first and swaps them
$node->safe_psql('postgres', q{REINDEX INDEX CONCURRENTLY m_idx;});
is($node->safe_psql('postgres', q{SELECT bitbm25.test_check('m_idx'::regclass, 'm1 OR late')}), 'ok', 'REINDEX CONCURRENTLY: results are exact');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('m_idx'::regclass)});
$node->stop;
done_testing();
