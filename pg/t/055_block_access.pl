# Checked block access (write-path plan C11) where it needs two sessions or VACUUM proper: a
# pending walk stops at the tail its reader captured, and a retirement walk refuses a chain linked
# into another. Needs an install built with injection points (the point
# `bitbm25-pending-before-decode` and the test functions; plan ruling P20): skipped otherwise.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('blocks');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
$q->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points});
if ($q->(q{SELECT to_regproc('bitbm25.test_pending_kinds') IS NULL}) eq 't' && !$ENV{BITBM25_INJECTION}) {
	$node->stop;
	plan skip_all => 'needs an install built with injection points';
}
$q->(q{
	CREATE TABLE t (id int, body text);
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864);
	INSERT INTO t SELECT g, 'w' || g % 10 || ' before' FROM generate_series(1, 50) g;
});

# A reader parked after it captured its view; `$strict` applies the terminator rule to its walk.
sub parked_read {
	my ($strict) = @_;
	my $reader = $node->background_psql('postgres', on_error_stop => 0);
	$reader->query_safe("SET bitbm25.test_strict_pending_walk = $strict");
	$reader->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-pending-before-decode', 'wait')});
	$reader->query_until(qr/started/, "\\echo started\nSELECT count(*) FROM t WHERE body ==> 'before OR after';\n");
	$node->wait_for_event('client backend', 'bitbm25-pending-before-decode');
	# appends that extend the tail with new pages
	$q->(q{INSERT INTO t SELECT g, 'w1 after ' || repeat('pad ', 400) FROM generate_series(1000, 1100) g});
	$q->(q{SELECT injection_points_wakeup('bitbm25-pending-before-decode')});
	my $out = $reader->query(q{SELECT 'done'});
	my $stderr = $reader->{stderr};
	$reader->quit;
	return ($out, $stderr);
}

# (a) the captured rows exactly, no Link error; the positive control errors
my ($out, $err) = parked_read('off');
unlike($err, qr/ERROR/, 'a pending walk stops at its captured tail');
$q->(q{DELETE FROM t WHERE id >= 1000; VACUUM t; INSERT INTO t SELECT g, 'w' || g % 10 || ' before' FROM generate_series(51, 60) g});
($out, $err) = parked_read('on');
like($err, qr/index-corrupted/, 'positive control: with the terminator rule the same schedule errors');

# (b) retirement: a chain retired by VACUUM (a pending record's overflow chain, retired by the
# flush VACUUM runs), its second page relinked to another chain's page (the descriptor's)
$q->(q{
	CREATE TABLE r (id int, body text);
	CREATE INDEX r_idx ON r USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864);
	INSERT INTO r VALUES (1, bitbm25.test_entropy_text(5, 100000));
});
my ($chain, $pages) = split /\|/, $q->(q{SELECT chain_id, pages FROM bitbm25.test_chains('r_idx'::regclass) WHERE kind = 'overflow'});
cmp_ok($pages, '>=', 2, 'the overflow chain has a second page');
my $other = $q->(q{SELECT first FROM bitbm25.test_chains('r_idx'::regclass) WHERE kind = 'schema'});
my $accounting = q{SELECT free, retired, in_flight FROM bitbm25.test_page_accounting('r_idx'::regclass)};
my $before = $q->($accounting);
my $second = $q->("SELECT bitbm25.test_corrupt_chain_link('r_idx'::regclass, $chain, 0, $other)");
my ($ret, $o, $e) = $node->psql('postgres', 'VACUUM r');
like($e, qr/index-corrupted/, 'the VACUUM that retires the relinked chain refuses it');
is($q->("SELECT bitbm25.test_is_free('r_idx'::regclass, $other)"), 'f', 'no page of the other chain is freed');
$q->("SELECT bitbm25.test_corrupt_chain_link('r_idx'::regclass, $chain, 0, $second)");
is($q->($accounting), $before, 'with the link restored, the accounting is as before');
$q->('VACUUM r');
my $word = $q->(q{SELECT split_part(bitbm25.test_entropy_text(5, 100), ' ', 1)});
is($q->("SELECT count(*) FROM r WHERE body ==> '$word'"), '1', 'and VACUUM then flushes it');

# Appends over a free list that each backend keeps (F6): two sessions append in turn, each row taking a
# page of its own, and each passes over the pages that the other took and that a third's open
# transaction holds. A swap by another backend between two appends gives them a new list. After a
# crash that loses appends whose commits were asynchronous, new sessions go on. No page ever has two
# owners (`test_page_accounting` raises for one), and every committed row is found.
$q->(q{
	CREATE TABLE f (id serial, who text, body text);
	CREATE INDEX f_idx ON f USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 67108864, pending_analyzed = false);
	INSERT INTO f (who, body) SELECT 'z', 'first' FROM generate_series(1, 10);
	VACUUM f;
});
my $owners = q{SELECT in_flight, unaccounted FROM bitbm25.test_page_accounting('f_idx'::regclass)};
my $list = sub { my @p = split /\n/, $q->(q{SELECT block FROM bitbm25.test_pending_pages('f_idx'::regclass) ORDER BY ordinal}); return @p };
my %rows = (a => 0, b => 0);
my $append = sub {
	my ($s, $who) = @_;
	$s->query_safe("INSERT INTO f (who, body) VALUES ('$who', 'big$who ' || repeat('y', 7800))");
	$rows{$who}++;
};
my $found = sub {
	my ($when) = @_;
	is($q->("SELECT count(*) FROM f WHERE body ==> 'big$_'"), $rows{$_}, "$when: every row session $_ committed is found") for sort keys %rows;
	unlike($q->($owners), qr/^$/, "$when: no page has two owners");
	$q->(q{SELECT bitbm25.verify('f_idx'::regclass)});
};
my ($fa, $fb) = map { $node->background_psql('postgres') } 1 .. 2;
for my $round (1, 2)
{
	# (a swap by this session, which is neither of theirs)
	my %free = map { $_ => 1 } split /,/, $q->(q{SELECT bitbm25.test_fragment_free('f_idx'::regclass, 30)});
	my $had = () = $list->();
	my $open = $node->background_psql('postgres');
	$append->($fa, 'a');
	$append->($fb, 'b');
	$open->query_safe(q{BEGIN; INSERT INTO f (who, body) VALUES ('c', 'bigc ' || repeat('y', 7800))});
	for (1 .. 6) { $append->($fa, 'a'); $append->($fb, 'b') }
	my @new = $list->();
	@new = @new[$had .. $#new];
	is(scalar(@new), 15, "round $round: each row took a page");
	is(scalar(grep { $free{$_} } @new), 15, "round $round: of the free list");
	my %once = map { $_ => 1 } @new;
	is(scalar(keys %once), 15, "round $round: each page once");
	$open->query_safe('ROLLBACK');
	$open->quit;
	$found->("round $round");
	$q->('VACUUM f') if $round == 1;
}
$q->('CHECKPOINT');
# commits that no one waited for, then a crash
$fa->query_safe('SET synchronous_commit = off');
$fa->query_safe("INSERT INTO f (who, body) VALUES ('d', 'bigd ' || repeat('y', 7800))") for 1 .. 5;
$node->stop('immediate');
for ($fa, $fb) { eval { $_->quit } }
$node->start;
($fa, $fb) = map { $node->background_psql('postgres') } 1 .. 2;
$found->('after a crash');
for (1 .. 8) { $append->($fa, 'a'); $append->($fb, 'b') }
$found->('after more appends');
$q->('VACUUM f');
$found->('after a VACUUM');
$_->quit for $fa, $fb;

$node->stop;
done_testing();
