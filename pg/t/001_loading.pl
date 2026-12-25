# The extension loads in time for the planning of the query that first touches a bitbm25 index, in
# a fresh backend (spec "Loading"), and ==> outside a bitbm25 scan errors at execution.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('loading');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t VALUES (1, 'apple pie'), (2, 'grape');
	CREATE INDEX t_body_idx ON t USING bitbm25 (body);
});

# Each safe_psql is a new connection, so each query is planned by a backend that has not loaded
# the library yet. The count is that backend's, read in the same session after EXPLAIN.
for my $q (
	q{SELECT * FROM t WHERE body ==> 'a'},
	q{SELECT id FROM t WHERE body ==> 'a' ORDER BY bitbm25.score(ctid) DESC LIMIT 10},
	q{SELECT count(*) FROM t WHERE body ==> 'a'})
{
	my $out = $node->safe_psql('postgres', "EXPLAIN $q; SELECT bitbm25.test_planned();");
	my @lines = split /\n/, $out;
	cmp_ok($lines[-1], '>=', 1, "hook fires in the same planning: $q");
}

my ($ret, $stdout, $stderr) = $node->psql('postgres', q{SELECT 'a' ==> 'a'});
isnt($ret, 0, 'a bare ==> fails');
like($stderr, qr/==> has no bitbm25 index to read its left side with/, 'with the message for no index');

$node->stop;
done_testing();
