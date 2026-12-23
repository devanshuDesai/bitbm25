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

# a relation another transaction hasn't committed: its cache directory is in use, and another
# backend's sweep leaves it (cleanup-1 item 11; it removed it, and the creator's next build could
# lose the race eight times: "it kept disappearing"); once the creator aborts, a sweep removes it
my $creator = $node->background_psql('postgres');
$sweeper = $node->background_psql('postgres');
my $sweep = q{SELECT bitbm25.test_sweep('t_idx'::regclass)};
my $uq = q{SELECT bitbm25.test_search('u_idx'::regclass, 'word3 other2', 20)};
$creator->query_safe(q{
	BEGIN;
	CREATE TABLE u (id int, body text);
	INSERT INTO u SELECT id, body FROM t;
	CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
my $unode = $creator->query_safe(q{SELECT pg_relation_filenode('u_idx')});
my $ugot = $creator->query_safe($uq);
like($ugot, qr/\d/, 'an uncommitted index answers');
my @udirs = glob("$cache/*/*/$unode-*");
is(scalar(@udirs), 1, 'and has its cache directory');
$sweeper->query_safe($sweep);
ok(-d $udirs[0], "another backend's sweep leaves an uncommitted relation's directory");
is($creator->query_safe($uq), $ugot, 'its creator still answers');
$creator->query_safe('ROLLBACK');
$sweeper->query_safe($sweep);
ok(!-e $udirs[0], 'once the creator aborted, a sweep removes it');
# a committed index's directory stays, until the index is dropped
$creator->query_safe(q{CREATE TABLE v AS SELECT * FROM t; CREATE INDEX v_idx ON v USING bitbm25 (body) WITH (tokenizer = 'whitespace')});
my $vnode = $creator->query_safe(q{SELECT pg_relation_filenode('v_idx')});
$creator->query_safe(q{SELECT bitbm25.test_search('v_idx'::regclass, 'word3 other2', 20)});
my @vdirs = glob("$cache/*/*/$vnode-*");
is(scalar(@vdirs), 1, 'a committed index has its cache directory');
$sweeper->query_safe($sweep);
ok(-d $vdirs[0], 'which a sweep leaves');
$creator->query_safe('DROP TABLE v');
$sweeper->query_safe($sweep);
ok(!-e $vdirs[0], 'until the index is dropped');
$_->quit for $creator, $sweeper;

# a cache file the file system won't open (its directory unreadable): the real error at once,
# never removed and rebuilt (cleanup-1 item 10: the open's error was dropped, the file removed
# and rebuilt, and the query failed with whatever the build met, or "it kept disappearing")
$node->safe_psql('postgres', $q);
my $tnode = $node->safe_psql('postgres', q{SELECT pg_relation_filenode('t_idx')});
my ($tdir) = glob("$cache/*/*/$tnode-*");
my @tsegs = glob("$tdir/*.seg");
ok(@tsegs > 0, 'the index has cache files');
chmod(0, $tdir) or die "chmod: $!";
END { chmod(0700, $tdir) if defined $tdir && -d $tdir }
($ret, $out, $err) = $node->psql('postgres', $q);
chmod(0700, $tdir) or die "chmod: $!";
isnt($ret, 0, 'an unreadable cache directory fails the query');
like($err, qr/could not open bitbm25 cache file/, 'naming the open');
like($err, qr/DETAIL:\s+open: Permission denied \(os error 13\)/, "with the file system's error");
unlike($err, qr/kept disappearing|attempts failed/, 'not as a vanishing file');
ok(-e $tsegs[0], 'and the file is left alone');
is($node->safe_psql('postgres', $q), $want, 'readable again, it answers');

# a cache file whose bytes are damaged is a copy of the pages: rebuilt from them and replaced
open($fh, '+<', $tsegs[0]) or die; print $fh "XXXXXXXX"; close($fh);
is($node->safe_psql('postgres', $q), $want, 'a damaged cache file is rebuilt from the pages');
($ret, $out, $err) = $node->psql('postgres', q{SELECT bitbm25.verify('t_idx'::regclass)});
is($ret, 0, 'and verifies');

# a backend that keeps the segment list it read (`view::SegmentList`) sees what other backends do to
# the index at its next query: a flush, deletes and a merge (VACUUM), a rebuild (REINDEX), a truncation
$node->safe_psql('postgres', q{
	CREATE TABLE k (id int, body text);
	INSERT INTO k SELECT g, 'kept a' || (g % 5) FROM generate_series(1, 1000) g;
	CREATE INDEX k_idx ON k USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
});
my $keeper = $node->background_psql('postgres');
$keeper->query_safe('SET enable_seqscan = off');
my $kept = sub { $keeper->query_safe(q{SELECT count(*) FROM k WHERE body ==> 'kept'}) };
my $info = sub { $node->safe_psql('postgres', q{SELECT bitbm25.segment_count('k_idx'::regclass)}) };
is($kept->(), '1000', 'a backend counts');
is($kept->(), '1000', 'and counts again');
for my $i (1 .. 3)
{
	$node->safe_psql('postgres', "INSERT INTO k VALUES (2000 + $i, 'kept ' || repeat('pad ', 35000))");
	is($info->(), $i + 1, 'another backend flushed');
	is($kept->(), 1000 + $i, 'and the first counts its row');
}
$node->safe_psql('postgres', 'DELETE FROM k WHERE id <= 500; VACUUM k');
cmp_ok($info->(), '<', 4, 'another backend deleted, and VACUUM merged');
is($kept->(), '503', 'the first counts what is left');
$node->safe_psql('postgres', 'REINDEX INDEX k_idx');
is($kept->(), '503', 'after another backend rebuilt the index');
$node->safe_psql('postgres', q{TRUNCATE k; INSERT INTO k VALUES (1, 'kept one')});
is($kept->(), '1', 'after it truncated the table');
$node->safe_psql('postgres', q{DROP INDEX k_idx; CREATE INDEX k_idx ON k USING bitbm25 (body) WITH (tokenizer = 'whitespace')});
is($kept->(), '1', 'and after it dropped the index and made another of its name');
$keeper->quit;
$node->stop;
done_testing();
