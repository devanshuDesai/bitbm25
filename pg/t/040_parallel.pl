# Parallel scans and builds (Task B6, spec §3): (a) parallel scans answer as serial ones under the same
# snapshot while sessions insert and VACUUM runs; (b) every participant reads the view the leader
# wrote; (c) crashes in a parallel build; (d) the build's restart under CREATE INDEX CONCURRENTLY;
# (e) a parallel build that meets broken HOT chains. Every table has parallel_workers = 2, and each
# completed build's summary NOTICE reports the workers it launched.
use strict;
use warnings FATAL => 'all';
use Time::HiRes qw(time);
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('parallel');
$node->init;
$node->append_conf('postgresql.conf', qq{autovacuum = off
shared_preload_libraries = 'injection_points'
max_worker_processes = 16
max_parallel_workers = 8
maintenance_work_mem = '96MB'
});
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
my $with = q{tokenizer = 'whitespace', max_mutable_segment_size = 131072};
# three words of w0–w99 for row number `$g` (an SQL expression)
my $words = sub { my ($g) = @_; "'w' || ($g) % 100 || ' w' || ($g) * 7 % 100 || ' w' || ($g) * 13 % 100" };
# parallel plans wherever the planner may: 4 workers, no setup or tuple cost
my $parallel = q{SET max_parallel_workers_per_gather = 4; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0;
SET min_parallel_table_scan_size = 0; SET bitbm25.max_parallel_workers = 4; SET bitbm25.parallel_min_matches = 0;};
$q->('CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points');

# A build, which must report `$workers` launched workers in its summary NOTICE.
sub build
{
	my ($workers, $sql) = @_;
	my ($ret, $out, $err) = $node->psql('postgres', "SET bitbm25.build_summary_min_duration = 0;\n$sql;", on_error_die => 1);
	like($err, qr/NOTICE:  bitbm25 build: \d+ rows, \d+ segments, \d+ bytes, $workers workers, /, "$sql: $workers workers");
}
my $segments = sub { $q->("SELECT bitbm25.test_segments('$_[0]'::regclass)") };
my $generation = sub { $q->("SELECT bitbm25.test_generation('$_[0]'::regclass)") };

# ---- (a) parallel scans under writers and VACUUM ----
$q->(qq{
	CREATE TABLE p (id int PRIMARY KEY, body text, note text) WITH (parallel_workers = 2);
	INSERT INTO p SELECT g, @{[ $words->('g') ]}, CASE WHEN g % 50 = 0 THEN 'x' END FROM generate_series(1, 30000) g;
	ANALYZE p;
	CREATE TABLE writers_stop ();
	CREATE TABLE writer_done (session int, rounds int);
	CREATE TABLE vacuums (n int);
});
build(2, "CREATE INDEX p_idx ON p USING bitbm25 (body) WITH ($with, target_segment_count = 8)");
is($segments->('p_idx'), 8, 'p_idx has 8 segments');
my $g0 = $generation->('p_idx');

# count(*) with parallel plans allowed, on a table no VACUUM has visited (no page all-visible): the
# count scan is kept beside the partial paths (B2) and wins; it counts as the serial plan does
is($q->(q{SELECT relallvisible FROM pg_class WHERE relname = 'p'}), '0', '(a) no page of p is all-visible');
my $count = q{SELECT count(*) FROM p WHERE body ==> 'w1 OR w2'};
my $count_plan = $q->("$parallel EXPLAIN (COSTS OFF) $count");
like($count_plan, qr/Custom Scan \(bitbm25 count\)/, '(a) count(*) takes the count scan');
unlike($count_plan, qr/Parallel|Gather/, '(a) with no parallel node');
is($q->("$parallel $count"), $q->("SET max_parallel_workers_per_gather = 0; $count"), '(a) and counts as the serial plan does');

# Two writers insert 20 rows a round (one with note 'x') for 30 s and until told to stop; a third
# session runs VACUUM (flushes and merges) every 0.2 s until then.
my @background;
for my $i (0 .. 1)
{
	my $s = $node->background_psql('postgres');
	$s->query_until(qr/go/, qq{\\echo go
DO \$\$
DECLARE t0 timestamptz := clock_timestamp(); r int := 0;
BEGIN
	WHILE clock_timestamp() < t0 + interval '30 s' OR NOT EXISTS (SELECT FROM writers_stop) LOOP
		INSERT INTO p SELECT 1000000 * ($i + 1) + r * 20 + g, @{[ $words->('r * 20 + g') ]}, CASE WHEN g = 1 THEN 'x' END FROM generate_series(1, 20) g;
		COMMIT;
		r := r + 1;
		PERFORM pg_sleep(0.01);
	END LOOP;
	INSERT INTO writer_done VALUES ($i, r);
END \$\$;
});
	push @background, $s;
}
# (psql reads the loop from a file: 2,000 rounds sent on its stdin keep IPC::Run's pump busy)
my $vacuum_loop = PostgreSQL::Test::Utils::tempdir() . '/vacuum.sql';
PostgreSQL::Test::Utils::append_to_file($vacuum_loop, q{SELECT EXISTS (SELECT FROM writers_stop) AS stop \gset
\if :stop
\else
VACUUM p;
INSERT INTO vacuums VALUES (1);
SELECT pg_sleep(0.2);
\endif
} x 2000);
my $vacuum = $node->background_psql('postgres');
$vacuum->query_until(qr/go/, "\\echo go\n\\i $vacuum_loop\n");

# One REPEATABLE READ transaction per query: the answer (count and digest of the ids) with 4
# workers planned, its EXPLAIN ANALYZE, and the answer with none.
my @shapes = (
	"SELECT id FROM p WHERE body ==> '%s'",
	"SELECT id FROM (SELECT id FROM p WHERE body ==> '%s' ORDER BY bitbm25.score(ctid) DESC LIMIT 100000) x",
	"SELECT id FROM p WHERE body ==> '%s' OR note = 'x'");
my @texts = ((map { "w$_" } 0 .. 9), (map { "w$_ OR w" . ($_ * 7 + 3) % 100 } 0 .. 9), (map { "w$_ w" . $_ * 7 % 100 } 1 .. 5));
my ($runs, @wrong, @serial_plans, @no_workers) = (0);
my $t0 = time;
while (time - $t0 < 30)
{
	for my $text (@texts)
	{
		for my $shape (@shapes)
		{
			my $sql = sprintf($shape, $text);
			my $digest = "SELECT count(*) || ':' || coalesce(md5(string_agg(id::text, ',' ORDER BY id)), '') FROM ($sql) y";
			my @out = split /\n/, $q->(qq{BEGIN ISOLATION LEVEL REPEATABLE READ;
$parallel
$digest;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) $digest;
SET max_parallel_workers_per_gather = 0;
$digest;
COMMIT;});
			my $plan = join("\n", @out[1 .. $#out - 1]);
			push @wrong, "$sql: $out[0] against $out[-1]" if $out[0] ne $out[-1];
			push @serial_plans, $sql if $plan !~ /Parallel Custom Scan \(bitbm25\)/;
			push @no_workers, $sql if $plan !~ /Workers Launched: [1-9]/;
			$runs++;
		}
		last if time - $t0 >= 30;
	}
}
$q->('INSERT INTO writers_stop DEFAULT VALUES');
$_->quit for @background;
$vacuum->query_until(qr/vacuum-done/, "\\echo vacuum-done\n");
$vacuum->quit;
cmp_ok($runs, '>=', 3 * @shapes, "(a) $runs parallel answers compared");
is(join('; ', @wrong), '', '(a) every parallel answer is the serial one under its snapshot');
is(join('; ', @serial_plans), '', '(a) every query planned a parallel bitbm25 scan');
is(join('; ', @no_workers), '', '(a) and launched workers');
like($q->(q{SELECT string_agg(rounds::text, ' ' ORDER BY session) FROM writer_done}), qr/^[1-9]\d* [1-9]\d*$/, '(a) both writers inserted meanwhile');
cmp_ok($q->('SELECT count(*) FROM vacuums'), '>', 0, '(a) and VACUUM ran');
cmp_ok($generation->('p_idx'), '>', $g0, '(a) the index changed under the queries');
$q->(q{SELECT bitbm25.verify('p_idx')});

# ---- (b) parallel_view_is_leaders ----
# The leader waits at bitbm25-parallel-after-dsm, its view written to the DSA; meanwhile a flush, a
# merge and a row with a new jsonb key (a new descriptor) commit. The query, with a leaf on that key
# and pending rows, answers from the view it wrote: no participant opens a newer one (whose term the
# leader's statistics lack: stats-missing-term).
$q->(qq{
	CREATE TABLE j (id int PRIMARY KEY, body text, doc jsonb) WITH (parallel_workers = 2);
	INSERT INTO j SELECT g, @{[ $words->('g') ]}, jsonb_build_object('a', 'w' || g % 10) FROM generate_series(1, 20000) g;
	ANALYZE j;
});
build(2, "CREATE INDEX j_idx ON j USING bitbm25 (body, doc) WITH ($with, target_segment_count = 4)");
$q->(qq{INSERT INTO j SELECT g, @{[ $words->('g') ]}, jsonb_build_object('a', 'w' || g % 10) FROM generate_series(20001, 20300) g});
cmp_ok($q->(q{SELECT bitbm25.test_pending_rows('j_idx'::regclass)}), '>', 0, '(b) j_idx has pending rows');
my $next = 30000;
sub paused_query
{
	my ($statement, $key) = @_;
	my $point = 'bitbm25-parallel-after-dsm';
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait');\n$parallel");
	$s->query_until(qr/started/, "\\echo started\n$statement;\n");
	$node->wait_for_event('client backend', $point);
	my ($segs, $gen) = ($segments->('j_idx'), $generation->('j_idx'));
	$q->(qq{INSERT INTO j SELECT g, repeat(@{[ $words->('g') ]} || ' ', 8), NULL FROM generate_series($next + 1, $next + 4000) g});
	cmp_ok($segments->('j_idx'), '>', $segs, "(b) $key: a flush committed while the leader waited");
	$segs = $segments->('j_idx');
	$q->('VACUUM j');
	cmp_ok($segments->('j_idx'), '<', $segs, "(b) $key: and a merge");
	$q->(qq{INSERT INTO j VALUES ($next + 5000, 'w1 w2', '{"$key": "w1"}')});
	cmp_ok($generation->('j_idx'), '>', $gen, "(b) $key: and the descriptor with the new key");
	$next += 10000;
	$q->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')");
	my $out = $s->query_until(qr/finished/, "\\echo finished\n");
	my $err = $s->{stderr};
	$s->quit;
	$out =~ s/\s*finished\s*//;
	return ($out, $err);
}
# (OFFSET 0 keeps the scored scan out of the aggregate's level, where it gets no partial path)
my $leaf = sub { "SELECT id, bitbm25.score(ctid) FROM j WHERE body ==> 'w1' OR doc->>'$_[0]' ==> 'w1' OFFSET 0" };
my $digest = sub { "SELECT count(*) || ':' || md5(string_agg(y::text, ',' ORDER BY y::text)) FROM (@{[ $leaf->($_[0]) ]}) y" };
like($q->("$parallel EXPLAIN (COSTS OFF) " . $digest->('fresh1')), qr/Parallel Custom Scan \(bitbm25\)/, '(b) the query plans a parallel scan');
my ($plan, $err) = paused_query('EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) ' . $digest->('fresh1'), 'fresh1');
like($plan, qr/Workers Launched: [1-9]/, '(b) workers took part');
unlike($err, qr/ERROR|stats-missing-term/, '(b) with no error');
my $want = $q->('SET max_parallel_workers_per_gather = 0; ' . $digest->('fresh2'));
my ($got, $err2) = paused_query($digest->('fresh2'), 'fresh2');
is($got, $want, '(b) the parallel answer is the one of the view the leader wrote');
unlike($err2, qr/ERROR|stats-missing-term/, '(b) with no error');
$q->(q{SELECT bitbm25.verify('j_idx')});

# ---- (c) crashes in a parallel build ----
$q->(qq{
	CREATE TABLE c (id int PRIMARY KEY, body text, doc jsonb) WITH (parallel_workers = 2);
	INSERT INTO c SELECT g, @{[ $words->('g') ]}, jsonb_build_object('a', 'w' || g % 10) FROM generate_series(1, 20000) g;
	ANALYZE c;
});
my $create = "c_idx ON c USING bitbm25 (body, doc) WITH ($with)";
# The build `CREATE INDEX $how $create` waits at `$point`; with `$restart`, first at the point after its
# pre-pass, where a row with a new jsonb key commits (so the build restarts). Then the server crashes.
sub crash
{
	my ($how, $point, $restart) = @_;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->query_safe('SELECT injection_points_set_local()');
	$s->query_safe("SELECT injection_points_attach('bitbm25-parallel-build-after-prepass', 'wait')") if $restart;
	$s->query_safe("SELECT injection_points_attach('$point', 'wait')");
	$s->query_until(qr/started/, "\\echo started\nCREATE INDEX $how $create;\n");
	if ($restart)
	{
		$node->wait_for_event('client backend', 'bitbm25-parallel-build-after-prepass');
		$q->(qq{INSERT INTO c VALUES ($next, 'w1', '{"k$next": "w1"}')});
		$next++;
		$q->(q{SELECT injection_points_detach('bitbm25-parallel-build-after-prepass'); SELECT injection_points_wakeup('bitbm25-parallel-build-after-prepass')});
	}
	$node->wait_for_event('client backend', $point);
	$node->stop('immediate');
	eval { $s->quit };
	$node->start;
}
sub whole
{
	my ($what) = @_;
	$q->(q{SELECT bitbm25.verify('c_idx')});
	my $bad = join('; ', grep { $_ ne 'ok' } map { $q->("SELECT bitbm25.test_check('c_idx'::regclass, '$_')") } ('w1', 'w2 OR w3', 'w4 w28', 'w99'));
	is($bad, '', "$what: the rebuilt index answers exactly");
}
for my $case (['bitbm25-parallel-build-before-publish', 0], ['bitbm25-parallel-build-restart', 1])
{
	my ($point, $restart) = @$case;
	# a plain build holds ShareLock from its pre-pass to its end: no row can bring a new path, so
	# its restart is reached only concurrently
	if (!$restart)
	{
		crash('', $point, 0);
		is($q->(q{SELECT count(*) FROM pg_class WHERE relname = 'c_idx'}), '0', "(c) CREATE INDEX, crash at $point: no index after recovery");
	}
	crash('CONCURRENTLY', $point, $restart);
	is($q->(q{SELECT indisvalid FROM pg_index WHERE indexrelid = 'c_idx'::regclass}), 'f', "(c) CREATE INDEX CONCURRENTLY, crash at $point: left invalid");
	$q->('DROP INDEX c_idx');
	build(2, "CREATE INDEX $create");
	whole("(c) after the crash at $point");
	$q->('DROP INDEX c_idx');
}
build(2, "CREATE INDEX CONCURRENTLY c_idx ON c USING bitbm25 (body, doc) WITH ($with)");
whole('(c) a concurrent build with no crash');

# ---- (d) the restart under CREATE INDEX CONCURRENTLY ----
$q->(qq{
	CREATE TABLE r (id int PRIMARY KEY, body text, doc jsonb) WITH (parallel_workers = 2);
	INSERT INTO r SELECT g, @{[ $words->('g') ]}, jsonb_build_object('a', 'w' || g % 10) FROM generate_series(1, 20000) g;
	ANALYZE r;
});
my $log = -s $node->logfile;
my $s = $node->background_psql('postgres', on_error_stop => 0);
$s->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-parallel-build-after-prepass', 'wait')});
$s->query_until(qr/started/, "\\echo started\nSET bitbm25.build_summary_min_duration = 0;\nCREATE INDEX CONCURRENTLY r_idx ON r USING bitbm25 (body, doc) WITH ($with);\n");
$node->wait_for_event('client backend', 'bitbm25-parallel-build-after-prepass');
$q->(q{INSERT INTO r VALUES (30001, 'w1 w2', '{"fresh": "w1 w3"}')});
$q->(q{SELECT injection_points_detach('bitbm25-parallel-build-after-prepass'); SELECT injection_points_wakeup('bitbm25-parallel-build-after-prepass')});
$s->query_until(qr/finished/, "\\echo finished\n");
my $notice = $s->{stderr};
$s->quit;
unlike($notice, qr/ERROR/, '(d) the build finished');
like($notice, qr/NOTICE:  bitbm25 build: \d+ rows, \d+ segments, \d+ bytes, 0 workers, /, '(d) its second, serial run reports no workers');
ok($node->log_contains(qr/parallel-build-restarted: .*fresh/, $log), '(d) parallel-build-restarted in the server log, naming the new path');
is($q->(q{SELECT indisvalid FROM pg_index WHERE indexrelid = 'r_idx'::regclass}), 't', '(d) the index is valid');
$q->(q{SELECT bitbm25.verify('r_idx')});
build(0, "SET max_parallel_maintenance_workers = 0; CREATE INDEX r_serial ON r USING bitbm25 (body, doc) WITH ($with, retired = true)");
my @rq = (
	(map { "body ==> 'w$_'" } 0 .. 9), (map { "body ==> 'w$_ OR w" . ($_ * 7 + 3) % 100 . "'" } 0 .. 9),
	(map { "doc->>'a' ==> 'w$_'" } 0 .. 7), q{doc->>'fresh' ==> 'w1'}, q{doc->>'fresh' ==> 'w3' OR body ==> 'w2'});
is(scalar @rq, 30, '(d) 30 queries');
sub r_answers
{
	my ($live, $retired) = @_;
	$q->("ALTER INDEX $live SET (retired = false); ALTER INDEX $retired SET (retired = true)");
	like($q->(qq{EXPLAIN (COSTS OFF) SELECT id FROM r WHERE body ==> 'w1'}), qr/Index: $live\b/, "(d) only $live is live");
	return $q->(join("\n", map { qq{SELECT count(*) || ':' || coalesce(md5(string_agg(id || ' ' || bitbm25.score(ctid), ',' ORDER BY id)), '') FROM r WHERE $_;} } @rq));
}
my $serial = r_answers('r_serial', 'r_idx');
like($serial, qr/^[1-9]/m, '(d) the serial build answers');
is(r_answers('r_idx', 'r_serial'), $serial, '(d) the restarted build answers the 30 queries as a serial build does');

# ---- (e) broken HOT chains ----
# A REPEATABLE READ session's snapshot keeps the HOT-updated rows' old versions; a parallel build of
# an index on the updated column meets those broken chains, so the index is usable only by
# transactions newer than it (indcheckxmin), and the old session plans with the old index.
$q->(qq{
	CREATE TABLE e (id int PRIMARY KEY, body text, x int) WITH (parallel_workers = 2, fillfactor = 50);
	INSERT INTO e SELECT g, @{[ $words->('g') ]}, 0 FROM generate_series(1, 20000) g;
	ANALYZE e;
});
build(2, "CREATE INDEX old_idx ON e USING bitbm25 (body) WITH ($with)");
my $old = $node->background_psql('postgres');
$old->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
my $eq = q{SELECT count(*) || ':' || md5(string_agg(id || ' ' || bitbm25.score(ctid), ',' ORDER BY id)) FROM e WHERE body ==> 'w1 OR w2'};
my $before = $old->query_safe($eq);
cmp_ok($q->(q{BEGIN; UPDATE e SET x = x + 1 WHERE id % 3 = 0; SELECT pg_stat_get_xact_tuples_hot_updated('e'::regclass); COMMIT;}), '>', 0, '(e) the updates were HOT');
build(2, "CREATE INDEX new_idx ON e USING bitbm25 (body, x) WITH ($with)");
is($q->(q{SELECT indcheckxmin FROM pg_index WHERE indexrelid = 'new_idx'::regclass}), 't', '(e) the parallel build set indcheckxmin');
like($old->query_safe("EXPLAIN (COSTS OFF) $eq"), qr/Index: old_idx\b/, '(e) the old session plans with old_idx');
is($old->query_safe($eq), $before, '(e) and answers as before');
$old->query_safe('COMMIT');
$old->quit;
$q->(q{SELECT bitbm25.verify('new_idx')});

$node->stop;
done_testing();
