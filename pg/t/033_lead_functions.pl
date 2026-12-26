# Piece 4's functions against PlanetScale's Lead (the open-source, TIN-compatible extension; AGPL,
# run and never copied): the same 20,000 texts as t/030_lead_compat.pl, at TIN's defaults, under
# tokenizer 'whitespace' and with stemmer 'en'; equal highlights for the `same` queries of
# t/lead_queries.txt, equal tokenize output for every option TIN's tin.tokenize takes, equal
# maybe_quote; score and max_score within relative 3e-4, score_inspect within 1e-4 (part B). Needs a
# Lead server (scripts/lead-fixtures.sh shows the image); set LEAD_PORT (and LEAD_PASSWORD, default
# "fixtures").
# Two things are compared elsewhere, without Lead (pg/src/functions_tests.rs):
# - $QUERY_PART and $QUERY_LABEL (highlight_parts_and_labels): Lead fills them with its internal
#   notation, SPAN(BEFORE(a, b)) for a BEFORE b, and we with the part as TINQL writes it. So
#   highlights are compared with the default tags alone.
# - our score without elision (score_is_the_bm25_formula): Lead's tin.full_score rounds what it
#   computes from, which moves one term's score by up to 6.8%, so ours is held to the formula.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use FindBin;
use lib $FindBin::RealBin;
use LeadServer;

plan skip_all => 'set LEAD_PORT to a running Lead server to compare with it' unless $ENV{LEAD_PORT};
my $lead = LeadServer->new;

# Runs SQL on Lead with psql variables set; returns (stdout, stderr).
sub lead {
	my ($sql, %v) = @_;
	return $lead->run($sql, %v);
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
my $n = 0;
for my $q (@queries) {
	my $set = $q =~ /[^"\s]~\d/ ? "SET bitbm25.fuzzy_transposition_cost = 2;\n" : '';
	for my $table ('docs', 'docs_ws', 'docs_en') {
		# each matching row's highlight, of the first 200 matches (named by id: the ==> that highlight
		# reads must be on the table, not on the output of a subquery with a LIMIT)
		my $sql = "SELECT coalesce(md5(string_agg(id || ':' || %s(body), E'\\n' ORDER BY id)), '') FROM $table WHERE body ==> :'q' AND id IN (SELECT id FROM $table WHERE body ==> :'q' ORDER BY id LIMIT 200)";
		my ($ret, $ours, $our_err) = $node->psql('postgres', $set . sprintf($sql, 'bitbm25.highlight'), extra_params => ['-v', "q=$q"]);
		my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n" . sprintf($sql, 'tin.highlight') . ';', q => $q);
		is($ret == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "highlight $table: $q");
		$n++;
	}
}
cmp_ok($n, '>=', 3 * 100, "$n highlight comparisons");

# (ordered by bytes from here on: Lead's image has a database of another locale)
# ---- lead_tokenize_equal ----
# (but for tokenizer => 'literal', which Lead 1.0.6 refuses)
my @opts = (
	'', "tokenizer => 'whitespace'", "case_folding => 'preserve'", "accent_folding => 'preserve'",
	"long_tokens => 'truncate'", "long_tokens => 'discard'", "max_token_bytes => 8", "graphemes => 'retain'",
	"position_gaps => 'collapse'", "stemmer => 'en'", "stemmer => 'fr'",
);
my $texts = join(",\n", map { my $t = $lines[$_ % @lines]; $t =~ s/'/''/g; "('$t')" } 0 .. 499);
$node->safe_psql('postgres', "CREATE TABLE tt (t text); INSERT INTO tt VALUES $texts;");
lead("DROP TABLE IF EXISTS tt; CREATE TABLE tt (t text); INSERT INTO tt VALUES $texts;");
for my $o (@opts) {
	my $args = $o eq '' ? '' : ", $o";
	my $ours = $node->safe_psql('postgres', "SELECT md5(string_agg((SELECT coalesce(string_agg(token, ' '), '') FROM bitbm25.tokenize(t$args)), E'\\n' ORDER BY t COLLATE \"C\")) FROM tt");
	my ($theirs, $their_err) = lead("SELECT md5(string_agg((SELECT coalesce(string_agg(x, ' '), '') FROM tin.tokenize(t$args) x), E'\\n' ORDER BY t COLLATE \"C\")) FROM tt;");
	is($ours, $their_err eq '' ? $theirs : "error: $their_err", "tokenize($o) over 500 texts");
}

# ---- lead_maybe_quote_equal (the empty word left out: ruling R33) ----
my @words = (qw(apple AND OR NOT and near NEAR THEN WITHIN BEFORE AFTER ENCLOSES MATCHES TO ALL OF IN FIRST LAST WORDS), '*', 'a*', '*a', 'a?b', 't~2', 'a~0:1', 'say "hi"', 'a b', 'x_y', '[x]', 'wi-fi', '47,000', 'a\\b', 'é', 'Ünïcödé', 'a^2', '(a)', 'a)', 'a:b', 'TO', '-a', '+a', '"', '_');
push @words, map { "w$_" . ('*', '', '~1', ' x', '"', '_')[$_ % 6] } 0 .. 200 - @words;
my $wv = join(",\n", map { (my $w = $_) =~ s/'/''/g; "('$w')" } @words);
my $ours = $node->safe_psql('postgres', "SELECT string_agg(bitbm25.maybe_quote(w), E'\\n' ORDER BY w COLLATE \"C\") FROM (VALUES $wv) v(w)");
my ($theirs) = lead("SELECT string_agg(tin.maybe_quote(w), E'\\n' ORDER BY w COLLATE \"C\") FROM (VALUES $wv) v(w);");
is($ours, $theirs, scalar(@words) . " words quoted alike");

# ---- lead_scores_equal (part B): the scoring functions within what Lead rounds ----
# the score_stop_words both sides apply under TIN's default elision (dense_ratio 0.1)
my $sc = q{CREATE TABLE docs_sc AS SELECT * FROM docs; CREATE INDEX docs_sc_idx ON docs_sc USING %s (body) WITH (score_stop_words = 'the,and,of'%s);};
$node->safe_psql('postgres', sprintf($sc, 'bitbm25', ', positions = true')); # (Lead's always has them)
lead('DROP TABLE IF EXISTS docs_sc; ' . sprintf($sc, 'tin', ''));

# Rows `key|v1|v2..` of both sides: the same keys in order, each value within relative $most.
sub close_rows {
	my ($ours, $theirs, $most, $name) = @_;
	my @o = split /\n/, $ours;
	my @t = split /\n/, $theirs;
	my @bad = grep {
		my ($ok, @ov) = split /\|/, $o[$_];
		my ($tk, @tv) = split /\|/, ($t[$_] // '');
		$ok ne ($tk // '') || @ov != @tv || grep { abs($ov[$_] - $tv[$_]) > $most * (abs($tv[$_]) || 1) } 0 .. $#ov;
	} 0 .. $#o;
	ok(@o == @t && !@bad, $name) or diag("ours: @o[0 .. ($#o < 2 ? $#o : 2)]\ntheirs: @t[0 .. ($#t < 2 ? $#t : 2)]");
}

my $m = 0;
for my $q (@queries[0 .. ($#queries < 59 ? $#queries : 59)]) {
	# the first 50 matching rows by id
	my $sql = "SELECT id, %s FROM docs_sc WHERE body ==> :'q' ORDER BY id LIMIT 50";
	{
		my ($ret, $ours, $our_err) = $node->psql('postgres', sprintf($sql, 'bitbm25.score(ctid, dense_ratio => 0.1), bitbm25.max_score(ctid)'), extra_params => ['-v', "q=$q"]);
		my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n" . sprintf($sql, 'tin.score(ctid), tin.max_score(ctid)') . ';', q => $q);
		if ($ret != 0 || $their_err ne '') {
			is($ret == 0 ? '' : "error: $our_err", $their_err eq '' ? '' : "error: $their_err", "score and max_score: $q");
		} else {
			close_rows($ours, $theirs, 3e-4, "score and max_score: $q");
		}
		$m++;
	}
	# score_inspect at TIN's default dense_ratio (ours defaults to NULL: spec call 4)
	my $ins = "SELECT term, weight FROM %s ORDER BY term COLLATE \"C\"";
	my ($ret, $ours, $our_err) = $node->psql('postgres', sprintf($ins, "bitbm25.score_inspect('docs_sc_idx', :'q', dense_ratio => 0.1)"), extra_params => ['-v', "q=$q"]);
	my ($theirs, $their_err) = lead(sprintf($ins, "tin.score_inspect('docs_sc_idx', :'q')") . ';', q => $q);
	if ($ret != 0 || $their_err ne '') {
		is($ret == 0 ? '' : "error: $our_err", $their_err eq '' ? '' : "error: $their_err", "score_inspect: $q");
	} else {
		close_rows($ours, $theirs, 1e-4, "score_inspect: $q");
	}
}
cmp_ok($m, '>=', 50, "$m score comparisons");

$node->stop;
done_testing();
