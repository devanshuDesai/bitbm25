# A merge survives a transaction that fails at COMMIT (write-path Task 10; M5, I15; spec §4.3).
# The inserter's merge publishes inside the statement that flushed, before its transaction has ended,
# and the swap is not undone when the transaction does not commit. With independent connections: a
# DEFERRABLE INITIALLY DEFERRED constraint trigger that raises at commit makes
# `BEGIN; <flushing INSERT>; COMMIT` fail. From a new connection the statement's merge is
# published (segment_count lower by the merge's inputs less one, than a twin index on the table that
# never merges), the rows of the failed transaction are not in the table, verify passes, and the
# merging index answers every query as its twin does, scores included (test_twin_rows, I5).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('deferred_commit');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nbitbm25.trace_swaps = on");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
# The queries an equality check reads (M9): one that matches every row of `$t`, any of each row's
# first word, and the table's five commonest words, which rank the most rows. Read with scores, a
# row the index lost, or holds under another id, is a hit one side lacks. Run by `$run` (a
# session's, for its snapshot) or on a new connection.
sub checked
{
	my ($t, $run) = @_;
	$run //= $q;
	return split /\n/, $run->("SELECT (SELECT '[' || string_agg(DISTINCT split_part(body, ' ', 1), ' ') || ']' FROM $t) UNION ALL (SELECT w FROM $t, regexp_split_to_table(body, ' ') w WHERE w <> '' GROUP BY w ORDER BY count(DISTINCT id) DESC, w LIMIT 5)");
}
sub tin_array { 'ARRAY[' . join(',', map { "'$_'" } @_) . ']' }
# '' when index `$idx` answers each query as the heap does (test_check: its rows, and the top ten's
# scores), else what differs
sub exact_all { my ($idx, $run, @queries) = @_; $run //= $q; return join('; ', grep { $_ ne 'ok' } map { $run->("SELECT bitbm25.test_check('$idx'::regclass, '$_')") } @queries) }
my $with = 'max_mutable_segment_size = 131072, pending_analyzed = false';
$q->(qq{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off);
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH ($with);
	CREATE INDEX t_off ON t USING bitbm25 (body) WITH ($with);
});
# One unit: 32 rows of 2,000 bytes of entropy text and a last row of 76,000, which together pass the
# flush limit (128 KiB) only with the last row: a statement of one unit flushes once, at its end.
my $next = 1;
sub unit_sql
{
	my ($from, $to) = ($next, $next + 32);
	$next = $to + 1;
	return "INSERT INTO t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN 76000 ELSE 2000 END) FROM generate_series($from, $to) i";
}
$q->(unit_sql()) for 1 .. 3;
$q->(q{ALTER INDEX t_idx SET (merge_on_insert = true)});    # t_off never merges
my $segments = sub { $q->("SELECT bitbm25.segment_count('$_[0]'::regclass)") };
is($segments->('t_idx') . ' ' . $segments->('t_off'), '3 3', 'both indexes hold the three flushed segments');
my $rows = $q->('SELECT count(*) FROM t');

# the trigger that raises at commit, only while t056.fail is on (so the fixture's rows commit)
$q->(q{
	CREATE FUNCTION fail_at_commit() RETURNS trigger LANGUAGE plpgsql AS $$
	BEGIN
		IF current_setting('t056.fail', true) = 'on' THEN
			RAISE EXCEPTION 'the deferred constraint failed at commit' USING ERRCODE = '23514';
		END IF;
		RETURN NULL;
	END $$;
	CREATE CONSTRAINT TRIGGER fails AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION fail_at_commit();
});

# an independent connection: BEGIN; the flushing INSERT; COMMIT, which fails
my $log = -s $node->logfile;
my ($out, $err);
my $status = $node->psql('postgres', "BEGIN; SET LOCAL t056.fail = 'on'; " . unit_sql() . "; COMMIT;", stdout => \$out, stderr => \$err);
isnt($status, 0, 'BEGIN; <flushing INSERT>; COMMIT fails');
like($err, qr/the deferred constraint failed at commit/, 'at the commit, the deferred trigger raising');

# a new connection
is($q->('SELECT count(*) FROM t'), $rows, "the failed transaction's rows are not in the table ($rows rows)");
my ($inputs) = slurp_file($node->logfile, $log) =~ /phase=selected inputs=([\d,]+)/;
ok(defined $inputs, "the statement made a merge attempt: the trace names its inputs (" . ($inputs // 'none') . ")");
my $n = scalar(split /,/, $inputs // '');
is($segments->('t_off'), 4, "the twin that never merges holds the flush's segment: 4");
is($segments->('t_idx'), 4 - ($n - 1), "the merged index's segment_count is lower by its $n inputs less one: " . (4 - ($n - 1)));
$q->(q{SELECT bitbm25.verify('t_idx'::regclass)});
$q->(q{SELECT bitbm25.verify('t_off'::regclass)});
my @checked = checked('t');
is($q->("SELECT bitbm25.test_twin_rows('t_idx'::regclass, 't_off'::regclass, " . tin_array(@checked) . ", true)"), 'ok', 'the merged index answers as its merge-off twin does on every row: rows and score bits (I5)');
is(exact_all('t_idx', undef, @checked), '', 'and as the heap does: its rows, and the top ten\'s scores');
# the failed transaction's flush stays published (the rows it flushed are dead: VACUUM drops them),
# so the next statement that flushes merges as before
my $before = $segments->('t_idx');
$q->(unit_sql());
cmp_ok($segments->('t_idx'), '<=', $before, "a later flushing statement flushes and merges once more (segment_count $before before it)");
$q->(q{VACUUM t});
$q->(q{SELECT bitbm25.verify('t_idx'::regclass)});
is($q->(q{SELECT unaccounted FROM bitbm25.test_page_accounting('t_idx'::regclass)}), '0', 'every page is accounted for');

$node->stop;
done_testing();
