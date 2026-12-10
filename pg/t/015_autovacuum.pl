# Autovacuum cleans bitbm25 indexes too: its worker flushes the pending list and merges, writing
# chains that extend the index (in an assert-enabled build, I/O statistics refuse a bulk-write
# buffer strategy in an autovacuum worker, so chain writes there use none).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('autovacuum');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum_naptime = 1\n");
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE a (id int, title text, body text, n int)
		WITH (autovacuum_vacuum_threshold = 10, autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_insert_threshold = 10, autovacuum_vacuum_insert_scale_factor = 0);
	INSERT INTO a SELECT g, 't' || (g % 9), 'w' || (g % 50) || ' x' || (g % 7), g FROM generate_series(1, 5000) g;
	CREATE INDEX a_idx ON a USING bitbm25 (title, body, n) WITH (tokenizer = 'whitespace');
	INSERT INTO a SELECT g, 't1', 'late w1', g FROM generate_series(5001, 9000) g;
	DELETE FROM a WHERE id % 5 = 0;
});
ok($node->poll_query_until('postgres', q{SELECT autovacuum_count > 0 FROM pg_stat_user_tables WHERE relname = 'a'}), 'autovacuum ran on the table');
# the setup's statements commit one by one, so its first run may come before the late rows; only
# autovacuum flushes them (nothing else writes or vacuums), so wait for that
ok($node->poll_query_until('postgres', q{SELECT bitbm25.test_pending_rows('a_idx'::regclass) = 0}), 'its worker flushed the pending list');
is($node->safe_psql('postgres', q{SELECT count(*) FROM a WHERE body ==> 'w1'}), $node->safe_psql('postgres', q{SELECT count(*) FROM a WHERE body LIKE 'w1 %' OR body LIKE '% w1'}), 'and the index answers exactly');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('a_idx'::regclass)});
$node->stop;
done_testing();
