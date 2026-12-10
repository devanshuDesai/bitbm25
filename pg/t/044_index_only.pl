# Index-only output (A6, spec §6 "Index-only output") with real VACUUMs: covered columns of every
# kind returned from the index on all-visible pages equal the heap's, HOT-updated rows, pages not
# all-visible (fetched), pending rows, keyword bytes.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('index_only');
$node->init;
$node->append_conf('postgresql.conf', "max_parallel_workers_per_gather = 0\nautovacuum = off");
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE c (id int, i2 int2, i8 int8, f4 float4, f8 float8, n numeric(10,2), b bool, d date, ts timestamp,
		tz timestamptz, u uuid, k text COLLATE "C", v varchar, r int4range, x int, body text);
	INSERT INTO c SELECT g, (g % 100)::int2, g * 1000000007::int8,
		CASE g % 50 WHEN 0 THEN '-0'::float4 WHEN 1 THEN 'NaN' WHEN 2 THEN 'Infinity' ELSE g / 7.0 END,
		CASE g % 40 WHEN 0 THEN '-0'::float8 WHEN 1 THEN '-Infinity' WHEN 2 THEN 'NaN' ELSE g / 3.0 END,
		g / 8.0, g % 3 = 0, DATE '2020-01-01' + g, TIMESTAMP '2020-01-01' + g * INTERVAL '1 hour',
		CASE g % 30 WHEN 0 THEN 'infinity'::timestamptz ELSE TIMESTAMPTZ '2020-01-01 00:00+00' + g * INTERVAL '1 minute' END,
		md5(g::text)::uuid, CASE g % 19 WHEN 0 THEN '' WHEN 1 THEN 'naïve' WHEN 2 THEN '日本' ELSE 'k' || g % 17 END,
		'v' || g % 5, CASE g % 23 WHEN 0 THEN 'empty'::int4range ELSE int4range(g, g + 10) END, g,
		'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100
	  FROM generate_series(1, 5000) g;
	UPDATE c SET i2 = NULL, f8 = NULL, n = NULL, ts = NULL, k = NULL, r = NULL, u = NULL WHERE id % 13 = 0;
	CREATE INDEX c_idx ON c USING bitbm25 (body, id, i2, i8, f4, f8, n, b, d, ts, tz, u, k bitbm25_keyword_ops,
		v bitbm25_keyword_ops, r) WITH (tokenizer = 'whitespace');
	VACUUM (ANALYZE) c;
});

my $cols = 'id, i2, i8, f4, f8, n, b, d, ts, tz, u, k, k::bytea, v, r';
my @queries = (
	"SELECT $cols FROM c WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 50",
	"SELECT $cols, bitbm25.score(ctid) FROM c WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 50",
	"SELECT $cols FROM c WHERE body ==> 'w1'",
	"SELECT $cols FROM c WHERE body ==> 'w2 OR w3' AND i2 > 10",
);

# A query's rows as text, with index-only output on (or Postgres's index-only scans off).
sub rows {
	my ($sql, $iso) = @_;
	my $set = $iso ? '' : 'SET enable_indexonlyscan = off;';
	return $node->safe_psql('postgres', "SET bitbm25.enable_index_only = on; $set SELECT q::text FROM ($sql) q");
}

sub plan_of {
	my ($sql, $opts) = @_;
	return $node->safe_psql('postgres', "SET bitbm25.enable_index_only = on; EXPLAIN ($opts) $sql");
}

# The heap fetches EXPLAIN ANALYZE counts for the bitbm25 node.
sub fetches {
	my ($sql) = @_;
	my $plan = plan_of($sql, 'ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF');
	return $plan =~ /Heap Fetches: (\d+)/ ? $1 : "none in:\n$plan";
}

sub equals_heap {
	my ($what) = @_;
	for my $q (@queries) {
		my $on = rows($q, 1);
		ok(length($on) > 0, "$what: rows: $q");
		is($on, rows($q, 0), "$what: equals the heap's: $q");
	}
}

# index_only_equals_heap
for my $q (@queries) {
	like(plan_of($q, 'COSTS OFF'), qr/Output From Index: id, i2, i8, f4, f8, n, b, d, ts, tz, u, k, v, r/, "planned index-only: $q");
	is(fetches($q), 0, "no heap fetch: $q");
}
equals_heap('vacuumed');

# keyword_bytes_exact: the stored bytes, not a lossy copy
is($node->safe_psql('postgres', q{SET bitbm25.enable_index_only = on;
	SELECT string_agg(DISTINCT encode(k::bytea, 'hex'), ',' ORDER BY encode(k::bytea, 'hex')) FROM c WHERE body ==> 'w1 OR w2 OR w3' AND id % 19 < 3}),
	$node->safe_psql('postgres', q{SELECT string_agg(DISTINCT encode(k::bytea, 'hex'), ',' ORDER BY encode(k::bytea, 'hex')) FROM c WHERE id % 19 < 3
		AND (body ~ '(^| )w[123]( |$)')}),
	'keyword bytes: naïve, 日本 and the empty string as stored');

# index_only_hot_updated: an unindexed column's update is HOT (fillfactor 50); after VACUUM the
# index's chain-root entries give the covered values
$node->safe_psql('postgres', q{
	CREATE TABLE h (id int, i8 int8, x int, body text) WITH (fillfactor = 50);
	INSERT INTO h SELECT g, g * 3, 0, 'w' || g % 10 FROM generate_series(1, 2000) g;
	CREATE INDEX h_idx ON h USING bitbm25 (body, id, i8) WITH (tokenizer = 'whitespace');
	UPDATE h SET x = 1 WHERE id % 10 = 1;
	SELECT pg_stat_force_next_flush();
});
cmp_ok($node->safe_psql('postgres', q{SELECT n_tup_hot_upd FROM pg_stat_user_tables WHERE relname = 'h'}), '>=', 150, 'the updates were HOT');
$node->safe_psql('postgres', 'VACUUM h');
my $hq = "SELECT id, i8 FROM h WHERE body ==> 'w1' ORDER BY id";
is(rows($hq, 1), rows($hq, 0), 'HOT-updated rows: equal the heap');
is(fetches($hq), 0, 'HOT-updated rows: no heap fetch');

# index_only_heap_fallback: rows updated since (their pages not all-visible) are fetched
$node->safe_psql('postgres', 'UPDATE c SET i2 = i2 + 1 WHERE id < 50');
equals_heap('updated');
cmp_ok(fetches("SELECT $cols FROM c WHERE body ==> 'w1'"), '>=', 1, 'pages not all-visible: fetched');

# index_only_pending_rows: rows inserted after the build stay pending (no index cleanup), their
# pages all-visible: their values come from the pending segment
$node->safe_psql('postgres', q{
	VACUUM c;
	INSERT INTO c SELECT g, (g % 100)::int2, g, g, g, g, true, DATE '2021-01-01', NULL, NULL, NULL, 'p' || g, 'q', NULL, g,
		'w1 pending' FROM generate_series(5001, 5100) g;
	VACUUM (INDEX_CLEANUP OFF) c;
});
my $pq = "SELECT $cols FROM c WHERE body ==> 'pending'";
is(rows($pq, 1), rows($pq, 0), 'pending rows: equal the heap');
like(rows($pq, 1), qr/5100/, 'pending rows: found');
is(fetches($pq), 0, 'pending rows: no heap fetch');
equals_heap('pending');

$node->stop;
done_testing();
