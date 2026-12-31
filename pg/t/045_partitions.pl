# Partitioned tables (Part C, spec §4) where a test needs a cluster of its own.
#
# score_bound_part_missing (R7): a database whose pg_bitbm25 objects lack score_bound_part (an
# older extension script, or dropped) refuses a scored query over a partitioned table with
# query-unsupported, its HINT saying to recreate the extension; a plain table's score is
# unaffected. Each statement runs in a fresh session: scan/mod.rs caches the function oids per
# backend.
#
# count_over_partitions: a count's visibility map, which a test inside one transaction can't fill.
#
# partition_by_flush_crash (C6): a crash after a flush has written its per-range segments and
# before the one swap that publishes them with the moved pending head. After recovery every row
# is counted once (through the index as in the heap: none both pending and in a segment), the
# index verifies, and after a VACUUM no page is unaccounted and every segment lies in one range.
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

# count_over_partitions: where VACUUM marked every page all-visible, no partition's count reads the
# heap; with rows deleted and added since, and after the next VACUUM, it still counts the rows.
my $count = "SELECT count(*) FROM docs_p WHERE body ==> 'w1 OR w2 OR w3 OR w4 OR w5'";
my $rows = "SELECT count(*) FROM (SELECT id FROM docs_p WHERE body ==> 'w1 OR w2 OR w3 OR w4 OR w5' OFFSET 0) r";
my $restore = 'TRUNCATE docs_p; INSERT INTO docs_p SELECT * FROM plain';
# the map copied whole, and asked about each row alone, as for few matches in a large heap
for my $alone (0, 1000000) {
	my $sql = sub { (split /\n/, $node->safe_psql('postgres', "SELECT bitbm25.test_count_rows_alone($alone); $_[0]"), 2)[1] };
	my $how = $alone ? 'each row alone' : 'the whole map';
	$node->safe_psql('postgres', 'VACUUM (ANALYZE, FREEZE) docs_p');
	my $plan = $sql->("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) $count");
	is(scalar(() = $plan =~ /Custom Scan \(bitbm25 count\)/g), 2, "$how: each partition counted in its index");
	is(scalar(() = $plan =~ /Heap Fetches: 0\b/g), 2, "$how: and none reads the heap");
	is($sql->($count), $node->safe_psql('postgres', $rows), "$how: every page all-visible: the rows counted");
	$node->safe_psql('postgres', q{DELETE FROM docs_p WHERE id % 100 = 1 AND id < 600; INSERT INTO docs_p SELECT g, 'w1' FROM generate_series(300, 700, 9) g});
	is($sql->($count), $node->safe_psql('postgres', $rows), "$how: rows deleted and added since: the rows counted");
	$node->safe_psql('postgres', 'VACUUM docs_p');
	is($sql->($count), $node->safe_psql('postgres', $rows), "$how: after VACUUM: the rows counted");
	$node->safe_psql('postgres', $restore);
}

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

my $c = PostgreSQL::Test::Cluster->new('partition_by_crash');
$c->init;
$c->append_conf('postgresql.conf', "max_parallel_workers_per_gather = 0\nautovacuum = off\nshared_preload_libraries = 'injection_points'");
$c->start;
my $sql = sub { $c->safe_psql('postgres', $_[0]) };
$sql->(q{
	CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points; CREATE TABLE wal_flush (x int);
	CREATE TABLE pb (id int, tenant int, body text);
	INSERT INTO pb SELECT g, g % 64, 'w' || g % 100 || ' w' || g * 7 % 100 FROM generate_series(1, 6400) g;
	CREATE INDEX pb_idx ON pb USING bitbm25 (body, tenant) WITH (partition_by = 'tenant', target_segment_count = 4);
	INSERT INTO pb SELECT g, CASE WHEN g % 9 = 0 THEN NULL ELSE g % 64 END, 'w' || g % 100 FROM generate_series(10001, 11000) g;
});
my $every = "SELECT count(*) FROM pb WHERE body ==> '" . join(' OR ', map { "w$_" } 0 .. 99) . "'";
my $info = "SELECT (i->'pending'->>'rows')::int + (i->'segments'->>'rows')::int - (i->'segments'->>'excluded')::int, i->'partition_by'->>'unplaced_rows', i->'segments'->>'count' FROM bitbm25.index_info('pb_idx'::regclass) i";
my $committed = $sql->('SELECT count(*) FROM pb');
is($sql->($every), $committed, 'before the crash: every row through the index');
my ($held, undef, $segments) = split /\|/, $sql->($info);
is($held, $committed, 'before the crash: the index holds every row once (1,000 pending)');
my $session = $c->background_psql('postgres');
$session->query_safe("SELECT injection_points_attach('bitbm25-flush-ranges-before-swap', 'wait')");
$session->query_until(qr/go/, "\\echo go\nVACUUM pb;\n");
$c->wait_for_event('client backend', 'bitbm25-flush-ranges-before-swap');
$sql->('INSERT INTO wal_flush VALUES (1)'); # the flush's claims made durable
$c->stop('immediate');
eval { $session->quit };
$c->start;
is($sql->('SELECT count(*) FROM pb'), $committed, 'after recovery: the table holds its committed rows');
is($sql->($every), $committed, 'after recovery: every row counted once through the index');
my ($after, undef, $after_segments) = split /\|/, $sql->($info);
is($after, $committed, 'after recovery: none both pending and in a segment');
is($after_segments, $segments, 'after recovery: no segment of the crashed flush published');
$sql->(q{SELECT bitbm25.verify('pb_idx'::regclass, true)});
pass('after recovery: the index verifies');
$sql->('VACUUM pb');
my ($done, $unplaced, $flushed) = split /\|/, $sql->($info);
is($done, $committed, 'after VACUUM: every row in a segment, once');
is($unplaced, '0', 'after VACUUM: every segment within one range');
cmp_ok($flushed, '>', $segments, 'after VACUUM: the flush published its segments');
is($sql->($every), $committed, 'after VACUUM: every row counted once through the index');
is($sql->(q{SELECT unaccounted FROM bitbm25.test_page_accounting('pb_idx'::regclass)}), '0', 'after VACUUM: no page unaccounted');
$c->stop;
done_testing();
