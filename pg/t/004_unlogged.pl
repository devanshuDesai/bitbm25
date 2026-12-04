# An unlogged table's bitbm25 index is empty and valid after a crash (spec "WAL": init fork).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('unlogged');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE UNLOGGED TABLE t (body text);
	INSERT INTO t SELECT 'apple ' || g FROM generate_series(1, 100) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body);
	CREATE UNLOGGED TABLE m (title text, body text, price int4);
	INSERT INTO m SELECT 'apple ' || g, 'pie', g FROM generate_series(1, 100) g;
	CREATE INDEX m_idx ON m USING bitbm25 (title, body, price);
});
$node->stop('immediate');
$node->start;
is($node->safe_psql('postgres', q{SELECT count(*) FROM t}), '0', 'the unlogged table is empty after a crash');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass)});
pass('its index is valid');
$node->safe_psql('postgres', q{INSERT INTO t VALUES ('pear tart')});
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'pear'}), '1', 'and takes and finds new rows');
# unlogged_after_crash: a multi-column index too
$node->safe_psql('postgres', q{SELECT bitbm25.verify('m_idx'::regclass)});
$node->safe_psql('postgres', q{INSERT INTO m VALUES ('pear', 'tart', 7)});
is($node->safe_psql('postgres', q{SELECT title FROM m WHERE body ==> 'tart' AND price = 7}), 'pear', 'a multi-column index takes and finds new rows');
$node->stop;
done_testing();
