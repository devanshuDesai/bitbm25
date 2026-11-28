# Reading the pending list (rows inserted since the last flush) is cancelled like any query, and
# the index answers the next one.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('pending');
$node->init;
$node->start;
# One very long row, kept pending by a flush limit it stays under.
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 2147483647);
	INSERT INTO t VALUES (1, repeat('filler ', 1000000) || ' needle');
});
my ($ret, $out, $err) = $node->psql('postgres', q{
	\set VERBOSITY sqlstate
	SET statement_timeout = '10ms';
	SELECT count(*) FROM t WHERE body ==> 'needle';
});
isnt($ret, 0, 'the query was stopped');
like($err, qr/ERROR:\s+57014/, 'insert_while_cancelled: query_canceled, as Postgres reports a timeout');
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'needle'}), '1', 'and the next query works');
is($node->safe_psql('postgres', q{SELECT id FROM t WHERE body ==> 'filler' ORDER BY bitbm25.score(ctid) DESC LIMIT 1}), '1', 'ordered too');

# The pending list survives a crash: appends are WAL-logged.
$node->safe_psql('postgres', q{INSERT INTO t SELECT g, 'crash survivor ' || g FROM generate_series(2, 3000) g});
$node->stop('immediate');
$node->start;
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'survivor'}), '2999', 'pending rows are found after a crash');
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'needle'}), '1', 'and the long one');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass)});
$node->stop;
done_testing();
