# Errors as psql shows them at default verbosity (plan Task 1, spec "Diagnostics"): the caret on
# the query literal, the CONTEXT line quoting the TINQL text up to the error, and the error id at
# the end of the HINT.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('diag');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t VALUES (1, 'apple pie');
	CREATE INDEX t_idx ON t USING bitbm25 (body);
});

my $sql = q{SELECT * FROM t WHERE body ==> 'apple AND )'};
my ($ret, $stdout, $stderr) = $node->psql('postgres', $sql);
isnt($ret, 0, 'syntax error raised');
like($stderr, qr/LINE 1: \Q$sql\E/, 'psql shows the statement');
# the caret sits under the literal's opening quote
my $col = index($sql, q{'apple});
like($stderr, qr/\n\s{@{[8 + $col]}}\^/, 'caret on the query literal');
like($stderr, qr/CONTEXT:\s+bitbm25 query text, character \d+: apple AND \)/, 'CONTEXT quotes the text up to the error');
like($stderr, qr/HINT:.*See bitbm25 error \S+\./, 'HINT ends with the error id');

$node->stop;
done_testing();
