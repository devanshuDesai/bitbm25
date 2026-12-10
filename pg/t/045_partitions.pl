# Partitioned tables (Part C, spec §4) where a test needs a cluster of its own.
#
# score_bound_part_missing (R7): a database whose pg_bitbm25 objects lack score_bound_part (an
# older extension script, or dropped) refuses a scored query over a partitioned table with
# query-unsupported, its HINT saying to recreate the extension; a plain table's score is
# unaffected. Each statement runs in a fresh session: scan/mod.rs caches the function oids per
# backend.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('partitions');
$node->init;
$node->append_conf('postgresql.conf', "max_parallel_workers_per_gather = 0\nautovacuum = off");
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE docs_p (id int, body text) PARTITION BY RANGE (id);
	CREATE TABLE docs_p1 PARTITION OF docs_p FOR VALUES FROM (MINVALUE) TO (500);
	CREATE TABLE docs_p2 PARTITION OF docs_p FOR VALUES FROM (500) TO (MAXVALUE);
	INSERT INTO docs_p SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(0, 999) g;
	CREATE INDEX docs_p_idx ON docs_p USING bitbm25 (body);
	CREATE TABLE plain (id int, body text);
	INSERT INTO plain SELECT * FROM docs_p;
	CREATE INDEX plain_idx ON plain USING bitbm25 (body);
});

my $scored = "SELECT id FROM docs_p WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 3";
my $each = "SELECT id FROM (SELECT id, bitbm25.score(ctid) s FROM docs_p1 WHERE body ==> 'w1'
	UNION ALL SELECT id, bitbm25.score(ctid) FROM docs_p2 WHERE body ==> 'w1') q ORDER BY s DESC, id LIMIT 3";
my $plain = "SELECT id FROM plain WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC, id LIMIT 3";
is($node->safe_psql('postgres', $scored), $node->safe_psql('postgres', $each), 'scored over partitions: the top 3 of each partition\'s own scores');
like($node->safe_psql('postgres', "EXPLAIN (VERBOSE, COSTS OFF) $scored"), qr/score_bound_part\(/, 'bound by score_bound_part');
my $want = $node->safe_psql('postgres', $plain);

$node->safe_psql('postgres', q{
	ALTER EXTENSION pg_bitbm25 DROP FUNCTION bitbm25.score_bound_part(tid, oid, bigint);
	DROP FUNCTION bitbm25.score_bound_part(tid, oid, bigint);
});
my ($ret, $out, $err) = $node->psql('postgres', "\\set VERBOSITY verbose\n$scored");
isnt($ret, 0, 'refused without score_bound_part');
like($err, qr/ERROR:  0A000: a score over a partitioned table or an inheritance parent needs bitbm25\.score_bound_part/, 'query-unsupported names the function');
like($err, qr/HINT:  Recreate the extension .*See bitbm25 error query-unsupported\./, 'the hint says to recreate the extension');
is($node->safe_psql('postgres', $plain), $want, 'a plain table\'s score is unaffected');

$node->stop;
done_testing();
