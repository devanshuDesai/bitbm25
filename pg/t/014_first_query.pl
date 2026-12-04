# The first statement of a new connection (whose planning loads the library) binds its scores:
# a self-join's two scores equal what each side's own query gives.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('first_query');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'x' || (g % 3) || ' y' || (g % 5) || ' x0' FROM generate_series(1, 200) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body);
});
my $join = $node->safe_psql('postgres', q{SELECT a.id, round(bitbm25.score(a.ctid)::numeric, 4), round(bitbm25.score(b.ctid)::numeric, 4) FROM t a JOIN t b USING (id) WHERE a.body ==> 'x1' AND b.body ==> 'y2' ORDER BY a.id});
my $want = $node->safe_psql('postgres', q{SELECT a.id, a.s, b.s FROM
	(SELECT id, round(bitbm25.score(ctid)::numeric, 4) AS s FROM t WHERE body ==> 'x1') a JOIN
	(SELECT id, round(bitbm25.score(ctid)::numeric, 4) AS s FROM t WHERE body ==> 'y2') b USING (id) ORDER BY a.id});
isnt($join, '', 'the join has rows');
is($join, $want, 'the first statement of a connection scores both sides');
$node->stop;
done_testing();
