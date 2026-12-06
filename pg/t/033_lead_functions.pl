# Piece 4's functions against PlanetScale's Lead (the open-source, TIN-compatible extension; AGPL,
# run and never copied): the same 20,000 texts as t/030_lead_compat.pl, at TIN's defaults, under
# tokenizer 'whitespace' and with stemmer 'en'; equal highlights (default tags and both
# placeholders) for the `same` queries of t/lead_queries.txt, equal tokenize output for every
# option TIN's tin.tokenize takes, equal maybe_quote. Needs a Lead server (scripts/lead-fixtures.sh
# shows the image); set LEAD_PORT (and LEAD_PASSWORD, default "fixtures").
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;

plan skip_all => 'set LEAD_PORT to a running Lead server to compare with it' unless $ENV{LEAD_PORT};
local $ENV{PGPASSWORD} = $ENV{LEAD_PASSWORD} // 'fixtures';

# Runs SQL on Lead with psql variables set; returns (stdout, stderr).
sub lead {
	my ($sql, %v) = @_;
	my ($out, $err) = ('', '');
	my @vars = map { ('-v', "$_=$v{$_}") } sort keys %v;
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $ENV{LEAD_PORT}, '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', @vars, '-f', '-'], '<', \$sql, '>', \$out, '2>', \$err);
	chomp $out;
	return ($out, $err);
}

my $node = PostgreSQL::Test::Cluster->new('lead_functions');
$node->init;
$node->start;
my $dir = PostgreSQL::Test::Utils::tempdir();

open(my $in, '<:encoding(UTF-8)', '../fixtures/tin-analysis/corpus.txt') or die "corpus: $!";
chomp(my @lines = <$in>);
close($in);
open(my $csv, '>:encoding(UTF-8)', "$dir/fixture.csv") or die;
for my $i (0 .. $#lines) {
	(my $text = $lines[$i]) =~ s/"/""/g;
	print $csv ($i + 1) . ",\"$text\"\n";
}
close($csv);
my $rest = 20000 - @lines;
$node->safe_psql('postgres', qq{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE docs (id int, body text);
	\\copy docs FROM '$dir/fixture.csv' (FORMAT csv)
	INSERT INTO docs SELECT 1000 + n, t FROM bitbm25.test_corpus($rest, 41, 40) WITH ORDINALITY AS c(t, n);
	\\copy (SELECT id, body FROM docs ORDER BY id) TO '$dir/docs.csv' (FORMAT csv, FORCE_QUOTE *)
	CREATE TABLE docs_ws AS SELECT * FROM docs;
	CREATE TABLE docs_en AS SELECT * FROM docs;
	CREATE INDEX docs_idx ON docs USING bitbm25 (body) WITH (positions = true, position_gaps = 'preserve');
	CREATE INDEX docs_ws_idx ON docs_ws USING bitbm25 (body) WITH (tokenizer = 'whitespace', positions = true, position_gaps = 'preserve');
	CREATE INDEX docs_en_idx ON docs_en USING bitbm25 (body) WITH (stemmer = 'en', positions = true, position_gaps = 'preserve');
});
my ($out, $err) = lead(qq{
	CREATE EXTENSION IF NOT EXISTS tin;
	DROP TABLE IF EXISTS docs, docs_ws, docs_en;
	CREATE TABLE docs (id int, body text);
	\\copy docs FROM '$dir/docs.csv' (FORMAT csv)
	CREATE TABLE docs_ws AS SELECT * FROM docs;
	CREATE TABLE docs_en AS SELECT * FROM docs;
	CREATE INDEX docs_idx ON docs USING tin (body) WITH (position_gaps = 'preserve');
	CREATE INDEX docs_ws_idx ON docs_ws USING tin (body) WITH (tokenizer = 'whitespace', position_gaps = 'preserve');
	CREATE INDEX docs_en_idx ON docs_en USING tin (body) WITH (stemmer = 'en', position_gaps = 'preserve');
	SELECT count(*) FROM docs;
});
is($out, '20000', "Lead holds the same 20,000 rows ($err)");

# ---- lead_highlight_equal ----
my @queries;
open(my $qf, '<:encoding(UTF-8)', 't/lead_queries.txt') or die "queries: $!";
while (my $line = <$qf>) {
	chomp $line;
	next if $line =~ /^#/ || $line eq '';
	my ($expect, $q, @rest) = split /\t/, $line;
	push @queries, $q if $expect eq 'same' && !grep { /^only=/ } @rest;
}
close($qf);
# the plan's named cases, then the file's
unshift @queries, 'a BEFORE b', 'email*', '*tion', 't?1', 'apple~1', '"apple pie"', 'apple AND NOT pie', 'running';
@queries = @queries[0 .. ($#queries < 199 ? $#queries : 199)];
my $tags = q{'<b class="$QUERY_LABEL" title="$QUERY_PART">', '</b>'};
my $n = 0;
for my $q (@queries) {
	my $set = $q =~ /[^"\s]~\d/ ? "SET bitbm25.fuzzy_transposition_cost = 2;\n" : '';
	for my $table ('docs', 'docs_ws', 'docs_en') {
		for my $t ('', ", $tags") {
			# each matching row's highlight, of the first 200 matches
			my $sql = "SELECT coalesce(md5(string_agg(id || ':' || %s(body$t), E'\\n' ORDER BY id)), '') FROM (SELECT * FROM $table WHERE body ==> :'q' ORDER BY id LIMIT 200) m WHERE body ==> :'q'";
			my ($ret, $ours, $our_err) = $node->psql('postgres', $set . sprintf($sql, 'bitbm25.highlight'), extra_params => ['-v', "q=$q"]);
			my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n" . sprintf($sql, 'tin.highlight') . ';', q => $q);
			is($ret == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "highlight $table$t: $q");
			$n++;
		}
	}
}
cmp_ok($n, '>=', 6 * 100, "$n highlight comparisons");

# ---- lead_tokenize_equal ----
my @opts = (
	'', "tokenizer => 'whitespace'", "tokenizer => 'literal'", "case_folding => 'preserve'", "accent_folding => 'preserve'",
	"long_tokens => 'truncate'", "long_tokens => 'discard'", "max_token_bytes => 8", "graphemes => 'retain'",
	"position_gaps => 'collapse'", "stemmer => 'en'", "stemmer => 'fr'",
);
my $texts = join(",\n", map { my $t = $lines[$_ % @lines]; $t =~ s/'/''/g; "('$t')" } 0 .. 499);
$node->safe_psql('postgres', "CREATE TABLE tt (t text); INSERT INTO tt VALUES $texts;");
lead("DROP TABLE IF EXISTS tt; CREATE TABLE tt (t text); INSERT INTO tt VALUES $texts;");
for my $o (@opts) {
	my $args = $o eq '' ? '' : ", $o";
	my $ours = $node->safe_psql('postgres', "SELECT md5(string_agg((SELECT coalesce(string_agg(token, ' '), '') FROM bitbm25.tokenize(t$args)), E'\\n' ORDER BY t)) FROM tt");
	my ($theirs, $their_err) = lead("SELECT md5(string_agg((SELECT coalesce(string_agg(x, ' '), '') FROM tin.tokenize(t$args) x), E'\\n' ORDER BY t)) FROM tt;");
	is($ours, $their_err eq '' ? $theirs : "error: $their_err", "tokenize($o) over 500 texts");
}

# ---- lead_maybe_quote_equal (the empty word left out: ruling R33) ----
my @words = (qw(apple AND OR NOT and near NEAR THEN WITHIN BEFORE AFTER ENCLOSES MATCHES TO ALL OF IN FIRST LAST WORDS), '*', 'a*', '*a', 'a?b', 't~2', 'a~0:1', 'say "hi"', 'a b', 'x_y', '[x]', 'wi-fi', '47,000', 'a\\b', 'é', 'Ünïcödé', 'a^2', '(a)', 'a)', 'a:b', 'TO', '-a', '+a', '"', '_');
push @words, map { "w$_" . ('*', '', '~1', ' x', '"', '_')[$_ % 6] } 0 .. 200 - @words;
my $wv = join(",\n", map { (my $w = $_) =~ s/'/''/g; "('$w')" } @words);
my $ours = $node->safe_psql('postgres', "SELECT string_agg(bitbm25.maybe_quote(w), E'\\n' ORDER BY w) FROM (VALUES $wv) v(w)");
my ($theirs) = lead("SELECT string_agg(tin.maybe_quote(w), E'\\n' ORDER BY w) FROM (VALUES $wv) v(w);");
is($ours, $theirs, scalar(@words) . " words quoted alike");

$node->stop;
done_testing();
