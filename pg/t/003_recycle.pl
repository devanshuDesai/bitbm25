# A retired chain's pages are freed only once no snapshot that could still read it is open
# (spec "Page reuse, without the free space map").
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('recycle');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body);
});
my $reader = $node->background_psql('postgres');
$reader->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
$reader->query_safe('SELECT 1'); # takes the snapshot
my $retired = $node->safe_psql('postgres', q{SELECT bitbm25.test_retire_chain('t_idx'::regclass)});
cmp_ok($retired, '>', 0, 'a chain was retired');
my $free = sub { $node->safe_psql('postgres', q{SELECT bitbm25.test_recycle('t_idx'::regclass)}) };
my $before = $free->();
ok(!$node->safe_psql('postgres', q{SELECT bitbm25.test_is_free('t_idx'::regclass, } . $retired . q{)}) eq 't',
	'its pages stay retired while an older snapshot is open');
$reader->query_safe('COMMIT');
$reader->quit;
$free->();
is($node->safe_psql('postgres', q{SELECT bitbm25.test_is_free('t_idx'::regclass, } . $retired . q{)}), 't',
	'and are freed by the next recycle after it closes');
$node->stop;
done_testing();
