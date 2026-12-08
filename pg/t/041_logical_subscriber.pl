# A logical subscriber (Task D1): the subscriber's copy of a table has its own bitbm25 index, which
# the initial copy and the apply worker fill through inserts, updates and deletes; its answers equal
# the publisher's.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $pub = PostgreSQL::Test::Cluster->new('publisher');
$pub->init(allows_streaming => 'logical');
$pub->append_conf('postgresql.conf', 'autovacuum = off');
$pub->start;
my $sub = PostgreSQL::Test::Cluster->new('subscriber');
$sub->init;
$sub->append_conf('postgresql.conf', 'autovacuum = off');
$sub->start;
my $p = sub { $pub->safe_psql('postgres', $_[0]) };
my $s = sub { $sub->safe_psql('postgres', $_[0]) };
my $rows = q{g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300) || ' w' || (g % 997)};

# d has a primary key (the replica identity); f has none and REPLICA IDENTITY FULL, so the apply
# worker finds its rows by scanning (a bitbm25 index is no lookup index for it)
my $tables = q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE d (id int PRIMARY KEY, body text, n int DEFAULT 0);
	CREATE TABLE f (id int, body text);
	ALTER TABLE f REPLICA IDENTITY FULL;
};
$p->(qq{
	$tables
	INSERT INTO d (id, body) SELECT $rows FROM generate_series(1, 20000) g;
	INSERT INTO f SELECT $rows FROM generate_series(1, 2000) g;
	CREATE INDEX d_idx ON d USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	CREATE INDEX f_idx ON f USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	CREATE PUBLICATION pub FOR TABLE d, f;
});
# the subscriber's indexes exist before the initial copy, which inserts every row through them
$s->(qq{
	$tables
	CREATE INDEX d_idx ON d USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
	CREATE INDEX f_idx ON f USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
});
my $connstr = $pub->connstr . ' dbname=postgres';
$s->("CREATE SUBSCRIPTION sub CONNECTION '$connstr' PUBLICATION pub");
$sub->wait_for_subscription_sync($pub, 'sub');
is($s->(q{SELECT count(*) FROM d WHERE body ==> 'a1'}), '4000', 'the initial copy is in the subscriber\'s index');

# 50 queries over each table: the count and a digest of the matching ids in order
my @queries = (
	(map { "a$_" } 0 .. 4), (map { "b$_" } 0 .. 10), (map { 'c' . $_ * 37 } 0 .. 7), (map { 'w' . $_ * 101 } 0 .. 5),
	'fresh', 'upd', 'r1', 'r4', 'a1 upd',
	(map { "a$_ b" . ($_ + 3) } 0 .. 4), (map { "a$_ OR c" . $_ * 11 } 0 .. 4), (map { "[b1, b2] AND NOT a$_" } 0 .. 4));
is(scalar @queries, 50, '50 queries');
sub answers
{
	my ($node, $table) = @_;
	return $node->safe_psql('postgres', join("\n", map { qq{SELECT count(*) || ':' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM $table WHERE body ==> '$_';} } @queries));
}
sub same
{
	my ($label) = @_;
	$pub->wait_for_catchup('sub');
	for my $t ('d', 'f')
	{
		my $want = answers($pub, $t);
		is(scalar(grep { /^[1-9]/ } split /\n/, $want), 50, "$label: every query matches rows of $t on the publisher") if $label =~ /^round 4/;
		is(answers($sub, $t), $want, "$label: the subscriber answers the 50 queries on $t as the publisher does");
	}
}

# Rounds of changes on the publisher: inserts, text updates (not HOT on either side: the text is
# indexed), updates of n alone (HOT), deletes; the publisher vacuums its own side every round.
for my $round (1 .. 4)
{
	my $from = 100000 * $round;
	$p->(qq{
		INSERT INTO d (id, body) SELECT g, 'a' || (g % 5) || ' fresh r$round' FROM generate_series($from + 1, $from + 3000) g;
		UPDATE d SET body = body || ' upd r$round' WHERE id % 13 = $round;
		UPDATE d SET n = n + 1 WHERE id % 7 = $round;
		DELETE FROM d WHERE id % 17 = $round;
		INSERT INTO f SELECT g, 'a' || (g % 5) || ' fresh r$round' FROM generate_series($from + 1, $from + 300) g;
		UPDATE f SET body = body || ' upd r$round' WHERE id % 13 = $round;
		DELETE FROM f WHERE id % 17 = $round;
		VACUUM d; VACUUM f;
	});
	same("round $round, before VACUUM on the subscriber");
	$s->('VACUUM d; VACUUM f');
	same("round $round, after VACUUM on the subscriber");
}
cmp_ok($s->(q{SELECT bitbm25.index_info('d_idx')->>'generation'}), '>', 10, 'the copy and the apply worker flushed the subscriber\'s pending list again and again');
$s->(q{SELECT bitbm25.verify('d_idx'); SELECT bitbm25.verify('f_idx')});
$sub->stop;
$pub->stop;
done_testing();
