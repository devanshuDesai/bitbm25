# TIN's analysis options, end to end: Lead (PlanetScale's open-source, TIN-compatible extension;
# AGPL, run and never copied) and pg_bitbm25 index the same texts under every combination of
# long_tokens (truncate, discard), graphemes (retain, discard), max_token_bytes (4, 7) and
# position_gaps (collapse, preserve), and every query of t/lead_analysis_queries.txt returns the
# same rows from both (or, marked refused, is refused here as "not supported yet"). Needs a Lead
# server (LEAD_PORT, LEAD_PASSWORD as for t/030_lead_compat.pl).
#
# First, without Lead: a bad opclass parameter fails CREATE INDEX CONCURRENTLY in its first phase,
# so no INVALID index is left (pgrx's own tests run inside a transaction, where CIC can't).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;

my $node = PostgreSQL::Test::Cluster->new('analysis');
$node->init;
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION pg_bitbm25; CREATE TABLE c (body text); INSERT INTO c VALUES (\'x\')');
my ($ret, $out, $err) = $node->psql('postgres', "CREATE INDEX CONCURRENTLY c_idx ON c USING bitbm25 (body bitbm25_text_ops (trim = 'maybe'))");
isnt($ret, 0, 'CREATE INDEX CONCURRENTLY with a bad parameter fails');
like($err, qr/invalid value for index option "trim": "maybe"/, 'and says which parameter');
is($node->safe_psql('postgres', 'SELECT count(*) FROM pg_index WHERE NOT indisvalid'), '0', 'no INVALID index is left behind');

unless ($ENV{LEAD_PORT}) {
	note('set LEAD_PORT to a running Lead server to compare with it');
	$node->stop;
	done_testing();
	exit;
}
local $ENV{PGPASSWORD} = $ENV{LEAD_PASSWORD} // 'fixtures';

# Runs SQL on Lead with the psql variable q set; returns (stdout, stderr).
sub lead {
	my ($sql, $q) = @_;
	my ($o, $e) = ('', '');
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $ENV{LEAD_PORT}, '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', '-v', 'q=' . ($q // ''), '-f', '-'], '<', \$sql, '>', \$o, '2>', \$e);
	chomp $o;
	return ($o, $e);
}

my $dir = PostgreSQL::Test::Utils::tempdir();
# the engine's analysis fixtures, each line a row, then oracle::corpus rows: 5,000 in all
open(my $in, '<:encoding(UTF-8)', '../fixtures/tin-analysis/corpus.txt') or die "corpus: $!";
chomp(my @lines = <$in>);
close($in);
open(my $csv, '>:encoding(UTF-8)', "$dir/fixture.csv") or die;
for my $i (0 .. $#lines) {
	(my $text = $lines[$i]) =~ s/"/""/g;
	print $csv ($i + 1) . ",\"$text\"\n";
}
close($csv);
my $rest = 5000 - @lines;
$node->safe_psql('postgres', qq{
	CREATE TABLE docs (id int, body text);
	\\copy docs FROM '$dir/fixture.csv' (FORMAT csv)
	INSERT INTO docs SELECT 1000 + n, t FROM bitbm25.test_corpus($rest, 41, 40) WITH ORDINALITY AS c(t, n);
	\\copy (SELECT id, body FROM docs ORDER BY id) TO '$dir/docs.csv' (FORMAT csv, FORCE_QUOTE *)
});
my ($cnt, $lerr) = lead(qq{
	CREATE EXTENSION IF NOT EXISTS tin;
	DROP TABLE IF EXISTS docs;
	CREATE TABLE docs (id int, body text);
	\\copy docs FROM '$dir/docs.csv' (FORMAT csv)
	SELECT count(*) FROM docs;
});
is($cnt, '5000', "Lead holds the same 5,000 rows ($lerr)");

# the 16 option sets, each a table copy indexed the same way on both servers
my @sets;
for my $long ('truncate', 'discard') {
	for my $graphemes ('retain', 'discard') {
		for my $max (4, 7) {
			for my $gaps ('collapse', 'preserve') {
				push @sets, ["a_${long}_${graphemes}_${max}_${gaps}", "long_tokens = '$long', graphemes = '$graphemes', max_token_bytes = $max, position_gaps = '$gaps'"];
			}
		}
	}
}
for my $s (@sets) {
	my ($t, $with) = @$s;
	$node->safe_psql('postgres', "CREATE TABLE $t AS SELECT * FROM docs; CREATE INDEX ON $t USING bitbm25 (body) WITH ($with, positions = true)");
	my (undef, $e) = lead("DROP TABLE IF EXISTS $t; CREATE TABLE $t AS SELECT * FROM docs; CREATE INDEX ON $t USING tin (body) WITH ($with);");
	is($e, '', "Lead indexes $t");
}

open(my $qf, '<:encoding(UTF-8)', 't/lead_analysis_queries.txt') or die "queries: $!";
my ($same, $refused) = (0, 0);
while (my $line = <$qf>) {
	chomp $line;
	next if $line =~ /^#/ || $line eq '';
	my ($expect, $q) = split /\t/, $line, 2;
	for my $s (@sets) {
		my $t = $s->[0];
		# how many rows match, and a digest of which
		my $sql = "SELECT count(*) || ' rows ' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM $t WHERE body ==> :'q'";
		my ($r, $ours, $our_err) = $node->psql('postgres', $sql, extra_params => ['-v', "q=$q"]);
		if ($expect eq 'refused') {
			like($our_err, qr/not supported yet/, "$t: $q is refused as not supported yet");
			$refused++;
			next;
		}
		my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n$sql;", $q);
		is($r == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "$t: $q");
		$same++;
	}
}
cmp_ok($same, '>=', 300, "$same comparisons with Lead");
cmp_ok($refused, '>=', 50, "$refused refusals");
$node->stop;
done_testing();
