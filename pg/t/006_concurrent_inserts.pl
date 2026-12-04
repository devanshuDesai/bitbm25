# Eight sessions insert while the pending list flushes again and again: every row is found once.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('inserts');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
});
my $before = $node->safe_psql('postgres', q{SELECT bitbm25.test_generation('t_idx'::regclass)});

# 200 transactions of 100 rows in each session, ids apart
my @sessions;
for my $i (0 .. 7)
{
	my $s = $node->background_psql('postgres');
	$s->query_until(qr/go/, "\\echo go\nDO \$\$ BEGIN FOR r IN 0..199 LOOP INSERT INTO t SELECT $i * 20000 + r * 100 + g, 'common s$i r' || r FROM generate_series(1, 100) g; COMMIT; END LOOP; END \$\$;\n");
	push @sessions, $s;
}
$_->quit for @sessions;

is($node->safe_psql('postgres', q{SELECT count(*) FROM t}), '160000', 'every insert committed');
cmp_ok($node->safe_psql('postgres', q{SELECT bitbm25.test_generation('t_idx'::regclass)}), '>', $before + 10, 'flushes happened meanwhile');
is($node->safe_psql('postgres', q{SELECT count(*), count(DISTINCT id), min(id), max(id) FROM (SELECT id FROM t WHERE body ==> 'common' OFFSET 0) x}),
	'160000|160000|1|160000', 'every inserted id is found exactly once');
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 'common'}), '160000', 'and counted');
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 's3'}), '20000', 'the rows of one session');
is($node->safe_psql('postgres', q{SELECT count(*) FROM t WHERE body ==> 's5 r77'}), '100', 'the rows of one transaction');
cmp_ok($node->safe_psql('postgres', q{SELECT bitbm25.test_pending_rows('t_idx'::regclass)}), '<', 4 * 16384, 'the pending list stayed bounded');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass)});

# two fields: 4 writers of 2,000 rows each, and the index holds exactly 8,000
$node->safe_psql('postgres', q{
	CREATE TABLE m (id int, title text, body text);
	CREATE INDEX m_idx ON m USING bitbm25 (title, body) WITH (max_mutable_segment_size = 131072);
});
@sessions = ();
for my $i (0 .. 3)
{
	my $s = $node->background_psql('postgres');
	$s->query_until(qr/go/, "\\echo go\nDO \$\$ BEGIN FOR r IN 0..19 LOOP INSERT INTO m SELECT $i * 2000 + r * 100 + g, 'title s$i', 'body r' || r FROM generate_series(1, 100) g; COMMIT; END LOOP; END \$\$;\n");
	push @sessions, $s;
}
$_->quit for @sessions;
is($node->safe_psql('postgres', q{SELECT count(*) FROM m}), '8000', 'every two-field insert committed');
is($node->safe_psql('postgres', q{SELECT bitbm25.test_indexed_rows('m_idx'::regclass)}), '8000', 'the pending list and segments hold every row once');
$node->safe_psql('postgres', q{SELECT bitbm25.verify('m_idx'::regclass)});
$node->stop;
done_testing();
