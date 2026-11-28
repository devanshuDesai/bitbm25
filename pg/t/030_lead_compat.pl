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
$node->stop;
done_testing();
