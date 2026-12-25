# A ==> outside WHERE and ON, where a session or two are needed: the first statement of a session,
# whose own planning loads the library and so installs the hook that binds the ==>, and a prepared
# statement's generic plan while its index is dropped, rebuilt concurrently, retired and replaced.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('outside');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nmax_parallel_workers_per_gather = 0");
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, CASE WHEN g % 10 > 0 THEN 'x' || (g % 3) || ' y' || (g % 5) END FROM generate_series(1, 1000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body);
	CREATE TABLE p (id int, body text) PARTITION BY RANGE (id);
	CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (500);
	CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (500) TO (2000);
	INSERT INTO p SELECT * FROM t;
	CREATE INDEX p_idx ON p USING bitbm25 (body);
	CREATE TABLE plain (id int);
	INSERT INTO plain VALUES (1), (2);
	ANALYZE;
});

# each a session of its own (safe_psql runs one psql): nothing loaded the library before
my $hits = $node->safe_psql('postgres', "SELECT count(*) FROM t WHERE body ==> 'y2'");
is($hits, 200, 'the index answers');
for my $case (
	["SELECT count(*), count(*) FILTER (WHERE body ==> 'y2') FROM t", "1000|$hits"],
	["SELECT count(*), count(*) FILTER (WHERE body ==> 'y2') FROM p", "1000|$hits"],
	["SELECT id, body ==> 'y2' FROM t WHERE id IN (2, 3, 10) ORDER BY id", "2|t\n3|f\n10|"],
	["SELECT t.id FROM plain JOIN t USING (id) ORDER BY t.body ==> 'y2' DESC, id", "2\n1"],
	["UPDATE t SET id = id WHERE id = 2 RETURNING body ==> 'y2'", 't'],
	["SET max_parallel_workers_per_gather = 2; SET parallel_setup_cost = 0; SET min_parallel_table_scan_size = 0; SELECT count(*) FILTER (WHERE body ==> 'y2') FROM t", $hits])
{
	is($node->safe_psql('postgres', $case->[0]), $case->[1], "a session's first statement: $case->[0]");
}

# a generic plan, kept over changes to its index
my $s = $node->background_psql('postgres', on_error_stop => 0);
$s->query_safe(q{SET plan_cache_mode = force_generic_plan; PREPARE q(text) AS SELECT count(*) FILTER (WHERE body ==> $1), count(*) FILTER (WHERE body ==> 'X1') FROM t});
sub run_plan {
	$s->{stderr} = '';
	my $out = $s->query("EXECUTE q('y2')");
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err =~ /ERROR:\s+(.*)/ ? "error: $1" : $out;
}
my $folded = $node->safe_psql('postgres', "SELECT count(*) FROM t WHERE body ==> 'x1'");
my $none = 'error: ==> has no bitbm25 index to read its left side with';
is(run_plan(), "$hits|$folded", 'a generic plan');
$node->safe_psql('postgres', 'REINDEX INDEX CONCURRENTLY t_idx');
is(run_plan(), "$hits|$folded", 'after REINDEX CONCURRENTLY, whose index has another oid');
$node->safe_psql('postgres', 'REINDEX INDEX t_idx');
is(run_plan(), "$hits|$folded", 'after REINDEX');
$node->safe_psql('postgres', 'ALTER INDEX t_idx SET (retired = true)');
is(run_plan(), $none, 'once the index is retired');
$node->safe_psql('postgres', 'ALTER INDEX t_idx RESET (retired)');
is(run_plan(), "$hits|$folded", 'and back');
$node->safe_psql('postgres', 'DROP INDEX t_idx');
is(run_plan(), $none, 'once it is dropped');
$node->safe_psql('postgres', "CREATE INDEX t_ws ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve')");
is(run_plan(), "$hits|0", 'and read as the next index reads it');
$s->quit;

$node->stop;
done_testing();
