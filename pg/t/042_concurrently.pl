# Concurrent builds (Task D1): CREATE INDEX CONCURRENTLY and REINDEX INDEX CONCURRENTLY, serial and
# with two parallel workers, while two sessions insert, update and delete; each index equals one
# built after the writes. Then the `retired` switchover: a new index built retired beside the old,
# both flipped in one transaction, the old dropped concurrently.
# Write-path Task 10: the concurrent indexes have merge_on_insert = true and a 128 KiB flush, so the
# writers' flushing statements merge while the builds run (their sessions' backend_merges count
# them), and validate_index's own IndexInfo (one cleanup, whatever it inserted) makes at most one
# attempt: an upper bound, met with none, since the writers insert their own rows once the index is
# ready and validation inserts none of them (ruling 773). Each concurrent index answers as
# the merge-off index built after the writes does: the same rows, since the builds' histories
# differ (§4.3, I17), and its score bits only when the two indexes' statistics are the same.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('concurrently');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nmax_worker_processes = 16\nmax_parallel_workers = 8\nbitbm25.trace_swaps = on");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
my $with = q{tokenizer = 'whitespace', max_mutable_segment_size = 131072};
my $merging = "$with, merge_on_insert = true";
$q->(q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE d (id int PRIMARY KEY, body text, n int DEFAULT 0) WITH (parallel_workers = 2);
	INSERT INTO d (id, body) SELECT g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300) || ' w' || (g % 997) FROM generate_series(1, 30000) g;
	CREATE TABLE writer_done (session int, rounds int);
	CREATE TABLE writers_stop ();
});

# Two writers, each on its own rows (ids of its parity, and the ids it inserts): every round inserts
# 10 rows, changes the text of 5 (not HOT: the text is indexed), bumps n on 5 (HOT) and deletes 5.
# They run for 20 s and until the builds are done. Deletes reach only ids up to 20001, and the text
# changes start above it, so the rows above 20001 and the first round's changed rows outlive any
# number of rounds: every one of the 50 queries below matches rows however fast the writers run
# (with deletes over every id, a writer past about 2975 rounds left c74 matching nothing).
my @writers;
for my $i (0 .. 1)
{
	my $s = $node->background_psql('postgres');
	$s->query_until(qr/go/, qq{\\echo go
DO \$\$
DECLARE t0 timestamptz := clock_timestamp(); r int := 0;
BEGIN
	WHILE clock_timestamp() < t0 + interval '20 s' OR NOT EXISTS (SELECT FROM writers_stop) LOOP
		INSERT INTO d (id, body) SELECT 1000000 * ($i + 1) + r * 10 + g, 'a' || (g % 5) || ' fresh s$i r' || r FROM generate_series(1, 10) g;
		UPDATE d SET body = body || ' upd$i' WHERE id IN (SELECT 2 * (((r * 5 + g) * 7 + 10000) % 14900) + $i + 2 FROM generate_series(1, 5) g);
		UPDATE d SET n = n + 1 WHERE id IN (SELECT 2 * ((r * 5 + g) * 11 % 14900) + $i + 2 FROM generate_series(1, 5) g);
		DELETE FROM d WHERE id IN (SELECT 2 * ((r * 5 + g) * 13 % 10000) + $i + 2 FROM generate_series(1, 5) g);
		COMMIT;
		r := r + 1;
		PERFORM pg_sleep(0.005);
	END LOOP;
	INSERT INTO writer_done VALUES ($i, r);
END \$\$;
});
	push @writers, $s;
}

# One build, its summary NOTICE captured (bitbm25.build_summary_min_duration = 0 reports every build),
# and the build session's own merge attempts: validate_index inserts through one IndexInfo and
# cleans up once, so the session makes at most one attempt (an upper bound; the data guard is the
# writers' merges and the twin comparisons below).
sub build
{
	my ($workers, $sql) = @_;
	my $written = q{SELECT count(*) FROM d WHERE id >= 1000000};
	my $before = $q->($written);
	my ($ret, $out, $err) = $node->psql('postgres',
		"SET bitbm25.build_summary_min_duration = 0;\nSET max_parallel_maintenance_workers = $workers;\n$sql;\nSELECT attempts FROM bitbm25.backend_merges();",
		on_error_die => 1);
	like($err, qr/NOTICE:  bitbm25 build: \d+ rows, \d+ segments, \d+ bytes, $workers workers, /, "$sql: $workers workers");
	cmp_ok($q->($written), '>', $before, "$sql: the writers committed rows while it ran");
	cmp_ok($out, '<=', 1, "$sql: the build session made at most one merge attempt, an upper bound ($out)");
}
build(0, "CREATE INDEX CONCURRENTLY d_serial ON d USING bitbm25 (body) WITH ($merging)");
build(2, 'REINDEX INDEX CONCURRENTLY d_serial');
build(2, "CREATE INDEX CONCURRENTLY d_par ON d USING bitbm25 (body) WITH ($merging, retired = true)");
build(0, 'REINDEX INDEX CONCURRENTLY d_par');
$q->('INSERT INTO writers_stop DEFAULT VALUES');    # (the writers stop only after this: they wrote through every build)
# each writer's counters, read in its own session once its loop has ended: the merges its flushing
# statements made while the builds ran
my @merged = map { $_->query_safe('SELECT merges FROM bitbm25.backend_merges()') } @writers;
$_->quit for @writers;
cmp_ok($merged[0] + $merged[1], '>=', 2, "the writers' sessions counted their merges during the builds (backend_merges: @merged)");
my ($rounds) = $q->(q{SELECT string_agg(rounds::text, ' ' ORDER BY session) FROM writer_done});
like($rounds, qr/^[1-9]\d* [1-9]\d*$/, "both writers finished ($rounds rounds)");

is($q->(q{SELECT string_agg(c.relname || ' ' || i.indisvalid || i.indisready, ', ' ORDER BY c.relname) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = 'd'::regclass AND c.relname <> 'd_pkey'}),
	'd_par truetrue, d_serial truetrue', 'both concurrent indexes are valid and ready, and no leftover copy');
$q->(q{SELECT bitbm25.verify('d_serial'); SELECT bitbm25.verify('d_par')});
$q->("CREATE INDEX d_fresh ON d USING bitbm25 (body) WITH ($with, retired = true)");

# 50 queries: each answer is the count and a digest of the matching ids in order
my @queries = (
	(map { "a$_" } 0 .. 4), (map { "b$_" } 0 .. 10), (map { 'c' . $_ * 37 } 0 .. 7), (map { 'w' . $_ * 101 } 0 .. 5),
	'fresh', 's0', 's1', 'upd0', 'upd1',
	(map { "a$_ b" . ($_ + 3) } 0 .. 4), (map { "a$_ OR c" . $_ * 11 } 0 .. 4), (map { "[b1, b2] AND NOT a$_" } 0 .. 4));
is(scalar @queries, 50, '50 queries');
my @indexes = ('d_serial', 'd_par', 'd_fresh');
sub answers
{
	my ($live) = @_;
	$q->(join('', map { "ALTER INDEX $_ SET (retired = " . ($_ eq $live ? 'false' : 'true') . ");\n" } @indexes));
	like($q->(qq{EXPLAIN (COSTS OFF) SELECT id FROM d WHERE body ==> 'a1'}), qr/Index: $live\b/, "only $live is live");
	return $q->(join("\n", map { qq{SELECT count(*) || ':' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM d WHERE body ==> '$_';} } @queries));
}
for my $when ('after the writes', 'after VACUUM')
{
	$q->('VACUUM d') if $when eq 'after VACUUM';
	my $fresh = answers('d_fresh');
	is(scalar(grep { /^[1-9]/ } split /\n/, $fresh), 50, "$when: every query matches rows in the fresh index");
	is(answers($_), $fresh, "$when: $_ answers the 50 queries as the fresh index does") for ('d_serial', 'd_par');
}
$q->(q{SELECT bitbm25.verify('d_serial'); SELECT bitbm25.verify('d_par')});

# Built while merging, each concurrent index answers as the merge-off index built after the writes
# does (both vacuumed now: the same rows are live in each). The builds have different histories
# (their statistics differ), so §4.3 promises the rows, not the scores: the score bits are compared
# where the two indexes' statistics report equal (I17).
my $answers = 'ARRAY[' . join(',', map { "'$_'" } @queries) . ']';
for my $idx ('d_serial', 'd_par')
{
	is($q->("SELECT bitbm25.test_twin_rows('$idx'::regclass, 'd_fresh'::regclass, $answers, false)"), 'ok', "$idx, built while merging: the merge-off index's rows, all of them");
	my $scored = $q->("SELECT bitbm25.test_twin_rows('$idx'::regclass, 'd_fresh'::regclass, $answers, true)");
	like($scored, qr/^(ok$|stats-differ: )/, "$idx: score bits equal wherever the statistics are (" . substr($scored, 0, 60) . ')');
}

# The switchover. A session prepares a statement against the live index first.
$q->(q{ALTER INDEX d_fresh SET (retired = true); ALTER INDEX d_par SET (retired = true); ALTER INDEX d_serial SET (retired = false)});
$q->(q{DROP INDEX CONCURRENTLY d_fresh; DROP INDEX CONCURRENTLY d_par});
my $want = $q->(q{SELECT count(*) FROM d WHERE body ==> 'a1 OR upd0'});
my $reader = $node->background_psql('postgres');
$reader->query_safe(q{PREPARE p AS SELECT count(*) FROM d WHERE body ==> 'a1 OR upd0'});
like($reader->query_safe('EXPLAIN (COSTS OFF) EXECUTE p'), qr/Index: d_serial\b/, 'before: the prepared statement uses the old index');
$q->("CREATE INDEX CONCURRENTLY d_new ON d USING bitbm25 (body) WITH ($merging, retired = true)");
like($q->(q{EXPLAIN (COSTS OFF) SELECT count(*) FROM d WHERE body ==> 'a1 OR upd0'}), qr/Index: d_serial\b/, 'the new index, built retired, is left out of planning');
$q->(q{BEGIN; ALTER INDEX d_new SET (retired = false); ALTER INDEX d_serial SET (retired = true); COMMIT;});
like($q->(q{EXPLAIN (COSTS OFF) SELECT count(*) FROM d WHERE body ==> 'a1 OR upd0'}), qr/Index: d_new\b/, 'after the flip, plans use the new index');
like($reader->query_safe('EXPLAIN (COSTS OFF) EXECUTE p'), qr/Index: d_new\b/, 'and the prepared statement is replanned onto it');
$q->('DROP INDEX CONCURRENTLY d_serial');
is($reader->query_safe('EXECUTE p'), $want, 'with the old index dropped, the prepared statement answers as before');
$reader->quit;
is($q->(q{SELECT string_agg(c.relname, ', ') FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = 'd'::regclass AND c.relname <> 'd_pkey'}), 'd_new', 'only the new index is left');
$q->(q{SELECT bitbm25.verify('d_new')});
$node->stop;
done_testing();
