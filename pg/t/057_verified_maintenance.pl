# Write-path Task 9 (R8, R31; reviews C13, C15, I6, I13, I15): maintenance on the mappings it
# verified, across sessions.
#   (a) a competing destination: VACUUM's build of a missing cache file parks after its copy while
#       another session puts the wrong segment's bytes (a header-valid file) at its path; VACUUM
#       checksums what it finds, logs cache-file-mismatch and renames its verified file over it,
#       so a fresh session answers exactly. Positive control: a valid copy is kept (same inode),
#       nothing logged.
#   (c) the rebuild race in a bulk delete: a damaged file found by the bulk delete's verification,
#       rebuilt under (a)'s schedule; the rows it keeps stay found, the deleted ones go.
#   (f) a refused VACUUM merge: VACUUM's merge parks before its swap; a session bypassing the
#       merge lock merges the same segments first; VACUUM's swap is refused, one LOG line, no
#       cache file for its output, exact page accounting, verify clean.
# Task 10 adds (b), (d) and (e).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('verified_maintenance');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'");
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
$sql->('CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;');
my $cache = $node->data_dir . '/bitbm25_cache';

# a table `$t` whose index holds two segments: a build's (ids 1..2000) and a flush's
sub two_segments
{
	my ($t) = @_;
	$sql->(qq{
		CREATE TABLE $t (id int, body text);
		INSERT INTO $t SELECT g, 'w' || g % 10 || ' x' || g FROM generate_series(1, 2000) g;
		CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
		INSERT INTO $t SELECT g, 'w' || g % 10 || ' x' || g FROM generate_series(2001, 4000) g;
		INSERT INTO $t VALUES (100001, 'flushed ' || repeat('pad ', 35000));
	});
	my $n = $sql->("SELECT bitbm25.test_segments('${t}_idx'::regclass)");
	cmp_ok($n, '>=', 2, "$t: the index holds two segments at least");
}

# the cache files of `$t`'s index, oldest chain first
sub files
{
	my ($t) = @_;
	my $node_id = $sql->("SELECT relfilenode FROM pg_class WHERE relname = '${t}_idx'");
	my @f = glob("$cache/*/*/$node_id-*/*.seg");
	return sort { ((split /-/, (split m{/}, $a)[-1])[0]) <=> ((split /-/, (split m{/}, $b)[-1])[0]) } @f;
}

sub chain_of { ((split m{/}, $_[0])[-1] =~ /^(\d+)-/)[0] }

my $count = sub { $sql->("SELECT count(*) FROM $_[0] WHERE body ==> '$_[1]'") };
my $heap = sub { $sql->("SELECT count(*) FROM $_[0] WHERE body ~ '\\m$_[1]\\M'") };
my $resume = sub { $sql->("SELECT injection_points_detach('$_[0]'); SELECT injection_points_wakeup('$_[0]')") };

# a background VACUUM of `$t` parked at `$point`
sub parked_vacuum
{
	my ($t, $point) = @_;
	my $s = $node->background_psql('postgres');
	$s->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
	$s->query_until(qr/go/, "\\echo go\nVACUUM $t;\n");
	$node->wait_for_event('client backend', $point);
	return $s;
}

sub finish
{
	my ($s) = @_;
	$s->query_until(qr/done/, "\\echo done\n");
	$s->quit;
}

# ---- (a) a competing destination
# each case on its own two segments: a cleanup VACUUM reads (and so rebuilds) only the files of a
# run it merges, just before merging it (the merged inputs' files stay until they are recycled)
for my $valid (0, 1)
{
	my $case = $valid ? '(a) positive control' : '(a)';
	my $ta = "ta$valid";
	two_segments($ta);
	my ($s1) = files($ta);
	my $chain = chain_of($s1);
	unlink $s1 or die "no cache file $s1";
	my $log = -s $node->logfile;
	my $vac = parked_vacuum($ta, 'bitbm25-cache-build-after-copy');
	$sql->("SELECT bitbm25.test_put_cache_file('${ta}_idx'::regclass, $chain, " . ($valid ? 'true' : 'false') . ")");
	my $ino = (stat $s1)[1];
	$resume->('bitbm25-cache-build-after-copy');
	finish($vac);
	if ($valid)
	{
		ok(!$node->log_contains(qr/cache-file-mismatch/, $log), "$case: no mismatch logged");
		is((stat $s1)[1], $ino, "$case: the valid copy was kept");
	}
	else
	{
		ok($node->log_contains(qr/cache file \S*$chain-\S* whose bytes differ.*cache-file-mismatch/, $log), "$case: the mismatch is logged, naming the file");
		isnt((stat $s1)[1], $ino, "$case: the verified file replaced it");
	}
	is($sql->("SELECT bitbm25.test_segments('${ta}_idx'::regclass)"), 1, "$case: the run was merged");
	is($count->($ta, 'x17'), $heap->($ta, 'x17'), "$case: a fresh session answers as the heap does");
	is($count->($ta, 'w3'), $heap->($ta, 'w3'), "$case: and for a term in every segment");
	$sql->("SELECT bitbm25.verify('${ta}_idx'::regclass)");
}

# ---- (c) the rebuild race in a bulk delete
two_segments('tc');
{
	my ($s1, $s2) = files('tc');
	my $chain = chain_of($s1);
	system('cp', $s2, $s1) == 0 or die "cp: $!";    # the wrong segment's bytes, header-valid
	$sql->('DELETE FROM tc WHERE id <= 30 AND id <> 17');
	my $log = -s $node->logfile;
	my $vac = parked_vacuum('tc', 'bitbm25-cache-build-after-copy');
	$sql->("SELECT bitbm25.test_put_cache_file('tc_idx'::regclass, $chain, false)");
	$resume->('bitbm25-cache-build-after-copy');
	finish($vac);
	ok($node->log_contains(qr/cache-file-mismatch/, $log), '(c) the damaged files are logged');
	is($count->('tc', 'x17'), '1', '(c) row 17 stays found');
	is($count->('tc', 'x18'), '0', '(c) a deleted row is gone');
	is($count->('tc', 'w7'), $heap->('tc', 'w7'), '(c) a fresh session answers as the heap does');
	$sql->("SELECT bitbm25.verify('tc_idx'::regclass)");
}

# ---- (f) a refused VACUUM merge
two_segments('tf');
{
	my %before = map { chain_of($_) => 1 } files('tf');
	my $log = -s $node->logfile;
	my $vac = parked_vacuum('tf', 'bitbm25-vacuum-merge-before-swap');
	my $out = $sql->("SET bitbm25.test_skip_merge_lock = on; SELECT outcome FROM bitbm25.test_merge_run('tf_idx'::regclass, (SELECT array_agg(chain_id) FROM bitbm25.test_manifest('tf_idx'::regclass)), false, 1::int8 << 40, 1::int8 << 32)");
	is($out, 'merged', '(f) the competing session merged first');
	$resume->('bitbm25-vacuum-merge-before-swap');
	finish($vac);
	ok($node->log_contains(qr/a merge's swap was refused/, $log), '(f) VACUUM logs its refused swap');
	my $segments = $sql->("SELECT bitbm25.test_segments('tf_idx'::regclass)");
	is($segments, '1', '(f) the competing merge\'s output alone: the refused VACUUM merge left nothing');
	# the inputs' files stay until their chains are recycled; VACUUM's refused output leaves none
	# (and Task 9's merge_run writes none: Task 10's draft does)
	my @new = grep { !$before{chain_of($_)} } files('tf');
	is(scalar(@new), 0, '(f) no cache file for the refused output') or diag("@new");
	is($sql->("SELECT unaccounted FROM bitbm25.test_page_accounting('tf_idx'::regclass)"), '0', '(f) every page accounted for: the refused claims are free');
	is($count->('tf', 'w5'), $heap->('tf', 'w5'), '(f) the index answers as the heap does');
	$sql->("SELECT bitbm25.verify('tf_idx'::regclass)");
	$sql->('VACUUM tf');
	is($count->('tf', 'x2500'), '1', '(f) a later VACUUM leaves it exact');
}

done_testing();
