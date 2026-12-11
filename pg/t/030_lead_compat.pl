# TIN compatibility, end to end: the same 20,000 texts indexed in PlanetScale's Lead (the
# open-source, TIN-compatible extension; AGPL, run and never copied) and in pg_bitbm25, under
# TIN's default options, under tokenizer 'whitespace', and under position_gaps 'preserve' and
# 'collapse' (positions on everywhere). Every `same` query of t/lead_queries.txt returns the same
# rows from both; `refused` ones are refused as tinql-unsupported-construct; `differs` ones (a
# documented difference) answer here and Lead's rows are noted; `error` ones are
# rejected by both; `superset` ones Lead rejects and pg_bitbm25 answers as Lead answers their
# equivalent. Needs a Lead server: scripts/lead-fixtures.sh shows the image and how it starts;
# set LEAD_PORT (and LEAD_PASSWORD, default "fixtures") to it. LEAD_LAYOUT (default plain) runs it
# again over other layouts: `parallel` plans and builds with two workers wherever it may here (Lead
# as ever); `partitioned` holds every table, on both sides, in four range partitions by id, each
# partition its own index with its own statistics (TIN's rule).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;

plan skip_all => 'set LEAD_PORT to a running Lead server to compare with it' unless $ENV{LEAD_PORT};
local $ENV{PGPASSWORD} = $ENV{LEAD_PASSWORD} // 'fixtures';
my $layout = $ENV{LEAD_LAYOUT} // 'plain';
die "LEAD_LAYOUT is plain, parallel or partitioned, not $layout" unless $layout =~ /^(plain|parallel|partitioned)$/;
note("layout $layout");

# CREATE TABLE for the layout: under `partitioned`, four range partitions by id
sub create {
	my ($name, $cols) = @_;
	return "CREATE TABLE $name ($cols);" unless $layout eq 'partitioned';
	my @cuts = ('MINVALUE', 5000, 10000, 15000, 'MAXVALUE');
	return "CREATE TABLE $name ($cols) PARTITION BY RANGE (id);"
		. join('', map { " CREATE TABLE ${name}_p$_ PARTITION OF $name FOR VALUES FROM ($cuts[$_]) TO ($cuts[$_ + 1]);" } 0 .. 3);
}
my %create = map { $_ => create($_, 'id int, body text') } qw(docs docs_ws docs_pre docs_col);
$create{docs2} = create('docs2', 'id int, title text, body text');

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
# `parallel`: plans with two workers wherever the planner may (no setup or tuple cost, any table
# size, any number of matches), and builds with two (maintenance_work_mem: Postgres plans a build
# worker per 32 MB)
$node->append_conf('postgresql.conf', join("\n", 'max_parallel_workers_per_gather = 2', 'parallel_setup_cost = 0',
	'parallel_tuple_cost = 0', 'min_parallel_table_scan_size = 0', 'max_parallel_maintenance_workers = 2', 'maintenance_work_mem = 96MB',
	'bitbm25.max_parallel_workers = 2', 'bitbm25.parallel_min_matches = 0', 'bitbm25.build_summary_min_duration = 0'))
	if $layout eq 'parallel';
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
# one empty-text row (id 0) among the 20,000: AT LEAST 0 OF [..] never matches empty text
my $rest = 20000 - @lines - 1;
$node->safe_psql('postgres', qq{
	CREATE EXTENSION pg_bitbm25;
	$create{docs}
	\\copy docs FROM '$dir/fixture.csv' (FORMAT csv)
	INSERT INTO docs SELECT 1000 + n, t FROM bitbm25.test_corpus($rest, 41, 40) WITH ORDINALITY AS c(t, n);
	INSERT INTO docs VALUES (0, '');
	\\copy (SELECT id, body FROM docs ORDER BY id) TO '$dir/docs.csv' (FORMAT csv, FORCE_QUOTE *)
	$create{docs_ws} INSERT INTO docs_ws SELECT * FROM docs;
	$create{docs_pre} INSERT INTO docs_pre SELECT * FROM docs;
	$create{docs_col} INSERT INTO docs_col SELECT * FROM docs;
});
# the indexes, each build's summary NOTICE heard under `parallel`
my ($built, $notices) = (0, '');
for my $spec (
	"docs_idx ON docs USING bitbm25 (body) WITH (positions = true)",
	"docs_ws_idx ON docs_ws USING bitbm25 (body) WITH (tokenizer = 'whitespace', positions = true)",
	"docs_pre_idx ON docs_pre USING bitbm25 (body) WITH (positions = true, position_gaps = 'preserve')",
	"docs_col_idx ON docs_col USING bitbm25 (body) WITH (positions = true, position_gaps = 'collapse')")
{
	my ($index, $table) = ($spec, (split / /, $spec)[2]);
	my $before = $layout eq 'parallel' ? "ALTER TABLE $table SET (parallel_workers = 2);\n" : '';
	# under `parallel`, four segments: a row scan plans a worker fewer than the index's parts
	$index =~ s/\)$/, target_segment_count = 4)/ if $layout eq 'parallel';
	my ($ret, undef, $stderr) = $node->psql('postgres', "${before}CREATE INDEX $index");
	is($ret, 0, "CREATE INDEX $index ($stderr)");
	$notices .= $stderr;
	$built++ while $stderr =~ /bitbm25 build: \d+ rows, \d+ segments, \d+ bytes, 2 workers/g;
}
is($built, 4, "four builds by two workers ($notices)") if $layout eq 'parallel';
my ($out, $err) = lead(qq{
	CREATE EXTENSION IF NOT EXISTS tin;
	DROP TABLE IF EXISTS docs, docs_ws, docs_pre, docs_col;
	$create{docs}
	\\copy docs FROM '$dir/docs.csv' (FORMAT csv)
	$create{docs_ws} INSERT INTO docs_ws SELECT * FROM docs;
	$create{docs_pre} INSERT INTO docs_pre SELECT * FROM docs;
	$create{docs_col} INSERT INTO docs_col SELECT * FROM docs;
	CREATE INDEX docs_idx ON docs USING tin (body);
	CREATE INDEX docs_ws_idx ON docs_ws USING tin (body) WITH (tokenizer = 'whitespace');
	CREATE INDEX docs_pre_idx ON docs_pre USING tin (body) WITH (position_gaps = 'preserve');
	CREATE INDEX docs_col_idx ON docs_col USING tin (body) WITH (position_gaps = 'collapse');
	SELECT count(*) FROM docs;
});
is($out, '20000', "Lead holds the same 20,000 rows ($err)");
if ($layout eq 'partitioned') {
	is($node->safe_psql('postgres', "SELECT count(*) FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE c.relkind = 'i' AND c.relname LIKE 'docs%'"),
		16, 'four partitioned indexes, four partitions each');
}

open(my $qf, '<:encoding(UTF-8)', 't/lead_queries.txt') or die "queries: $!";
my %n = (same => 0, refused => 0, error => 0, superset => 0, differs => 0);
while (my $line = <$qf>) {
	chomp $line;
	next if $line =~ /^#/ || $line eq '';
	my ($expect, $q, @rest) = split /\t/, $line;
	my ($only) = map { /^only=(.*)$/ ? $1 : () } @rest;
	my ($equivalent) = grep { !/^only=/ } @rest; # a differs line's reason
	# a fuzzy term (not a phrase's slop) runs under TIN's transposition cost, Lead's only one
	my $set = $q =~ /[^"\s]~\d/ ? "SET bitbm25.fuzzy_transposition_cost = 2;\n" : '';
	for my $table ('docs', 'docs_ws', 'docs_pre', 'docs_col') {
		next if defined $only && !grep { $_ eq $table } split /,/, $only;
		# how many rows match, and a digest of which
		my $sql = "SELECT count(*) || ' rows ' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM $table WHERE body ==> :'q'";
		my ($ret, $ours, $our_err) = $node->psql('postgres', "$set$sql", extra_params => ['-v', "q=$q"]);
		if ($expect eq 'refused') {
			like($our_err, qr/tinql-unsupported-construct/, "$table: $q is refused as not supported yet");
		} elsif ($expect eq 'error') {
			my (undef, $their_err) = lead("SET enable_seqscan = off;\n$sql;", $q);
			ok($ret != 0 && $their_err ne '', "$table: both reject $q ($our_err | $their_err)");
		} elsif ($expect eq 'differs') {
			my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n$sql;", $q);
			is($ret, 0, "$table: $q answers ($our_err)");
			note("$table: $q differs from Lead ($equivalent): ours $ours, Lead's " . ($their_err eq '' ? $theirs : "error: $their_err"));
		} elsif ($expect eq 'superset') {
			my (undef, $their_err) = lead("SET enable_seqscan = off;\n$sql;", $q);
			isnt($their_err, '', "$table: Lead rejects $q");
			my ($theirs, $eq_err) = lead("SET enable_seqscan = off;\n$sql;", $equivalent);
			is($ret == 0 ? $ours : "error: $our_err", $eq_err eq '' ? $theirs : "error: $eq_err", "$table: $q as Lead's $equivalent");
		} else {
			my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n$sql;", $q);
			is($ret == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "$table: $q");
		}
		$n{$expect}++;
	}
}
cmp_ok($n{same}, '>=', 4 * 130, "$n{same} comparisons with Lead");
is($n{refused}, 0, "no line is refused since query shape");
cmp_ok($n{error}, '>=', 4 * 10, "$n{error} rejected by both");
cmp_ok($n{superset}, '>=', 4 * 4 + 3, "$n{superset} supersets");
cmp_ok($n{differs}, '>=', 4 * 3 + 3, "$n{differs} known differences");
if ($layout eq 'parallel') {
	# the comparisons' scans had workers: one of them, planned
	like($node->safe_psql('postgres', "EXPLAIN (COSTS OFF) SELECT id FROM docs WHERE body ==> 't1 OR t2'"), qr/Workers Planned: 2/, 'scans plan two workers');
}

# several predicates on one index: pg_bitbm25 has one (title, body) index, Lead one index on each
# column (title is each row's neighbour's body); AND, OR and NOT over pairs of the supported
# queries return the same rows from both
$node->safe_psql('postgres', qq{
	$create{docs2} INSERT INTO docs2 SELECT id, lag(body, 1, 'none') OVER (ORDER BY id), body FROM docs;
	\\copy (SELECT id, title, body FROM docs2 ORDER BY id) TO '$dir/docs2.csv' (FORMAT csv, FORCE_QUOTE *)
	@{[$layout eq 'parallel' ? 'ALTER TABLE docs2 SET (parallel_workers = 2);' : '']}
	CREATE INDEX docs2_idx ON docs2 USING bitbm25 (title, body) WITH (positions = true@{[$layout eq 'parallel' ? ', target_segment_count = 4' : '']});
});
($out, $err) = lead(qq{
	DROP TABLE IF EXISTS docs2;
	$create{docs2}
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
# the same lines that hold on the default tokenizer's table, docs2's
my @supported = map {
	chomp;
	my ($e, $q, @rest) = split /\t/;
	my ($only) = map { /^only=(.*)$/ ? $1 : () } @rest;
	($e // '') eq 'same' && (!defined $only || grep { $_ eq 'docs' } split /,/, $only) ? ($q) : ()
} grep { !/^#/ && $_ ne "\n" } <$qf>;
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
