# A long search is cancelled by statement_timeout like any query (spec "Execution": the engine's
# interrupt closure reads Postgres's pending-interrupt flag; the cancel is raised as Postgres's).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use Time::HiRes;

my $node = PostgreSQL::Test::Cluster->new('cancel');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'a b c d e f g ' || g FROM generate_series(1, 300000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
my ($ret, $out, $err) = $node->psql('postgres', q{
	SET statement_timeout = '5ms';
	SELECT count(*) FROM (SELECT id FROM t WHERE body ==> 'a OR b OR c OR d OR e OR f' OFFSET 0) x;
});
isnt($ret, 0, 'the query was stopped');
# (that first search also builds the index's cache file: a build cut short leaves no temporary file)
my @left = glob($node->data_dir . '/bitbm25_cache/*/*/*/*.tmp.*');
is(scalar(@left), 0, "a cancelled cache build removes its temporary file (@left)");
like($err, qr/canceling statement due to statement timeout/, 'by the timeout, as Postgres reports it');
is($node->safe_psql('postgres', q{SELECT count(*) FROM (SELECT id FROM t WHERE body ==> 'g' OFFSET 0) x}), '300000',
	'and the next query works');

# CREATE INDEX cancelled part way: its files in pgsql_tmp go with it (t/062 cancels at each stage)
($ret, $out, $err) = $node->psql('postgres', q{
	SET maintenance_work_mem = '1MB';
	SET statement_timeout = '300ms';
	CREATE INDEX t_again ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
like($err, qr/canceling statement due to statement timeout/, 'CREATE INDEX was cancelled');
my @scratch = glob($node->data_dir . '/base/pgsql_tmp/*');
is(scalar(@scratch), 0, "and left no temporary file (@scratch)");

# bitbm25.expand_synonyms asks for interrupts as it goes (cleanup-1 item 6): a huge expansion,
# every left-side length from 1 to 256 tried at each of 60,000 words, stops at the timeout
my $start = time;
($ret, $out, $err) = $node->psql('postgres', q{
	SET statement_timeout = '500ms';
	SELECT length(bitbm25.expand_synonyms('t_idx', NULL, repeat('w ', 60000), ARRAY(SELECT repeat('y ', g) || '=> z' FROM generate_series(1, 256) g)));
});
like($err, qr/canceling statement due to statement timeout/, 'expand_synonyms was cancelled');
cmp_ok(time - $start, '<', 5, 'at the timeout, not when the expansion was done');

# highlight_ansi on 8,000 touching distinct marks (I2, fixes-fr1): merged in one pass, it ends or
# is cancelled near its 50 ms timeout, not after the N-squared merge (747 ms before); its outcome
# is the whole result or the timeout's cancel, never another error (fixes-fr2 finding 4)
my $ansi = q{SELECT length(bitbm25.highlight_ansi((SELECT string_agg((10000 + g)::text, '') FROM generate_series(1, 8000) g), 80, query => 'MATCHES .*', tokenizer => 'regex', regex_pattern => '[0-9]{5}'))};
my $whole = $node->safe_psql('postgres', $ansi);
my $session = $node->background_psql('postgres', on_error_stop => 0);
$session->query_safe(q{SET statement_timeout = '50ms'});
my $t0 = Time::HiRes::time();
my $got = $session->query($ansi);
my $took = (Time::HiRes::time() - $t0) * 1000;
my $stderr = $session->{stderr} // '';
ok($got eq $whole || $stderr =~ /canceling statement due to statement timeout/, "highlight_ansi on touching marks gives its whole result ($whole) or the timeout's cancel (got '$got', stderr '$stderr')");
cmp_ok($took, '<', 200, sprintf('highlight_ansi on touching marks ends within 200 ms of a 50 ms timeout (%.0f ms)', $took));
$session->quit;
$node->stop;
done_testing();
