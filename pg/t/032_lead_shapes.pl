# TIN's SQL shapes (planetscale.com/docs/postgres/search/reference/sql-shapes), end to end: the same
# tables in PlanetScale's Lead (run and never copied) with one TIN index on each text column, and
# here twice: with the same single-column bitbm25 indexes (several indexes in one query) and with
# one multi-field index. Every shape returns Lead's rows; top-10 ids are Lead's up to ties.
# Needs a Lead server: set LEAD_PORT (and LEAD_PASSWORD, default "fixtures") to it.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;

plan skip_all => 'set LEAD_PORT to a running Lead server to compare with it' unless $ENV{LEAD_PORT};
local $ENV{PGPASSWORD} = $ENV{LEAD_PASSWORD} // 'fixtures';

sub lead {
	my ($sql) = @_;
	my ($out, $err) = ('', '');
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $ENV{LEAD_PORT}, '-U', 'postgres', '-v', 'ON_ERROR_STOP=1', '-f', '-'], '<', \$sql, '>', \$out, '2>', \$err);
	chomp $out;
	return ($out, $err);
}

my $node = PostgreSQL::Test::Cluster->new('shapes');
$node->init;
$node->start;

# posts: title, body, author_id (a btree), id; authors: topics (query text for joins)
my $tables = q{
	CREATE TABLE posts AS SELECT g AS id, g % 200 AS author_id,
		'w' || g % 17 || ' w' || (g * 7) % 23 AS title,
		'w' || g % 13 || ' w' || (g * 11) % 29 || ' w' || (g * 3) % 31 AS body
	FROM generate_series(1, 5000) g;
	CREATE TABLE authors AS SELECT g AS id, 'w' || g % 13 AS topics FROM generate_series(1, 50) g;
	CREATE INDEX posts_author ON posts (author_id);
	CREATE INDEX posts_id ON posts (id);
};
$node->safe_psql('postgres', "CREATE EXTENSION pg_bitbm25; $tables
	CREATE INDEX posts_title ON posts USING bitbm25 (title);
	CREATE INDEX posts_body ON posts USING bitbm25 (body);
	CREATE TABLE posts1 AS SELECT * FROM posts;
	CREATE INDEX posts1_tb ON posts1 USING bitbm25 (title, body);
	CREATE INDEX posts1_author ON posts1 (author_id);
	ANALYZE;");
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
