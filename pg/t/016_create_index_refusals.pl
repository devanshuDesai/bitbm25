# CREATE INDEX refusals come before Postgres stores anything (cleanup-1 items 1 and 5).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('create_index_refusals');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'w' || g FROM generate_series(1, 100) g;
});

# Item 1: opclass parameters past what Postgres stores safely in a catalog row (about 2 KB) are
# refused before DefineIndex writes them, on a new connection's first statement too (the one whose
# CREATE INDEX loads the library), and on every statement after it.
my $list = join(',', map { "w$_" } 1 .. 600);
my $long = "CREATE INDEX t_long ON t USING bitbm25 (body bitbm25_text_ops (stopword_list = '$list'))";
for my $round (1 .. 2) {
	my ($ret, $out, $err) = $node->psql('postgres', "$long; $long;", on_error_stop => 0);
	my @refused = ($err =~ /index options of one clause hold \d+ bytes, more than 1536/g);
	is(scalar(@refused), 2, "connection $round: both statements refused") or diag($err);
}
# a CREATE SCHEMA whose elements hold one, on a new connection too
my ($ret, $out, $err) = $node->psql('postgres', "CREATE SCHEMA s CREATE TABLE st (body text) CREATE INDEX st_long ON st USING bitbm25 (body bitbm25_text_ops (stopword_list = '$list'))");
like($err, qr/index options of one clause hold \d+ bytes, more than 1536/, 'a CREATE SCHEMA element refused');
is($node->safe_psql('postgres', q{SELECT count(*) FROM pg_class WHERE relname IN ('t_long', 'st_long')}), '0', 'and no index was made');

# Item 5: CREATE INDEX CONCURRENTLY refuses a mistake in a field's options, alone or over the WITH
# clause's, in its first phase, before an INVALID index exists.
for my $params (
	q{tokenizer = 'ngram', ngram_min = '3', ngram_max = '2')},
	q{tokenizer = 'whitespace', graphemes = 'retain')},
	q{tokenizer = 'regex', regex_pattern = '(')},
	q{tokenizer = 'standard', stemmer = 'en', case_folding = 'preserve')},
	q{tokenizer = 'ngram', ngram_min = '2', ngram_max = '3', long_tokens = 'truncate')},
	q{tokenizer = 'unicode', search_tokenizer = 'regex', search_regex_pattern = '[')},
	q{tokenizer = 'regex')},
	q{stemmer = 'en')) WITH (case_folding = 'preserve'})
{
	my ($ret, $out, $err) = $node->psql('postgres', "CREATE INDEX CONCURRENTLY t_cic ON t USING bitbm25 (body bitbm25_text_ops ($params)");
	like($err, qr/See bitbm25 error option-invalid/, "refused: $params");
	is($node->safe_psql('postgres', q{SELECT count(*) FROM pg_index WHERE NOT indisvalid}), '0', "and no INVALID index: $params");
	$node->safe_psql('postgres', 'DROP INDEX IF EXISTS t_cic');
}
# what the WITH clause completes is no mistake
$node->safe_psql('postgres', q{CREATE INDEX CONCURRENTLY t_ok ON t USING bitbm25 (body bitbm25_text_ops (tokenizer = 'regex')) WITH (tokenizer = 'regex', regex_pattern = '\w+')});
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'w7'}), '1', 'a field naming its tokenizer, completed by WITH, builds');
$node->stop;
done_testing();
