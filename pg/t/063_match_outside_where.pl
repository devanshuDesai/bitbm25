# A ==> outside WHERE and ON, where a session or two are needed: the first statement of a session,
# whose own planning loads the library and so installs the hook that binds the ==>, and what a
# session keeps between statements (a prepared statement's generic plan, a PL/pgSQL function's, a
# view's rule) while the index is rebuilt concurrently, retired, dropped and replaced: planning
# writes the binding over the statement's own tree, which must be no one else's.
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
	# (planned before the table whose index reads it is looked at)
	["SELECT count(*) FROM t WHERE (SELECT t.body ==> 'y2')", $hits],
	["SELECT count(*) FROM p WHERE (SELECT count(*) FROM plain WHERE p.body ==> 'y2') = 2", $hits],
	["SELECT count(*) FILTER (WHERE body ==> ANY (ARRAY['y2', 'nosuch'])), count(*) FILTER (WHERE body ==> ANY (ARRAY[]::text[])) FROM t", "$hits|0"],
	["SELECT count(*) FROM (SELECT body FROM t OFFSET 0) s WHERE body ==> 'y2'", $hits],
	["INSERT INTO t VALUES (-1, 'x y2') RETURNING body ==> 'y2'", 't'],
	["DELETE FROM t WHERE id = -1 RETURNING id", '-1'],
	["SET max_parallel_workers_per_gather = 2; SET parallel_setup_cost = 0; SET min_parallel_table_scan_size = 0; SELECT count(*) FILTER (WHERE body ==> 'y2') FROM t", $hits])
{
	is($node->safe_psql('postgres', $case->[0]), $case->[1], "a session's first statement: $case->[0]");
}

# a document nested deeper than Postgres's parser or stack allows is an error, and the server stays up
for my $depth (200, 1000, 2000, 5000, 20000)
{
	my ($ret, $out, $err) = $node->psql('postgres', 'SELECT count(*) FROM t WHERE ' . 'coalesce(' x $depth . 'body' . ", '')" x $depth . " ==> 'y2'");
	like($err, $depth < 1000 ? qr/needs a bitbm25 index/ : qr/needs a bitbm25 index|stack depth limit exceeded|memory exhausted/, "a document $depth deep");
}
unlike(slurp_file($node->logfile), qr/terminated by signal/, 'which ends no session');
my $deep = 'coalesce(' x 200 . 's.body' . ", '')" x 200;
is($node->safe_psql('postgres', "SELECT count(c) FROM (SELECT $deep AS c FROM (SELECT DISTINCT id, body FROM t) s WHERE s.body ==> 'y2' OFFSET 0) q"), $hits, 'a deep select list beside a search that goes into a subquery');

# a generic plan, kept over changes to its index
my $s = $node->background_psql('postgres', on_error_stop => 0);
$s->query_safe(q{
	CREATE FUNCTION f(q text) RETURNS text LANGUAGE plpgsql AS $$
		DECLARE n bigint; BEGIN SELECT count(*) FILTER (WHERE body ==> q) INTO n FROM t; RETURN n || (SELECT ' ' || (body ==> 'y2')::text FROM t WHERE id = 2); END $$;
	CREATE VIEW v AS SELECT id, body ==> 'y2' AS hit FROM t});
my $rule = $s->query_safe("SELECT pg_get_viewdef('v')");
like($rule, qr/body ==> 'y2'/, "the view's rule");
$s->query_safe(q{SET plan_cache_mode = force_generic_plan; 
	PREPARE q(text) AS SELECT count(*) FILTER (WHERE body ==> $1), count(*) FILTER (WHERE body ==> 'X1') FROM t;
	PREPARE r(text) AS SELECT count(*) FILTER (WHERE body ==> $1), count(*) FILTER (WHERE body ==> 'X1') FROM t HAVING count(*) > 0;
	PREPARE any_of(text) AS SELECT count(*) FILTER (WHERE body ==> ANY (ARRAY[$1, 'nosuch'])), count(*) FILTER (WHERE body ==> ANY (ARRAY['X1'])) FROM t HAVING count(*) > 0;
	PREPARE output(text) AS SELECT count(*) FILTER (WHERE body ==> $1), count(*) FILTER (WHERE body ==> 'X1') FROM (SELECT body FROM t OFFSET 0) s;
	PREPARE outer_row(text) AS SELECT count(*) FILTER (WHERE (SELECT t.body ==> $1)), count(*) FILTER (WHERE (SELECT t.body ==> 'X1')) FROM t});
like($s->query_safe("EXPLAIN EXECUTE q('y2')"), qr/bitbm25 count/, 'one from the index');
unlike($s->query_safe("EXPLAIN EXECUTE r('y2')"), qr/bitbm25/, "one on each row (the index lacks the rows without a text, which count(*) counts)");
# what each answers
sub run_each {
	my %by = map { $_ => run_plan("EXECUTE $_('y2')") } qw(q r any_of outer_row output);
	my %answers = map { $_ => 1 } values %by;
	return keys %answers == 1 ? $by{q} : join(', ', map { "$by{$_} by $_" } sort keys %by);
}
sub run_plan {
	my ($sql) = @_;
	$s->{stderr} = '';
	my $out = $s->query($sql);
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err =~ /ERROR:\s+(.*)/ ? "error: $1" : $out;
}
# the function's cached plans and the view, in the same session
sub kept {
	my ($want, $when) = @_;
	is(run_plan("SELECT f('y2')"), $want =~ /^error/ ? $want : "$want true", "a function's plans $when");
	is(run_plan('SELECT count(*) FILTER (WHERE hit) FROM v'), $want, "a view $when");
	is(run_plan("SELECT pg_get_viewdef('v')"), $rule, "the view's rule is as written $when");
}
my $folded = $node->safe_psql('postgres', "SELECT count(*) FROM t WHERE body ==> 'x1'");
my $none = 'error: ==> has no bitbm25 index to read its left side with';
is(run_each(), "$hits|$folded", 'a generic plan');
is(run_each(), "$hits|$folded", 'and again');
kept($hits, 'before a change');
kept($hits, 'and again');
$node->safe_psql('postgres', 'REINDEX INDEX CONCURRENTLY t_idx');
is(run_each(), "$hits|$folded", 'after REINDEX CONCURRENTLY, whose index has another oid');
kept($hits, 'after REINDEX CONCURRENTLY');
$node->safe_psql('postgres', 'REINDEX INDEX t_idx');
is(run_each(), "$hits|$folded", 'after REINDEX');
$node->safe_psql('postgres', 'ALTER INDEX t_idx SET (retired = true)');
is(run_each(), $none, 'once the index is retired');
$node->safe_psql('postgres', 'ALTER INDEX t_idx RESET (retired)');
is(run_each(), "$hits|$folded", 'and back');
$node->safe_psql('postgres', 'DROP INDEX t_idx');
is(run_each(), $none, 'once it is dropped');
kept($none, 'once it is dropped');
$node->safe_psql('postgres', 'CREATE INDEX t_again ON t USING bitbm25 (body)');
is(run_each(), "$hits|$folded", 'by an index of another name');
kept($hits, 'by an index of another name');
$node->safe_psql('postgres', 'DROP INDEX t_again');
$node->safe_psql('postgres', "CREATE INDEX t_ws ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', case_folding = 'preserve')");
is(run_each(), "$hits|0", 'and read as the next index reads it');
$s->quit;

# The aggregate from the whole index under every state of the visibility map and of the index: each
# answer against Postgres's own over the rows, in the same snapshot
$node->safe_psql('postgres', q{
	CREATE TABLE w (id int, k int, body text);
	INSERT INTO w SELECT g, g % 7, CASE WHEN g % 10 > 0 THEN 'x' || (g % 3) || ' y' || (g % 5) END FROM generate_series(1, 20000) g;
	CREATE INDEX w_idx ON w USING bitbm25 (body, k, id);
});
my $agg = "SELECT k, count(*), count(*) FILTER (WHERE body ==> 'y2 x1'), sum(id) FILTER (WHERE NOT body ==> 'y2') FROM w GROUP BY k ORDER BY k";
like($node->safe_psql('postgres', "EXPLAIN $agg"), qr/bitbm25 count/, 'planned from the index');
sub same { # in `$s` (its snapshot), or a new session
	my ($name, $s) = @_;
	my $run = sub { return $s ? $s->query_safe($_[0]) : $node->safe_psql('postgres', $_[0]) };
	my $own = $run->("SET bitbm25.enable_aggregate_scan = off; $agg");
	is($run->("SET bitbm25.enable_aggregate_scan = on; $agg"), $own, $name);
	return $own;
}
my $first = same('no page all-visible');
$node->safe_psql('postgres', 'VACUUM ANALYZE w');
is(same('every page all-visible'), $first, 'the same rows');
my $old = $node->background_psql('postgres');
$old->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM w');
$node->safe_psql('postgres', "DELETE FROM w WHERE id % 5 = 1; UPDATE w SET body = 'x1 y2' WHERE id % 97 = 0; INSERT INTO w SELECT g, g % 7, 'x1 y2 new' FROM generate_series(30001, 30500) g");
my $writer = $node->background_psql('postgres');
$writer->query_safe("BEGIN; DELETE FROM w WHERE id % 3 = 0; INSERT INTO w SELECT g, 1, 'x1 y2' FROM generate_series(40001, 40100) g");
is(same('a snapshot before the changes', $old), $first, 'sees none of them');
isnt(same('beside an open transaction, with rows pending'), $first, 'a new snapshot sees the committed ones');
$node->safe_psql('postgres', 'VACUUM w');
is(same('after a VACUUM beside the old snapshot', $old), $first, 'which still sees what it saw');
$old->query_safe('COMMIT');
$writer->query_safe('COMMIT');
$node->safe_psql('postgres', 'VACUUM w');
same('after the last VACUUM');
$_->quit for $old, $writer;

# A snapshot from before a column became NOT NULL sees the rows without a text that were deleted for it,
# and an index of the text alone never held them: they are counted from the table
$node->safe_psql('postgres', q{
	CREATE TABLE n (id int, body text);
	INSERT INTO n SELECT g, CASE WHEN g % 10 > 0 THEN 'x' || g % 3 END FROM generate_series(1, 2000) g;
	CREATE INDEX n_idx ON n USING bitbm25 (body); ANALYZE n;
});
my $counts = "SELECT count(*), count(*) FILTER (WHERE body ==> 'x1') FROM n";
$old = $node->background_psql('postgres');
$old->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1');
$node->safe_psql('postgres', 'DELETE FROM n WHERE body IS NULL; ALTER TABLE n ALTER body SET NOT NULL');
is($old->query_safe($counts), '2000|600', 'an old snapshot counts the rows that were there');
unlike($old->query_safe("EXPLAIN $counts"), qr/bitbm25 count/, 'by the table');
like($node->safe_psql('postgres', "EXPLAIN $counts"), qr/bitbm25 count/, 'a new one by the index');
is($node->safe_psql('postgres', $counts), '1800|600', 'those that are');
$old->query_safe('COMMIT');
is($old->query_safe($counts), '1800|600', 'as the old session does from then on');
like($old->query_safe("EXPLAIN $counts"), qr/bitbm25 count/, 'by the index too');
$old->quit;

$node->stop;
done_testing();
