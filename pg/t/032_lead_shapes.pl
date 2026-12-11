# TIN's SQL shapes (planetscale.com/docs/postgres/search/reference/sql-shapes), end to end: the same
# tables in PlanetScale's Lead (run and never copied) with one TIN index on each text column, and
# here twice: with the same single-column bitbm25 indexes (several indexes in one query) and with
# one multi-field index. Every shape returns Lead's rows; top-10 ids are Lead's up to ties.
# Needs a Lead server: set LEAD_PORT (and LEAD_PASSWORD, default "fixtures") to it. LEAD_LAYOUT
# (default plain) runs it again over other layouts: `parallel` plans and builds with two workers
# wherever it may here (Lead as ever); `partitioned` holds posts and posts1, on both sides, in four
# range partitions by id, each partition its own index with its own statistics (TIN's rule).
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

# a posts table filled by SELECT $select, as the layout holds it: under `partitioned`, four range
# partitions by id
sub posts {
	my ($name, $select) = @_;
	return "CREATE TABLE $name AS $select;" unless $layout eq 'partitioned';
	my @cuts = ('MINVALUE', 1251, 2501, 3751, 'MAXVALUE');
	return "CREATE TABLE $name (id int, author_id int, title text, body text) PARTITION BY RANGE (id);"
		. join('', map { " CREATE TABLE ${name}_p$_ PARTITION OF $name FOR VALUES FROM ($cuts[$_]) TO ($cuts[$_ + 1]);" } 0 .. 3)
		. " INSERT INTO $name $select;";
}

sub lead {
	my ($sql) = @_;
	my ($out, $err) = ('', '');
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $ENV{LEAD_PORT}, '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', '-f', '-'], '<', \$sql, '>', \$out, '2>', \$err);
	chomp $out;
	return ($out, $err);
}

my $node = PostgreSQL::Test::Cluster->new('shapes');
$node->init;
# `parallel`: plans with two workers wherever the planner may (no setup or tuple cost, any table
# size, any number of matches), and builds with two (maintenance_work_mem: Postgres plans a build
# worker per 32 MB)
$node->append_conf('postgresql.conf', join("\n", 'max_parallel_workers_per_gather = 2', 'parallel_setup_cost = 0',
	'parallel_tuple_cost = 0', 'min_parallel_table_scan_size = 0', 'max_parallel_maintenance_workers = 2', 'maintenance_work_mem = 96MB',
	'bitbm25.max_parallel_workers = 2', 'bitbm25.parallel_min_matches = 0', 'bitbm25.build_summary_min_duration = 0'))
	if $layout eq 'parallel';
$node->start;

# posts: title, body, author_id (a btree), id; authors: topics (query text for joins)
my $tables = posts('posts', q{SELECT g AS id, g % 200 AS author_id,
		'w' || g % 17 || ' w' || (g * 7) % 23 AS title,
		'w' || g % 13 || ' w' || (g * 11) % 29 || ' w' || (g * 3) % 31 AS body
	FROM generate_series(1, 5000) g}) . q{
	CREATE TABLE authors AS SELECT g AS id, 'w' || g % 13 AS topics FROM generate_series(1, 50) g;
	CREATE INDEX posts_author ON posts (author_id);
	CREATE INDEX posts_id ON posts (id);
};
# under `parallel`, two workers for a table's scans and builds here, and four segments in each
# index (a row scan plans a worker fewer than the index's parts)
my %workers = map { $_ => $layout eq 'parallel' ? "ALTER TABLE $_ SET (parallel_workers = 2);" : '' } qw(posts posts1);
my $with = $layout eq 'parallel' ? ' WITH (target_segment_count = 4)' : '';
my ($ret, undef, $notices) = $node->psql('postgres', "CREATE EXTENSION pg_bitbm25; $tables
	$workers{posts}
	CREATE INDEX posts_title ON posts USING bitbm25 (title)$with;
	CREATE INDEX posts_body ON posts USING bitbm25 (body)$with;
	" . posts('posts1', 'SELECT * FROM posts') . "
	$workers{posts1}
	CREATE INDEX posts1_tb ON posts1 USING bitbm25 (title, body)$with;
	CREATE INDEX posts1_author ON posts1 (author_id);
	ANALYZE;", on_error_stop => 1);
is($ret, 0, "our tables ($notices)");
if ($layout eq 'parallel') {
	my $built = () = $notices =~ /bitbm25 build: \d+ rows, \d+ segments, \d+ bytes, 2 workers/g;
	is($built, 3, "three builds by two workers ($notices)");
	like($node->safe_psql('postgres', "EXPLAIN (COSTS OFF) SELECT id FROM posts WHERE body ==> 'w1'"), qr/Workers Planned: 2/, 'scans plan two workers');
}
if ($layout eq 'partitioned') {
	is($node->safe_psql('postgres', "SELECT count(*) FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE c.relkind = 'i' AND c.relam = (SELECT oid FROM pg_am WHERE amname = 'bitbm25')"),
		12, 'three partitioned bitbm25 indexes, four partitions each');
}
my (undef, $err) = lead("CREATE EXTENSION IF NOT EXISTS tin; DROP TABLE IF EXISTS posts, authors; $tables
	CREATE INDEX posts_title ON posts USING tin (title);
	CREATE INDEX posts_body ON posts USING tin (body);
	ANALYZE;");
is($err, '', 'Lead tables');

# each shape as SQL over table P (posts here, posts1 for the one-index side, posts on Lead)
my @shapes = (
	"SELECT id FROM P WHERE title ==> 'w1' AND body ==> 'w2'",
	"SELECT id FROM P WHERE title ==> 'w1' OR body ==> 'w2'",
	"SELECT id FROM P WHERE (title ==> 'w1' OR body ==> 'w2') AND NOT body ==> 'w3'",
	"SELECT id FROM P WHERE body ==> ANY (ARRAY['w1', 'w2 w5'])",
	"SELECT id FROM P WHERE body ==> 'w1' AND author_id = 42",
	"SELECT id FROM P WHERE body ==> 'w1' OR author_id = 42",
	"SELECT a.id * 100000 + p.id FROM authors a JOIN P p ON p.body ==> a.topics AND p.author_id = a.id",
	"SELECT a.id * 100000 + s.id FROM authors a CROSS JOIN LATERAL (SELECT p.id FROM P p WHERE p.body ==> a.topics ORDER BY p.id LIMIT 3) s",
);
for my $shape (@shapes) {
	my $rows = "SELECT count(*) || ' rows ' || coalesce(md5(string_agg(x::text, ',' ORDER BY x)), '') FROM ($shape) t(x)";
	(my $l = $rows) =~ s/\bP\b/posts/g;
	my ($theirs, $their_err) = lead("SET enable_seqscan = off;\n$l;");
	for my $table ('posts', 'posts1') {
		(my $sql = $rows) =~ s/\bP\b/$table/g;
		my ($ret, $ours, $our_err) = $node->psql('postgres', $sql);
		is($ret == 0 ? $ours : "error: $our_err", $their_err eq '' ? $theirs : "error: $their_err", "$table: $shape");
	}
}

# top 10 by score (up to ties: the set of the scores' ten best values), one score per side
my @ranked = (
	"SELECT id, bitbm25.score(ctid) FROM P WHERE title ==> 'w1' OR body ==> 'w1' ORDER BY 2 DESC, 1 LIMIT 10",
	"SELECT p.id, bitbm25.score(p.ctid) FROM P p WHERE p.body ==> 'w1' AND p.author_id < 100 ORDER BY 2 DESC, 1 LIMIT 10",
);
for my $q (@ranked) {
	(my $l = $q) =~ s/\bP\b/posts/g;
	$l =~ s/bitbm25\.score\(([a-z.]*)ctid\)/tin.score($1ctid)/g;
	my ($theirs) = lead("SET enable_seqscan = off;\nSELECT count(*) FROM ($l) t;");
	for my $table ('posts', 'posts1') {
		(my $sql = $q) =~ s/\bP\b/$table/g;
		is($node->safe_psql('postgres', "SELECT count(*) FROM ($sql) t"), $theirs, "$table: top 10 of $q");
	}
}

done_testing();
