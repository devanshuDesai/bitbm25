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

# A report with extra fields that an older context callback interrupts with its own ERROR (task 2
# review, Important 1): the nested error reaches the client and the backend lives on, as Postgres
# reports an error raised inside errfinish. Needs the test functions (an injection points build).
SKIP: {
	skip 'needs an install built with the test functions', 4
	  if $node->safe_psql('postgres', q{SELECT to_regproc('bitbm25.test_diag_nested_error') IS NULL}) eq 't';
	my $started = $node->safe_psql('postgres', q{SELECT pg_postmaster_start_time()});
	my $log = -s $node->logfile;
	($ret, $stdout, $stderr) = $node->psql('postgres', q{SELECT bitbm25.test_diag_nested_error('t_idx'::regclass)});
	like($stderr, qr/ERROR:\s+an older context callback failed/, 'the nested error reaches the client');
	is($node->safe_psql('postgres', 'SELECT 1'), '1', 'the server answers after it');
	is($node->safe_psql('postgres', q{SELECT pg_postmaster_start_time()}), $started, 'postmaster start time unchanged');
	ok(!$node->log_contains(qr/terminated by signal|server process .* was terminated/, $log), 'no backend crashed');
}

$node->stop;
done_testing();
