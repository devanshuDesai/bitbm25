# Cache files: rebuilt when deleted, reported by verify when corrupt, wiped when the timeline
# changes, and safe under concurrent builders and sweeps (spec "Cache files").
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use File::Path qw(rmtree);

my $node = PostgreSQL::Test::Cluster->new('cache');
$node->init;
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'word' || (g % 50) || ' other' || (g % 7) FROM generate_series(1, 20000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
my $q = q{SELECT bitbm25.test_search('t_idx'::regclass, 'word3 other2', 20)};
my $want = $node->safe_psql('postgres', $q);
my $cache = $node->data_dir . '/bitbm25_cache';
ok(-d $cache, 'a search built the cache');

rmtree($cache);
is($node->safe_psql('postgres', $q), $want, 'results are unchanged after the cache is deleted');

my @files = glob("$cache/*/*/*/*.seg");
ok(@files > 0, 'the cache was rebuilt');
open(my $fh, '+<', $files[0]) or die;
seek($fh, 5000, 0); print $fh "XXXXXXXX"; close($fh);
my ($ret, $out, $err) = $node->psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass)});
isnt($ret, 0, 'verify fails on a corrupt cache file');
like($err, qr/cache file/, 'naming the cache file');
unlink($files[0]);

# a different timeline in the stamp file: the next open wipes the cache
my $stamp = "$cache/STAMP";
my $s = slurp_file($stamp);
$s =~ s/timeline \d+/timeline 999/;
open($fh, '>', $stamp) or die; print $fh $s; close($fh);
open($fh, '>', "$cache/old-marker") or die; close($fh);
is($node->safe_psql('postgres', $q), $want, 'results are unchanged after the stamp changes');
ok(!-e "$cache/old-marker", 'and the old cache is gone');

# concurrent builders and sweeps
rmtree($cache);
my @readers = map { $node->background_psql('postgres') } 1 .. 8;
my $sweeper = $node->background_psql('postgres');
for my $round (1 .. 5) {
	$sweeper->query_until(qr/swept/, q{SELECT bitbm25.test_sweep('t_idx'::regclass); \echo swept
});
	for my $r (@readers) {
		is($r->query_safe($q), $want, "round $round: a reader's search matches") or last;
	}
}
$_->quit for @readers, $sweeper;
$node->stop;
done_testing();
