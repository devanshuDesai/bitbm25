# TIN compatibility, end to end: the same 20,000 texts indexed in PlanetScale's Lead (the
# open-source, TIN-compatible extension; AGPL, run and never copied) and in pg_bitbm25, under
# TIN's default options and under tokenizer 'whitespace'. Every query of t/lead_queries.txt that
# pg_bitbm25 supports returns the same rows from both; every one it doesn't is refused as "not
# supported yet". Needs a Lead server: scripts/lead-fixtures.sh shows the image and how it starts;
# set LEAD_PORT (and LEAD_PASSWORD, default "fixtures") to it.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;

plan skip_all => 'set LEAD_PORT to a running Lead server to compare with it' unless $ENV{LEAD_PORT};
local $ENV{PGPASSWORD} = $ENV{LEAD_PASSWORD} // 'fixtures';

# Runs SQL on Lead with the psql variable q set; returns (stdout, stderr).
sub lead {
	my ($sql, $q) = @_;
	my ($out, $err) = ('', '');
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $ENV{LEAD_PORT}, '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', '-v', 'q=' . ($q // ''), '-f', '-'], '<', \$sql, '>', \$out, '2>', \$err);
	chomp $out;
	return ($out, $err);
}

my $node = PostgreSQL::Test::Cluster->new('lead');
$node->init;
$node->start;
my $dir = PostgreSQL::Test::Utils::tempdir();

# the engine's analysis fixtures, each line a row, then oracle::corpus rows: 20,000 in all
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
	CREATE INDEX docs_idx ON docs USING bitbm25 (body);
	CREATE INDEX docs_ws_idx ON docs_ws USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
my ($out, $err) = lead(qq{
	CREATE EXTENSION IF NOT EXISTS tin;
	DROP TABLE IF EXISTS docs, docs_ws;
	CREATE TABLE docs (id int, body text);
	\\copy docs FROM '$dir/docs.csv' (FORMAT csv)
	CREATE TABLE docs_ws AS SELECT * FROM docs;
	CREATE INDEX docs_idx ON docs USING tin (body);
	CREATE INDEX docs_ws_idx ON docs_ws USING tin (body) WITH (tokenizer = 'whitespace');
	SELECT count(*) FROM docs;
});
is($out, '20000', "Lead holds the same 20,000 rows ($err)");

open(my $qf, '<:encoding(UTF-8)', 't/lead_queries.txt') or die "queries: $!";
my ($same, $refused) = (0, 0);
while (my $line = <$qf>) {
	chomp $line;
	next if $line =~ /^#/ || $line eq '';
	my ($expect, $q) = split /\t/, $line, 2;
	for my $table ('docs', 'docs_ws') {
		# how many rows match, and a digest of which
		my $sql = "SELECT count(*) || ' rows ' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM $table WHERE body ==> :'q'";
		my ($ret, $ours, $our_err) = $node->psql('postgres', $sql, extra_params => ['-v', "q=$q"]);
		if ($expect eq 'refused' || ($expect eq 'split' && $ret != 0)) {
			like($our_err, qr/not supported yet/, "$table: $q is refused as not supported yet");
			$refused++;
			next;
		}
		my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n$sql;", $q);
		is($ret == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "$table: $q");
		$same++;
	}
}
cmp_ok($same, '>=', 60, "$same comparisons with Lead");
cmp_ok($refused, '>=', 10, "$refused refusals");

# several predicates on one index: pg_bitbm25 has one (title, body) index, Lead one index on each
# column (title is each row's neighbour's body); AND, OR and NOT over pairs of the supported
# queries return the same rows from both
$node->safe_psql('postgres', qq{
	CREATE TABLE docs2 AS SELECT id, lag(body, 1, 'none') OVER (ORDER BY id) AS title, body FROM docs;
	\\copy (SELECT id, title, body FROM docs2 ORDER BY id) TO '$dir/docs2.csv' (FORMAT csv, FORCE_QUOTE *)
	CREATE INDEX docs2_idx ON docs2 USING bitbm25 (title, body);
});
($out, $err) = lead(qq{
	DROP TABLE IF EXISTS docs2;
	CREATE TABLE docs2 (id int, title text, body text);
	\\copy docs2 FROM '$dir/docs2.csv' (FORMAT csv)
	CREATE INDEX docs2_title ON docs2 USING tin (title);
	CREATE INDEX docs2_body ON docs2 USING tin (body);
	SELECT count(*) FROM docs2;
});
is($out, '20000', "Lead holds docs2 ($err)");
# Runs SQL on Lead with psql variables q1 and q2 set; returns (stdout, stderr).
sub lead2 {
	my ($sql, $q1, $q2) = @_;
	my ($o, $e) = ('', '');
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $ENV{LEAD_PORT}, '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', '-v', "q1=$q1", '-v', "q2=$q2", '-f', '-'], '<', \$sql, '>', \$o, '2>', \$e);
	chomp $o;
	return ($o, $e);
}
open($qf, '<:encoding(UTF-8)', 't/lead_queries.txt') or die "queries: $!";
my @supported = map { chomp; my ($e, $q) = split /\t/, $_, 2; ($e // '') eq 'same' ? ($q) : () } grep { !/^#/ && $_ ne "\n" } <$qf>;
my $pairs = 0;
for my $i (0 .. $#supported - 1) {
	my ($q1, $q2) = @supported[$i, $i + 1];
	for my $where ("title ==> :'q1' AND body ==> :'q2'", "title ==> :'q1' OR body ==> :'q2'", "NOT (body ==> :'q2')") {
		my $sql = "SELECT count(*) || ' rows ' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM docs2 WHERE $where";
		my ($ret, $ours, $our_err) = $node->psql('postgres', $sql, extra_params => ['-v', "q1=$q1", '-v', "q2=$q2"]);
		my ($theirs, $their_err) = lead2("SET enable_seqscan = off;\n$sql;", $q1, $q2);
		is($ret == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "docs2: $where with $q1 / $q2");
		$pairs++;
	}
}
cmp_ok($pairs, '>=', 60, "$pairs several-predicate comparisons with Lead");
$node->stop;
done_testing();
