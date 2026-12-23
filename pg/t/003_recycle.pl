# A retired chain's pages are freed only once no snapshot that could still read it is open
# (spec "Page reuse, without the free space map").
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('recycle');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'");
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE EXTENSION injection_points;
	CREATE TABLE t (body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body);
});
my $reader = $node->background_psql('postgres');
$reader->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
$reader->query_safe('SELECT 1'); # takes the snapshot
my $retired = $node->safe_psql('postgres', q{SELECT bitbm25.test_retire_chain('t_idx'::regclass)});
cmp_ok($retired, '>', 0, 'a chain was retired');
my $free = sub { $node->safe_psql('postgres', q{SELECT bitbm25.test_recycle('t_idx'::regclass)}) };
$free->();
is($node->safe_psql('postgres', q{SELECT bitbm25.test_is_free('t_idx'::regclass, } . $retired . q{)}), 'f',
	'its pages stay retired while an older snapshot is open');
$reader->query_safe('COMMIT');
$reader->quit;
# (the horizon is the next transaction id when the chain was retired: one must pass, as for a
# deleted nbtree page)
$node->safe_psql('postgres', q{SELECT pg_current_xact_id()});
$free->();
is($node->safe_psql('postgres', q{SELECT bitbm25.test_is_free('t_idx'::regclass, } . $retired . q{)}), 't',
	'and are freed by the next recycle after it closes');

# The schema descriptor's chain is retired the same way when a new one is published.
my $reader2 = $node->background_psql('postgres');
$reader2->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
$reader2->query_safe('SELECT 1');
my $old = $node->safe_psql('postgres', q{SELECT bitbm25.test_schema_first('t_idx'::regclass)});
$node->safe_psql('postgres', q{SELECT bitbm25.test_republish('t_idx'::regclass)});
$free->();
is($node->safe_psql('postgres', qq{SELECT bitbm25.test_is_free('t_idx'::regclass, $old)}), 'f',
	'an old schema chain stays retired while an older snapshot is open');
$reader2->query_safe('COMMIT');
$reader2->quit;
$node->safe_psql('postgres', q{SELECT pg_current_xact_id()});
$free->();
is($node->safe_psql('postgres', qq{SELECT bitbm25.test_is_free('t_idx'::regclass, $old)}), 't',
	'and is freed after it closes');
isnt($node->safe_psql('postgres', q{SELECT bitbm25.test_schema_first('t_idx'::regclass)}), $old, 'the live chain is another');

# A reader between a swap's preparation and its publication. A VACUUM parks in its first swap, the new
# manifest written and the metapage still naming the old one. Transactions then take ids and commit, so
# the reader's snapshot has an xmin past every id VACUUM could read before it parked (a VACUUM's own id
# holds back no snapshot: PROC_IN_VACUUM). The reader finds the old pages through the old metapage and
# parks before the block `$block` of them, while VACUUM publishes, a second VACUUM recycles and an
# insert takes the pages that are free.
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
my $resume = sub { $sql->("SELECT injection_points_detach('$_[0]'); SELECT injection_points_wakeup('$_[0]')") };
my $rows = sub { my ($t, $from) = @_; "INSERT INTO $t SELECT g, 'w' || g % 10 || ' x' || g FROM generate_series($from, $from + 1999) g; INSERT INTO $t VALUES (0, 'flushed ' || repeat('pad ', 35000))" };
sub late_reader
{
	my ($what, $t, $block, $point, $setup, $word) = @_;
	my $is_free = sub { $sql->("SELECT bitbm25.test_is_free('${t}_idx'::regclass, $block)") };
	my $vacuum = $node->background_psql('postgres');
	$vacuum->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-swap-before-meta', 'wait')});
	$vacuum->query_until(qr/go/, "\\echo go\nVACUUM $t;\n");
	$node->wait_for_event('client backend', 'bitbm25-swap-before-meta');
	my $prepared = $sql->('SELECT pg_snapshot_xmax(pg_current_snapshot())');
	$sql->('SELECT pg_current_xact_id()') for 1 .. 3;

	my $late = $node->background_psql('postgres', on_error_stop => 0);
	$late->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
	$late->query_safe("SET max_parallel_workers_per_gather = 0; $setup; BEGIN ISOLATION LEVEL REPEATABLE READ");
	cmp_ok($late->query_safe('SELECT pg_snapshot_xmin(pg_current_snapshot())'), '>', $prepared, "$what: the reader's xmin is past the ids of the swap's preparation");
	$late->query_until(qr/go/, "\\echo go\nSELECT 'found ' || count(*) FROM $t WHERE body ==> '$word';\n");
	$node->wait_for_event('client backend', $point);

	$resume->('bitbm25-swap-before-meta');
	$vacuum->query_until(qr/done/, "\\echo done\n");
	$vacuum->quit;
	is($sql->("SELECT count(*) FROM bitbm25.test_page_map('${t}_idx'::regclass) WHERE block = $block AND (state LIKE 'live:%' OR state = 'pending')"), 0, "$what: VACUUM took block $block out of use");
	$sql->("VACUUM $t");
	is($is_free->(), 'f', "$what: it stays retired while a snapshot that read the old metapage is open");
	$sql->($rows->($t, 4001));
	$resume->($point);
	like($late->query(q{SELECT 'finished'}), qr/^found 1$/m, "$what: the reader finds its row");
	is($late->{stderr}, '', "$what: without an error");
	$late->{stderr} = '';
	$late->query('ROLLBACK');
	$late->quit;
	$sql->('SELECT pg_current_xact_id()');
	$sql->("VACUUM $t");
	is($is_free->(), 't', "$what: and it is freed by the next VACUUM after it closes");
	$sql->("SELECT bitbm25.verify('${t}_idx'::regclass)");
}

# a segment that a merge replaces: the reader reads its pages, as its cache file is gone, and parks
# between the first and the second
$sql->('CREATE TABLE m (id int, body text)');
$sql->($rows->('m', 1));
$sql->(q{CREATE INDEX m_idx ON m USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072)});
$sql->($rows->('m', 2001));
my ($chain, $first, $last) = split /[|-]/, $sql->(q{SELECT chain_id, pages FROM bitbm25.test_manifest('m_idx'::regclass) LIMIT 1});
cmp_ok($last, '>', $first, "the first segment (chain $chain) is on blocks $first to $last");
late_reader('a merged segment', 'm', $first + 1, 'bitbm25-chain-after-first-page-of', "SELECT bitbm25.test_remove_cache_file('m_idx'::regclass, $chain); SET bitbm25.test_pause_chain = $chain", 'x17');

# the pages of the pending list that a VACUUM's flush retires
$sql->(q{CREATE TABLE p (id int, body text); CREATE INDEX p_idx ON p USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864)});
$sql->($rows->('p', 1));
my $second = $sql->(q{SELECT block FROM bitbm25.test_pending_pages('p_idx'::regclass) ORDER BY ordinal LIMIT 1 OFFSET 1});
cmp_ok($second, '>', 0, "the pending list goes on to block $second");
late_reader("the pending list's pages", 'p', $second, 'bitbm25-pending-before-page', "SET bitbm25.test_pending_target_block = $second", 'x1999');
$node->stop;
done_testing();
