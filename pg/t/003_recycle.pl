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
$free->();
is($node->safe_psql('postgres', q{SELECT bitbm25.test_is_free('t_idx'::regclass, } . $retired . q{)}), 'f',
	'its pages stay retired while an older snapshot is open');
$reader->query_safe('COMMIT');
$reader->quit;
# (the horizon is the next transaction id when the chain was retired: one must pass, as for a
# deleted nbtree page)
$node->safe_psql('postgres', q{SELECT pg_current_xact_id()});
$free->();
is($node->safe_psql('postgres', q{SELECT bitbm25.test_is_free('t_idx'::regclass, } . $retired . q{)}), 't',
	'and are freed by the next recycle after it closes');

# The schema descriptor's chain is retired the same way when a new one is published.
my $reader2 = $node->background_psql('postgres');
$reader2->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
$reader2->query_safe('SELECT 1');
my $old = $node->safe_psql('postgres', q{SELECT bitbm25.test_schema_first('t_idx'::regclass)});
$node->safe_psql('postgres', q{SELECT bitbm25.test_republish('t_idx'::regclass)});
$free->();
is($node->safe_psql('postgres', qq{SELECT bitbm25.test_is_free('t_idx'::regclass, $old)}), 'f',
	'an old schema chain stays retired while an older snapshot is open');
$reader2->query_safe('COMMIT');
$reader2->quit;
$node->safe_psql('postgres', q{SELECT pg_current_xact_id()});
$free->();
is($node->safe_psql('postgres', qq{SELECT bitbm25.test_is_free('t_idx'::regclass, $old)}), 't',
	'and is freed after it closes');
isnt($node->safe_psql('postgres', q{SELECT bitbm25.test_schema_first('t_idx'::regclass)}), $old, 'the live chain is another');
$node->stop;
done_testing();
