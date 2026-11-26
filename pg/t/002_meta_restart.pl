# A metapage change (Generic WAL) survives a clean restart and a crash (spec "WAL").
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('meta');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body);
});
my $gen = sub { $node->safe_psql('postgres', q{SELECT bitbm25.test_generation('t_idx'::regclass)}) };
my $g0 = $gen->();
$node->safe_psql('postgres', q{SELECT bitbm25.test_bump_generation('t_idx'::regclass)});
$node->restart;
is($gen->(), $g0 + 1, 'kept through a restart');
# As a real writer's change is: in a transaction with an id, whose commit flushes the WAL up to it.
# (A transaction without one doesn't flush at commit; its changes are ordered, not durable.)
$node->safe_psql('postgres', q{BEGIN; SELECT pg_current_xact_id(); SELECT bitbm25.test_bump_generation('t_idx'::regclass); COMMIT;});
$node->stop('immediate');
$node->start;
is($gen->(), $g0 + 2, 'kept through a crash');
$node->stop;
done_testing();
