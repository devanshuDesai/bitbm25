# bitbm25.prewarm (A9) across restarts: with the data directory's cache removed, a first query
# builds the cache files; after prewarm it builds none (every file it reads is there, unchanged).
# A streaming standby prewarms the same bytes from its own pages.
use strict;
use warnings FATAL => 'all';
use File::Find;
use File::Path qw(rmtree);
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('prewarm');
$node->init(allows_streaming => 1);
$node->append_conf('postgresql.conf', 'max_parallel_workers_per_gather = 0');
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE p (id int, body text);
	INSERT INTO p SELECT g, 'w' || g % 100 || ' w' || g * 7 % 100 || ' w' || g * 13 % 100 FROM generate_series(1, 20000) g;
	CREATE INDEX p_idx ON p USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	ANALYZE p;
});
my $top = q{SELECT id FROM p WHERE body ==> 'w1' ORDER BY bitbm25.score(ctid) DESC LIMIT 10};

# The data directory without its bitbm25 cache, restarted.
sub wipe {
	$node->stop;
	rmtree($node->data_dir . '/bitbm25_cache');
	ok(!-e $node->data_dir . '/bitbm25_cache', 'the cache is gone');
	$node->start;
}

# The cache's files, each with its inode and modification time ('' with none). SWEPT is no copy of an
# index: a query's sweep writes it, once an hour.
sub cache_files {
	my $dir = $node->data_dir . '/bitbm25_cache';
	return '' unless -d $dir;
	my @f;
	find(sub { push @f, "$File::Find::name " . join(',', (stat($_))[1, 9]) if -f $_ && $_ ne 'SWEPT' }, $dir);
	return join("\n", sort @f);
}

# without prewarm: the first query (its planning or its scan) builds the files
wipe();
is(cache_files(), '', 'no cache files after the wipe');
$node->safe_psql('postgres', $top);
isnt(cache_files(), '', 'the first query built the cache files');

# with prewarm: the files are there before the query, which builds none
wipe();
my $bytes = $node->safe_psql('postgres', q{SELECT bitbm25.prewarm('p_idx')});
cmp_ok($bytes, '>', 0, 'prewarm read the cache files');
is($bytes, $node->safe_psql('postgres', q{SELECT bitbm25.cache_bytes('p_idx')}), 'prewarm returns the files\' bytes');
my $before = cache_files();
$node->safe_psql('postgres', $top);
is(cache_files(), $before, 'after prewarm the query builds no cache file');

# a streaming standby prewarms the same bytes from its own pages
$node->backup('b');
my $standby = PostgreSQL::Test::Cluster->new('prewarm_standby');
$standby->init_from_backup($node, 'b', has_streaming => 1);
$standby->start;
$node->wait_for_catchup($standby);
is($standby->safe_psql('postgres', q{SELECT bitbm25.prewarm('p_idx')}), $bytes, 'a standby prewarms the same bytes');
is($standby->safe_psql('postgres', q{SELECT bitbm25.prewarm('p_idx', 'all') - pg_relation_size('p_idx')}), $bytes, "'all' adds the index's pages");

$standby->stop;
$node->stop;
done_testing();
