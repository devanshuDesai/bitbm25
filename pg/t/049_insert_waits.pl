# Inserters poll for the structure lock (write-path spec §4.3; plan Task 8, R29, I15, I23): no
# INSERT waits in Postgres's lock queue on a lock of the extension's that a VACUUM holds, so none
# has the deadlock check cancel an autovacuum worker, and a waiting INSERT has no place in a queue.
# (a) an autovacuum worker parked in ambulkdelete, holding the structure lock (deadlock_timeout
#     20 ms), and a fresh session inserting past four times max_mutable_segment_size: no
#     "canceling autovacuum task" is logged, pg_stat_activity shows the INSERT on
#     Bitbm25StructureLock, and after the wakeup the worker finishes its VACUUM and the INSERT
#     returns, the list flushed exactly once (bitbm25.trace_swaps) and its rows found;
# (c) while (a)'s INSERT polls: a cancel ends another waiting INSERT at once (57014),
#     statement_timeout ends one, and lock_timeout doesn't end one before the wakeup; the waits a
#     cancel and a timeout ended still count, and only the row inserted under lock_timeout is found;
# (b) as (a), an INSERT that brings a new jsonb path (descriptor::extend): the path is published
#     after the wakeup;
# (f) vacuum.spec's last permutation, moved here (I15: the isolation tester can't see a polling
#     wait): an insert past four times the limit while a VACUUM's ambulkdelete holds the lock;
# (h) flush.spec's permutation, moved here for the same reason: an insert past four times the
#     limit while another inserter's flush holds the lock;
# (g) no queue position (I23): a holder that releases the lock and takes it back three times (1 ms
#     holds), once the waiting INSERT polls every 10 ms, keeps it from the INSERT: the INSERT takes
#     it only after the last release, waiting once. A poll can land between a release and the
#     holder's next take, so of 5 such events most must lose (a queued waiter wins every one);
# (e) the backoff, uncontended (R29): the holder released t ms after the INSERT is seen waiting,
#     t in {5, 50, 500}, 20 times each; the INSERT's overshoot (its return - the release - its
#     flush) has a median within the sleep it was in, min(10, t + 1) ms, plus 5 ms of scheduling.
#     A check of the sleep schedule, not a latency guarantee; its maximum is reported. The cadence
#     apart (I15.7): the median wait per poll is at most 10 ms plus 5 ms. A lock taken at once is
#     no wait.
# (d) the publication wait (write-path Task 10, R4): an inserter's merge, its claims made, parks at
#     -before-lock; an autovacuum worker's cleanup flush parks holding the structure lock; the merge
#     is woken and polls for the lock (pg_stat_activity: Bitbm25StructureLock, no autovacuum task
#     cancelled), then publishes once the worker lets go, counted in publication_waits (measure_waits'
#     and backend_merges', which every build counts: fix 4) and publish_wait_ms. The same with pg_cancel_backend during the wait: the attempt is abandoned
#     and interrupted (publish_busy unchanged), its pages released;
# (i) publication gives up (R4, M7): with the lock held by a driver's holder past the bound, the
#     merge polls exactly 16 times, ends publish_busy with its claims released and no swap, and a
#     VACUUM queued on its merge lock gets it at once, while the holder still holds the lock;
# (j) a fresh backend's first wait is named (RC-M1): its first statement flushes and merges, and its
#     publication wait shows Bitbm25StructureLock; apart, the order of registration and hold-off.
# Every handshake sees the waiter on Bitbm25StructureLock in pg_stat_activity before it releases
# the holder (raising after 10 s). Every table sets vacuum_truncate = off: heap truncation's
# AccessExclusiveLock is Postgres's own and can still queue an INSERT (README).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use Time::HiRes qw(time usleep);
use JSON::PP;

my $node = PostgreSQL::Test::Cluster->new('insert_waits');
$node->init;
$node->append_conf('postgresql.conf', "shared_preload_libraries = 'injection_points'\nautovacuum = off\nautovacuum_naptime = '1s'\ndeadlock_timeout = '20ms'\nbitbm25.trace_swaps = on");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
my $limit = 131072;
my $opts = "max_mutable_segment_size = $limit, pending_analyzed = false";
my $tbl = 'vacuum_truncate = off, autovacuum_enabled = off, autovacuum_vacuum_threshold = 0, autovacuum_vacuum_scale_factor = 0, '
  . 'autovacuum_vacuum_insert_threshold = -1, autovacuum_analyze_threshold = 1000000000';
$q->(qq{
	CREATE EXTENSION pg_bitbm25;
	CREATE EXTENSION injection_points;
	CREATE TABLE t (id int, body text) WITH ($tbl);
	INSERT INTO t SELECT g, 'w' || g % 10 FROM generate_series(1, 200) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH ($opts);
	CREATE TABLE tj (id int, body text, doc jsonb) WITH ($tbl);
	INSERT INTO tj SELECT g, 'w' || g % 10, jsonb_build_object('a', 'v' || g % 10) FROM generate_series(1, 200) g;
	CREATE INDEX tj_idx ON tj USING bitbm25 (body, doc) WITH ($opts);
	-- true once backend `waiter` shows wait event `ev`, false after `secs`
	CREATE FUNCTION seen_waiting(waiter int, ev text, secs float8 DEFAULT 10) RETURNS bool LANGUAGE plpgsql AS \$\$
	DECLARE deadline timestamptz := clock_timestamp() + make_interval(secs => secs);
	BEGIN
		LOOP
			PERFORM pg_stat_clear_snapshot();
			IF EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = waiter AND wait_event = ev) THEN RETURN true; END IF;
			IF clock_timestamp() > deadline THEN RETURN false; END IF;
			PERFORM pg_sleep(0.001);
		END LOOP;
	END \$\$;
	-- waits until backend `waiter` waits for an advisory lock (raising after 10 s)
	CREATE FUNCTION await_advisory(waiter int) RETURNS void LANGUAGE plpgsql AS \$\$
	DECLARE deadline timestamptz := clock_timestamp() + interval '10 s';
	BEGIN
		WHILE NOT EXISTS (SELECT 1 FROM pg_locks WHERE pid = waiter AND locktype = 'advisory' AND NOT granted) LOOP
			IF clock_timestamp() > deadline THEN RAISE EXCEPTION 'backend % never waited for its advisory lock', waiter; END IF;
			PERFORM pg_sleep(0.001);
		END LOOP;
	END \$\$;
	-- the handshake (R29): backend `waiter` seen on Bitbm25StructureLock (raising after 10 s), then
	-- `t` ms, then the advisory lock `k` released (the holder's signal)
	CREATE FUNCTION drive(waiter int, k int8, t float8) RETURNS void LANGUAGE plpgsql AS \$\$
	BEGIN
		IF NOT seen_waiting(waiter, 'Bitbm25StructureLock') THEN
			RAISE EXCEPTION 'backend % never waited on Bitbm25StructureLock', waiter;
		END IF;
		PERFORM pg_sleep(t / 1000.0);
		PERFORM pg_advisory_unlock(k);
	END \$\$;
	-- measure_hold_structure_lock's first release, and the time just after its last one
	CREATE FUNCTION hold(idx regclass, k int8, re int4, OUT first_release float8, OUT last_release float8) LANGUAGE plpgsql AS \$\$
	BEGIN
		first_release := bitbm25.measure_hold_structure_lock(idx, k, re);
		last_release := extract(epoch FROM clock_timestamp());
	END \$\$;
	-- one row of `bytes` bytes inserted into `tbl`, and the time its INSERT returned
	CREATE FUNCTION big_insert(tbl regclass, n int, bytes int) RETURNS float8 LANGUAGE plpgsql AS \$\$
	BEGIN
		EXECUTE format('INSERT INTO %s (id, body) VALUES (\$1, bitbm25.test_entropy_text(\$1, \$2))', tbl) USING n, bytes;
		RETURN extract(epoch FROM clock_timestamp());
	END \$\$;
});
my $watch = $node->background_psql('postgres');
$watch->set_query_timer_restart();
my $seen = sub { my ($pid, $secs) = @_; $watch->query_safe("SELECT seen_waiting($pid, 'Bitbm25StructureLock', " . ($secs // 10) . ')') eq 't' };
my $session = sub {
	my ($timeout) = @_;
	my $s = $node->background_psql('postgres', on_error_stop => 0, defined $timeout ? (timeout => $timeout) : ());
	$s->set_query_timer_restart();
	$s->query_safe('\set VERBOSITY verbose');
	return ($s, $s->query_safe('SELECT pg_backend_pid()'));
};
my $start = sub { my ($s, $sql) = @_; $s->query_until(qr/started/, "\\echo started\n$sql;\n") };
# the statement started last ends: its output and its stderr (the session's errors so far)
my $finish = sub {
	my ($s) = @_;
	my $out = $s->query(q{SELECT 'finished'});
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return ($out, $err);
};
my $cancels = sub { $node->log_contains(qr/canceling autovacuum task/, $_[0]) };
my $vacuums = sub { $q->("SELECT autovacuum_count FROM pg_stat_user_tables WHERE relname = '$_[0]'") };
my $point = 'bitbm25-bulkdelete-after-flush';
# an autovacuum worker of `$table` parked at $point, holding its index's structure lock (the table
# is enabled for autovacuum before, and disabled only once no worker runs: ALTER TABLE waiting for
# a worker's lock would cancel it)
my $park_autovacuum = sub {
	my ($table) = @_;
	$q->("ALTER TABLE $table SET (autovacuum_enabled = on); SELECT injection_points_attach('$point', 'wait')");
	$q->(q{ALTER SYSTEM SET autovacuum = on; SELECT pg_reload_conf()});
	$node->wait_for_event('autovacuum worker', $point);
	$q->(q{ALTER SYSTEM SET autovacuum = off; SELECT pg_reload_conf()});
	$q->("SELECT injection_points_detach('$point')");
};
my $unpark = sub {
	my ($table) = @_;
	$node->poll_query_until('postgres', q{SELECT count(*) = 0 FROM pg_stat_activity WHERE backend_type = 'autovacuum worker'}) or die 'an autovacuum worker still runs';
	$q->("ALTER TABLE $table SET (autovacuum_enabled = off)");
};
# no cancel logged since `$log` for 2 s (bounded: one appears within deadlock_timeout of a queued
# INSERT); and when backend `$pid` was first seen on Bitbm25StructureLock meanwhile (s from now)
my $no_cancel_for_2s = sub {
	my ($log, $pid) = @_;
	my ($from, $first) = (time, undef);
	while (time < $from + 2)
	{
		return (0, $first) if $cancels->($log);
		$first //= time - $from if $seen->($pid, 0.02);
		usleep(10_000);
	}
	return (!$cancels->($log), $first);
};
my $poll = sub {
	my ($sql, $secs) = @_;
	my $until = time + $secs;
	while (time < $until)
	{
		return 1 if $q->($sql) eq 't';
		usleep(50_000);
	}
	return 0;
};
my $waits = sub { [split /\|/, $_[0]->query_safe(q{SELECT waits, wait_us, flushes, flush_us, polls, threshold_waits, extend_waits FROM bitbm25.measure_waits()})] };

# ---- (a) and (c): the 4x wait behind an autovacuum worker ----
{
	$q->('DELETE FROM t WHERE id <= 20');
	my ($before, $log) = ($vacuums->('t'), -s $node->logfile);
	$park_autovacuum->('t');
	my ($a, $apid) = $session->();
	is($a->query_safe(q{SELECT bitbm25.backend_flushes()}), '0', '(a) the INSERT\'s session is fresh');
	# 299 rows of 1.2 kB, under four times the limit (524,288 bytes) together, then one of 200 kB past
	# it: the INSERT waits at its last row and appends nothing after its wait (so whoever takes the
	# lock first flushes every record there will be)
	$start->($a, q{INSERT INTO t SELECT 1000 + g, 'firstinserter ' || bitbm25.test_entropy_text(g, CASE WHEN g < 300 THEN 1200 ELSE 200000 END) FROM generate_series(1, 300) g});
	my ($quiet, $first) = $no_cancel_for_2s->($log, $apid);
	ok($quiet, '(a) no autovacuum is cancelled in the 2 s after the INSERT starts');
	note(defined $first ? sprintf('(a) the INSERT was first seen waiting %.3f s into those 2 s', $first) : '(a) the INSERT was not seen waiting in those 2 s');
	my $waiting = $seen->($apid);
	ok($waiting, '(a) pg_stat_activity shows the INSERT on Bitbm25StructureLock');
	SKIP: {
		skip 'the INSERT never waited on Bitbm25StructureLock', 29 unless $waiting;
		# type and event in one sample: the polling INSERT clears its wait event between WaitLatch
		# calls, so a second query read alone can land in that gap (CHECK17, Task 9 fix round 3)
		ok($poll->(qq{SELECT wait_event_type = 'Extension' AND wait_event = 'Bitbm25StructureLock' FROM pg_stat_activity WHERE pid = $apid}, 10), '(a) an Extension wait event');
		is($q->(q{SELECT count(*) FROM pg_locks WHERE NOT granted}), '0', '(a) and no lock in pg_locks is waited for');
		is($q->(q{SELECT string_agg(DISTINCT split_part(k, '+', 1), ',') FROM unnest(bitbm25.test_pending_kinds('t_idx'::regclass)) k}), 'raw', '(a) the list holds raw records (inline or overflow)');
		cmp_ok($q->(q{SELECT sum(length(b)) FROM unnest(bitbm25.test_pending_bodies('t_idx'::regclass)) b}), '>', 4 * $limit, '(a) past four times the limit');
		is($q->("SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'autovacuum worker' AND wait_event = '$point'"), '1', '(a) while the worker is parked');

		# (c) three more INSERTs wait while the list stays past four times the limit
		my ($l, $lpid) = $session->();
		$l->query_safe(q{SET lock_timeout = '10ms'});
		$start->($l, q{INSERT INTO t VALUES (2001, 'locktimeoutrow')});
		ok($seen->($lpid), '(c) an INSERT under lock_timeout = 10ms waits on Bitbm25StructureLock');
		my ($c, $cpid) = $session->(10);
		$start->($c, q{INSERT INTO t VALUES (2002, 'cancelledrow')});
		ok($seen->($cpid), '(c) another waits');
		my $t0 = time;
		$watch->query_safe("SELECT pg_cancel_backend($cpid)");
		my (undef, $cerr) = $finish->($c);
		my $took = time - $t0;
		like($cerr, qr/ERROR:  57014: canceling statement due to user request/, '(c) a cancel ends its wait (57014)');
		cmp_ok($took, '<', 1, "(c) within 1 s (${\ sprintf('%.3f', $took)} s)");
		is(join(' ', @{$waits->($c)}[0, 5]), '1 1', '(c) the wait the cancel ended still counts (measure_waits: waits, threshold_waits)');
		$c->quit;    # its 10 s timer runs on while it idles, and quit checks it
		# The timer must fire while the INSERT waits. It fires before the wait when the machine stalls
		# for longer than the timer first (t/051's early_timeout): the INSERT then ends on its timer
		# with no wait counted, never seen waiting. That try runs again in a new session with twice
		# the timer, four tries at most; a try in which it was seen waiting, or counted a wait, stands.
		# The SET and the INSERT are one request (psql's \;), one transaction, so the INSERT's error
		# rolls the SET back and the session's later statements run without the timer.
		my ($s, $spid, $timer, $serr);
		for my $try (1 .. 4)
		{
			$timer = 200 * 2**($try - 1);
			($s, $spid) = $session->(10);
			$t0 = time;
			$start->($s, qq{SET statement_timeout = '${timer}ms' \\; INSERT INTO t VALUES (2003, 'statementtimeoutrow')});
			my $sseen = $seen->($spid, $timer / 1000 + 1);
			(undef, $serr) = $finish->($s);
			$took = time - $t0;
			last if $sseen || $try == 4 || $serr !~ /57014: canceling statement due to statement timeout/ || $waits->($s)->[0] != 0;
			note("(c) try $try: the timer ($timer ms) fired before the INSERT waited; again with twice the timer");
			$s->quit;
		}
		like($serr, qr/ERROR:  57014: canceling statement due to statement timeout/, '(c) statement_timeout ends a wait');
		cmp_ok($took, '>=', $timer / 1000, "(c) once it has run $timer ms (${\ sprintf('%.3f', $took)} s)");
		is(join(' ', @{$waits->($s)}[0, 5]), '1 1', '(c) and that wait counts too');
		$s->quit;
		usleep(300_000);
		ok($seen->($lpid, 0.2), '(c) lock_timeout = 10ms has not ended the first wait 300 ms on');
		is($q->("SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'autovacuum worker' AND wait_event = '$point'"), '1', '(c) the worker is still parked');
		ok(!$cancels->($log), '(a, c) no autovacuum was cancelled meanwhile');

		my ($oid, $from) = ($q->(q{SELECT 't_idx'::regclass::oid}), -s $node->logfile);
		$node->psql('postgres', "SELECT injection_points_wakeup('$point')");
		ok($poll->("SELECT autovacuum_count > $before FROM pg_stat_user_tables WHERE relname = 't'", 60), '(a) after the wakeup the worker finishes its VACUUM');
		my ($aout, $aerr) = $finish->($a);
		is($aerr, '', '(a) the INSERT returns');
		my (undef, $lerr) = $finish->($l);
		is($lerr, '', '(c) and so does the INSERT under lock_timeout');
		my ($aw, $lw) = ($waits->($a), $waits->($l));
		is("$aw->[0] $aw->[5]", '1 1', '(a) the INSERT waited once, past four times the limit');
		is("$lw->[0] $lw->[5]", '1 1', '(c) and so did the one under lock_timeout');
		# whichever of the INSERTs and the worker's cleanup (which flushes the list too, under a
		# blocking take) took the lock first flushed every record, and the others found none to flush
		my @flushes = slurp_file($node->logfile, $from) =~ /bitbm25 swap: index=$oid .*? kind=flush who=(\w+)/g;
		like(join(',', @flushes), qr/^(?:inserter|vacuum)$/, '(a) after the wakeup the list was flushed exactly once, by an INSERT or the VACUUM (bitbm25.trace_swaps)');
		note('(a) flushed after the wakeup by: ' . join(',', @flushes));
		is($a->query_safe(q{SELECT bitbm25.backend_flushes()}) + $l->query_safe(q{SELECT bitbm25.backend_flushes()}), scalar(grep { $_ eq 'inserter' } @flushes),
			'(a) the INSERTs\' backend_flushes agree');
		is($q->(q{SELECT bitbm25.test_pending_rows('t_idx'::regclass)}), '0', '(a) leaving nothing pending');
		is($q->(q{SELECT count(*) FROM t WHERE body ==> 'firstinserter'}), '300', '(a) the INSERT\'s 300 rows are found');
		is($q->(q{SELECT string_agg(id::text, ',') FROM t WHERE body ==> 'locktimeoutrow'}), '2001', '(c) the row inserted under lock_timeout is found');
		is($q->(q{SELECT count(*) FROM t WHERE body ==> 'cancelledrow'}), '0', '(c) the cancelled row is not');
		is($q->(q{SELECT count(*) FROM t WHERE body ==> 'statementtimeoutrow'}), '0', '(c) nor the timed-out one');
		ok(!$cancels->($log), '(a) and no autovacuum was cancelled at all');
		$l->quit;
	}
	$a->quit;
	$node->psql('postgres', "SELECT injection_points_wakeup('$point')") unless $waiting;
	$unpark->('t');
}

# ---- (b): the extend wait behind an autovacuum worker ----
{
	$q->('DELETE FROM tj WHERE id <= 20');
	my $paths = sub { $q->(q{SELECT bitbm25.index_info('tj_idx'::regclass)->'json_paths'->>'count'}) };
	my ($before, $log, $p0) = ($vacuums->('tj'), -s $node->logfile, $paths->());
	$park_autovacuum->('tj');
	my ($b, $bpid) = $session->();
	$start->($b, q{INSERT INTO tj VALUES (5000, 'fresh', '{"fresh": "x"}')});
	my ($quiet, $first) = $no_cancel_for_2s->($log, $bpid);
	ok($quiet, '(b) no autovacuum is cancelled in the 2 s after an INSERT with a new jsonb path starts');
	note(defined $first ? sprintf('(b) the INSERT was first seen waiting %.3f s into those 2 s', $first) : '(b) the INSERT was not seen waiting in those 2 s');
	my $waiting = $seen->($bpid);
	ok($waiting, '(b) pg_stat_activity shows it on Bitbm25StructureLock');
	SKIP: {
		skip 'the INSERT never waited on Bitbm25StructureLock', 6 unless $waiting;
		is($paths->(), $p0, '(b) its path not yet published');
		$node->psql('postgres', "SELECT injection_points_wakeup('$point')");
		ok($poll->("SELECT autovacuum_count > $before FROM pg_stat_user_tables WHERE relname = 'tj'", 60), '(b) after the wakeup the worker finishes its VACUUM');
		my (undef, $berr) = $finish->($b);
		is($berr, '', '(b) the INSERT returns');
		is($paths->(), $p0 + 1, '(b) with its path published');
		is(join(' ', @{$waits->($b)}[0, 6]), '1 1', '(b) having waited once, to publish it');
		ok(!$cancels->($log), '(b) and no autovacuum was cancelled');
	}
	$b->quit;
	$node->psql('postgres', "SELECT injection_points_wakeup('$point')") unless $waiting;
	$unpark->('tj');
}

# ---- (f): vacuum.spec's last permutation ----
{
	$q->(qq{
		CREATE TABLE m (id int, body text) WITH (vacuum_truncate = off);
		INSERT INTO m SELECT g, 'apple ' || g FROM generate_series(1, 40) g;
		CREATE INDEX m_idx ON m USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = $limit, pending_analyzed = false);
		INSERT INTO m SELECT g, 'apple ' || g FROM generate_series(41, 90) g;
	});
	my ($s1) = $session->();
	$s1->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait')");
	$s1->query_safe('DELETE FROM m WHERE id <= 10');
	$start->($s1, 'VACUUM m');
	$node->wait_for_event('client backend', $point);
	my ($s2, $s2pid) = $session->();
	# 600 kB: over four times m_idx's limit, so this insert waits for the structure lock VACUUM holds
	$start->($s2, q{INSERT INTO m VALUES (101, 'apple ' || repeat('b ', 300000))});
	$seen->($s2pid) or die '(f) the insert never waited on Bitbm25StructureLock';
	is($q->(q{SELECT string_agg(DISTINCT split_part(k, '+', 1), ',') FROM unnest(bitbm25.test_pending_kinds('m_idx'::regclass)) k}), 'raw', '(f) the list holds a raw record');
	cmp_ok($q->(q{SELECT sum(length(b)) FROM unnest(bitbm25.test_pending_bodies('m_idx'::regclass)) b}), '>', 4 * $limit, '(f) past four times the limit');
	$q->("SELECT injection_points_wakeup('$point')");
	my (undef, $verr) = $finish->($s1);
	is($verr, '', '(f) the VACUUM completes');
	my (undef, $ierr) = $finish->($s2);
	is($ierr, '', '(f) the insert completes');
	is($q->(q{SELECT count(*), bool_or(id = 101) AS new_row, bool_or(id <= 10) AS dead_row FROM (SELECT id FROM m WHERE body ==> 'apple' OFFSET 0) x}),
		'81|t|f', '(f) the counts are vacuum.spec\'s: the new row found, the dead ones not');
	$_->quit for ($s1, $s2);
}

# ---- (h): flush.spec's permutation ----
{
	my $fpoint = 'bitbm25-flush-after-claim';
	$q->(qq{
		CREATE TABLE f (id int, body text) WITH (vacuum_truncate = off);
		CREATE INDEX f_idx ON f USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = $limit, pending_analyzed = false);
	});
	my ($s1) = $session->();
	$s1->query_safe(qq{SET deadlock_timeout = '100ms'; SELECT injection_points_set_local(); SELECT injection_points_attach('$fpoint', 'wait')});
	# 140 kB: over the limit, so this insert flushes, and pauses with the structure lock
	$start->($s1, q{INSERT INTO f VALUES (1, 'first ' || repeat('a ', 70000))});
	$node->wait_for_event('client backend', $fpoint);
	my ($s2, $s2pid) = $session->();
	$s2->query_safe(q{SET deadlock_timeout = '100ms'});
	# 460 kB more: over four times the limit, so this one waits for the lock
	$start->($s2, q{INSERT INTO f VALUES (2, 'second ' || repeat('b ', 230000))});
	$seen->($s2pid) or die '(h) the insert never waited on Bitbm25StructureLock';
	is($q->(q{SELECT string_agg(DISTINCT split_part(k, '+', 1), ',') FROM unnest(bitbm25.test_pending_kinds('f_idx'::regclass)) k}), 'raw', '(h) the list holds raw records');
	cmp_ok($q->(q{SELECT sum(length(b)) FROM unnest(bitbm25.test_pending_bodies('f_idx'::regclass)) b}), '>', 4 * $limit, '(h) past four times the limit, the first insert\'s record still among them');
	$q->("SELECT injection_points_wakeup('$fpoint')");
	my (undef, $err1) = $finish->($s1);
	is($err1, '', '(h) the flushing insert completes');
	my (undef, $err2) = $finish->($s2);
	is($err2, '', '(h) the waiting insert completes, never a deadlock');
	is($q->(q{SELECT count(*) FROM f WHERE body ==> 'first OR second'}), '2', '(h) both rows are found');
	is($s1->query_safe(q{SELECT bitbm25.backend_flushes()}) . ' ' . $s2->query_safe(q{SELECT bitbm25.backend_flushes()}), '1 1', '(h) each insert flushed once');
	is($q->(q{SELECT bitbm25.test_pending_rows('f_idx'::regclass) || '|' || bitbm25.test_generation('f_idx'::regclass)}), '0|4', '(h) nothing pending, at generation 4');
	$_->quit for ($s1, $s2);
}

# ---- (g) and (e): a holder released on a signal (measure_hold_structure_lock) ----
$q->(qq{CREATE TABLE te (id int, body text) WITH ($tbl); CREATE INDEX te_idx ON te USING bitbm25 (body) WITH ($opts)});
my ($d) = $session->();
my ($h, $hpid) = $session->();
my ($w, $wpid) = $session->();
my $k = 0;
# One event: the holder takes te_idx's structure lock and waits for the driver's advisory lock; a
# row of 560 kB (past four times the limit by itself) is inserted and waits; the driver sees it
# waiting, waits `$t` ms and releases the holder, which releases the lock and takes it back
# `$re` times. Returns the INSERT's return time, the holder's first and last release, and the
# INSERT's measure_waits deltas (waits, wait_us, flushes, flush_us, polls).
my $event = sub {
	my ($t, $re) = @_;
	$k++;
	$d->query_safe("SELECT pg_advisory_lock($k)");
	$start->($h, "SELECT first_release || ' ' || last_release FROM hold('te_idx'::regclass, $k, $re)");
	$watch->query_safe("SELECT await_advisory($hpid)");
	my $w0 = $waits->($w);
	$start->($w, "SELECT big_insert('te'::regclass, $k, 560000)");
	$d->query_safe("SELECT drive($wpid, $k, $t)");
	my ($hout, $herr) = $finish->($h);
	my ($wout, $werr) = $finish->($w);
	die "the holder failed: $herr" if $herr;
	die "the INSERT failed: $werr" if $werr;
	my ($first, $last) = $hout =~ /^([\d.]+) ([\d.]+)$/m or die "no release times in '$hout'";
	my ($ret) = $wout =~ /^([\d.]+)$/m or die "no return time in '$wout'";
	my $w1 = $waits->($w);
	return ($ret, $first, $last, map { $w1->[$_] - $w0->[$_] } 0 .. 4);
};

# a row past four times the limit with the lock free: taken at once, which is no wait
{
	my $w0 = $waits->($w);
	$w->query_safe("SELECT big_insert('te'::regclass, 0, 560000)");
	my $w1 = $waits->($w);
	is(join(' ', map { $w1->[$_] - $w0->[$_] } 0, 2, 4), '0 1 0', '(e) a lock taken at once is no wait: the INSERT flushed, waiting and polling for nothing');
}

# (g): released 30 ms after the INSERT is seen waiting, once its sleeps are 10 ms (1 + 2 + 4 + 8 ms
# before), so a poll lands in a gap between the holder's release and its next take (about 0.1 ms
# after the first release, a few us after the others) about one time in a hundred
{
	my ($once, $lost, @seen) = (0, 0);
	for (1 .. 5)
	{
		my ($ret, $first, $last, $nwaits, $wait_us, $nflushes) = $event->(30, 3);
		$once++ if $nwaits == 1 && $nflushes == 1;
		# lost every release: it completes after the holder's last release, and its wait (from its first
		# failed try to the lock taken) spans the reacquisitions; a waiter granted the lock at the
		# first release would have made the holder's next take wait for its flush
		$lost++ if $ret > $last && $wait_us / 1e6 >= $last - $first - 0.001;
		push @seen, sprintf('wait %.1f ms, reacquisitions %.1f ms', $wait_us / 1e3, ($last - $first) * 1e3);
	}
	is($once, 5, '(g) each INSERT waited once and flushed');
	cmp_ok($lost, '>=', 3, '(g) in most of 5 events the INSERT lost the lock at each of the holder\'s releases (no queue position)');
	note("(g) $lost of 5 lost every release: " . join('; ', @seen));
}

# (e)
for my $t (5, 50, 500)
{
	my (@over, @polls, @per_poll, @flush);
	for (1 .. 20)
	{
		my ($ret, $first, undef, $nwaits, $wait_us, $nflushes, $flush_us, $npolls) = $event->($t, 0);
		die "(e) expected one wait and one flush, got $nwaits and $nflushes" unless $nwaits == 1 && $nflushes == 1;
		push @over, ($ret - $first) * 1e3 - $flush_us / 1e3;
		push @polls, $npolls;
		push @per_poll, $wait_us / 1e3 / $npolls;
		push @flush, $flush_us / 1e3;
	}
	my @sorted = sort { $a <=> $b } @over;
	my $median = ($sorted[9] + $sorted[10]) / 2;
	my $bound = ($t + 1 < 10 ? $t + 1 : 10) + 5;
	cmp_ok($median, '<=', $bound, "(e) t = $t ms: the median overshoot is within the sleep's bound plus 5 ms");
	# the cadence (I15.7): a wait's sleeps are at most 10 ms each, plus scheduling
	my $per_poll = (sort { $a <=> $b } @per_poll)[10];
	cmp_ok($per_poll, '<=', 15, "(e) t = $t ms: a wait polls at least every 10 ms plus 5 ms (median wait per poll)");
	note(sprintf('(e) t = %d ms: overshoot median %.2f ms, max %.2f ms, min %.2f ms (bound %d ms); polls per wait %d..%d, median wait per poll %.2f ms; median flush %.0f ms',
		$t, $median, $sorted[-1], $sorted[0], $bound, (sort { $a <=> $b } @polls)[0, -1], $per_poll, (sort { $a <=> $b } @flush)[10]));
}
# ---- (d), (i) and (j): the inserter's merge publishes under the structure lock (R4) ----
# `$mfixture`: a table with an index that merges on insert, holding three segments, the autovacuum
# thresholds such that a worker comes for it after a row is inserted once it is enabled
my %nx;
my $unit = sub
{
	my ($t) = @_;
	my ($from, $to) = ($nx{$t}, $nx{$t} + 32);
	$nx{$t} = $to + 1;
	return "INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN 76000 ELSE 2000 END) FROM generate_series($from, $to) i";
};
my $mtables = 0;
my $mfixture = sub
{
	my $t = 'tm' . ++$mtables;
	$q->("CREATE TABLE $t (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off, autovacuum_vacuum_threshold = 1000000, autovacuum_vacuum_scale_factor = 100, autovacuum_vacuum_insert_threshold = 1, autovacuum_vacuum_insert_scale_factor = 0, autovacuum_analyze_threshold = 1000000000); CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH ($opts)");
	$nx{$t} = 1;
	$q->($unit->($t)) for 1 .. 3;
	$q->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)");
	return $t;
};
# a session of its own with injection points local to it, and the points it parks at
my $merging = sub
{
	my (@points) = @_;
	my ($s, $pid) = $session->();
	$s->query_safe('SELECT injection_points_set_local()');
	$s->query_safe("SELECT injection_points_attach('$_', 'wait')") for @points;
	return ($s, $pid);
};
# true once backend `$pid` shows wait event `$ev` (raising after 10 s, as the handshakes do)
my $parked = sub { my ($pid, $ev, $what) = @_; ok($watch->query_safe("SELECT seen_waiting($pid, '$ev', 10)") eq 't', "$what: parked at $ev (pg_stat_activity.wait_event)") or BAIL_OUT("$what: never parked at $ev") };
# the merge attempt's record, and its counters, as one JSON object each
my $json = sub { my ($s, $sql) = @_; JSON::PP::decode_json($s->query_safe("SELECT row_to_json(r)::text FROM ($sql) r")) };
my $last = sub { $json->($_[0], 'SELECT * FROM bitbm25.test_last_merge()') };
my $merges = sub { $json->($_[0], 'SELECT * FROM bitbm25.backend_merges()') };
my $pubwaits = sub { $json->($_[0], 'SELECT publication_waits, threshold_waits, extend_waits, polls FROM bitbm25.measure_waits()') };
my $in_flight = sub { my ($t, $owner) = @_; $q->("SELECT coalesce(string_agg(pages, ','), '') FROM bitbm25.test_in_flight('${t}_idx'::regclass) WHERE owner = $owner") };
my $cache_files = sub { my ($t) = @_; my $id = $q->("SELECT relfilenode FROM pg_class WHERE relname = '${t}_idx'"); join(',', sort map { s{^.*/}{}r } glob($node->data_dir . "/bitbm25_cache/*/*/$id-*/*")) };
# an autovacuum worker of `$table` parked in its cleanup flush at `$fpoint`, holding its index's structure lock
# (a row is pending for it to flush; the table is enabled for autovacuum meanwhile, as `park_autovacuum` does)
my $fpoint = 'bitbm25-flush-after-write';
my $park_cleanup = sub
{
	my ($table) = @_;
	$q->("INSERT INTO $table (body) VALUES ('pending for the cleanup flush')");
	$q->("ALTER TABLE $table SET (autovacuum_enabled = on); SELECT injection_points_attach('$fpoint', 'wait')");
	$q->(q{ALTER SYSTEM SET autovacuum = on; SELECT pg_reload_conf()});
	$node->wait_for_event('autovacuum worker', $fpoint);
	$q->(q{ALTER SYSTEM SET autovacuum = off; SELECT pg_reload_conf()});
	$q->("SELECT injection_points_detach('$fpoint')");
};
my $bpoint = 'bitbm25-insert-merge-before-lock';

# (d): the publication wait, bitbm25.test_publish_polls = 1000 so the bound doesn't end it
sub t49want { my $only = $ENV{T49_CASES} // ''; return $only eq '' || grep { $_ eq $_[0] } split /,/, $only }
for my $how ('publishes', 'cancelled')
{
	next unless t49want('d');
	my $t = $mfixture->();
	my $idx = "${t}_idx";
	my $label = "(d) $how";
	my ($s, $pid) = $merging->($bpoint);
	$s->query_safe('SET bitbm25.test_publish_polls = 1000');
	my ($m0, $w0, $log, $files0) = ($merges->($s), $pubwaits->($s), -s $node->logfile, $cache_files->($t));
	$start->($s, $unit->($t));
	$parked->($pid, $bpoint, "$label: s1");
	$park_cleanup->($t);
	is($q->("SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'autovacuum worker' AND wait_event = '$fpoint'"), '1', "$label: the worker's cleanup flush is parked, holding the structure lock");
	$q->("SELECT injection_points_detach('$bpoint')");
	$q->("SELECT injection_points_wakeup('$bpoint')");
	ok($seen->($pid), "$label: s1 polls: pg_stat_activity shows Bitbm25StructureLock");
	usleep(300_000);
	ok(!$cancels->($log), "$label: no autovacuum task is cancelled within 300 ms");
	ok($seen->($pid, 0.2), "$label: and s1 is still polling");
	if ($how eq 'cancelled')
	{
		$q->("SELECT pg_cancel_backend($pid)");
		my (undef, $err) = $finish->($s);
		like($err, qr/ERROR:  57014: canceling statement due to user request/, "$label: the statement ends with 57014, serviced after the attempt");
		my ($m, $l) = ($merges->($s), $last->($s));
		is($l->{outcome}, 'interrupted', "$label: the attempt is interrupted");
		is(join(' ', map { $m->{$_} - $m0->{$_} } qw(attempts interrupted publish_busy merges refused errored)), '1 1 0 0 0 0', "$label: one attempt, interrupted: publish_busy unchanged (I32)");
		cmp_ok($l->{claimed_pages}, 'ne', '', "$label: it had claimed its output's pages");
		is($in_flight->($t, 1), $l->{claimed_pages}, "$label: RELEASED_OWNER holds exactly them (as t/051 (a))");
		my %known = map { $_ => 1 } split /,/, $q->("SELECT coalesce(string_agg(chain_id::text, ','), '') FROM bitbm25.test_manifest('$idx'::regclass)");
		my %had = map { $_ => 1 } split /,/, $files0;
		is(join(',', grep { !$had{$_} && !$known{ (/^(\d+)-/)[0] // '' } } split /,/, $cache_files->($t)), '', "$label: no output cache file or draft remains");
		is($s->query_safe('SELECT bitbm25.test_holdoff_count()'), '0', "$label: the hold-off count is 0");
		is(join(' ', map { $pubwaits->($s)->{$_} - $w0->{$_} } qw(publication_waits)), '1', "$label: the wait counts in publication_waits");
		is(join(' ', map { $m->{$_} - $m0->{$_} } qw(publication_waits structure_waits)), '1 1', "$label: and in backend_merges' publication_waits, which every build counts (fix 4)");
		# only now the worker goes on: its flush's swap frees whatever sits under RELEASED_OWNER
		$node->psql('postgres', "SELECT injection_points_wakeup('$fpoint')");
	}
	else
	{
		$node->psql('postgres', "SELECT injection_points_wakeup('$fpoint')");
		my (undef, $err) = $finish->($s);
		is($err, '', "$label: after the worker lets go the statement completes");
		my ($m, $l, $w1) = ($merges->($s), $last->($s), $pubwaits->($s));
		is($l->{outcome}, 'merged', "$label: s1 published its merge");
		is(join(' ', map { $m->{$_} - $m0->{$_} } qw(attempts merges publish_busy)), '1 1 0', "$label: one attempt, merged");
		cmp_ok($m->{publish_wait_ms}, '>', 0, "$label: publish_wait_ms is $m->{publish_wait_ms}");
		is($w1->{publication_waits} - $w0->{publication_waits}, 1, "$label: measure_waits' publication_waits rose by 1");
		is(join(' ', map { $m->{$_} - $m0->{$_} } qw(publication_waits structure_waits)), '1 1', "$label: backend_merges' publication_waits rose by 1, which every build counts (fix 4)");
		cmp_ok($m->{publication_wait_ms} - $m0->{publication_wait_ms}, '>', 0, "$label: and its publication_wait_ms");
		is(join(' ', $w1->{threshold_waits} - $w0->{threshold_waits}, $w1->{extend_waits} - $w0->{extend_waits}), '0 0', "$label: its threshold and extend columns are unchanged (M1, M8)");
		cmp_ok($w1->{polls} - $w0->{polls}, '>', 1, "$label: having polled ($w1->{polls} - $w0->{polls})");
	}
	ok(!$cancels->($log), "$label: and no autovacuum task was cancelled at all");
	$unpark->($t);
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$s->quit;
}

# (i): publication gives up (I3; R4; M7), at the default bound: 16 polls (135 ms requested). The
# holder takes the structure lock and blocks on the driver's advisory lock; a VACUUM, with dead rows
# committed so that it enters ambulkdelete, queues on the merge lock s1 holds, before s1 is woken (so
# the 135 ms of polling is not racing the VACUUM's start: the observation is the same).
if (t49want('i'))
{
	my $t = $mfixture->();
	my $idx = "${t}_idx";
	$q->("DELETE FROM $t WHERE id <= 10");
	my ($s, $pid) = $merging->($bpoint);
	my ($m0, $w0, $files0) = ($merges->($s), $pubwaits->($s), $cache_files->($t));
	$start->($s, $unit->($t));
	$parked->($pid, $bpoint, '(i) s1');
	my $key = ++$k;
	$d->query_safe("SELECT pg_advisory_lock($key)");
	$start->($h, "SELECT first_release || ' ' || last_release FROM hold('$idx'::regclass, $key, 0)");
	$watch->query_safe("SELECT await_advisory($hpid)");
	my ($v, $vpid) = $session->();
	$start->($v, "VACUUM $t");
	ok($poll->("SELECT count(*) = 1 FROM pg_locks WHERE pid = $vpid AND locktype = 'page' AND NOT granted", 10), "(i) the VACUUM queues on the merge lock (pg_locks page -1 not granted) while s1 holds it");
	$q->("SELECT injection_points_detach('$bpoint')");
	my $began = time;
	$q->("SELECT injection_points_wakeup('$bpoint')");
	my (undef, $err) = $finish->($s);
	my $took = time - $began;
	is($err, '', '(i) s1: the statement completes without error');
	cmp_ok($took, '<', 2, sprintf('(i) within 2 s of the wake (%.3f s: 16 polls, 135 ms requested, plus scheduling)', $took));
	my ($m, $l, $w1) = ($merges->($s), $last->($s), $pubwaits->($s));
	is($l->{outcome}, 'publish_busy', '(i) the outcome is publish_busy');
	is(join(' ', map { $m->{$_} - $m0->{$_} } qw(attempts publish_busy merges interrupted)), '1 1 0 0', '(i) one attempt, counted publish_busy');
	is($w1->{polls} - $w0->{polls}, 16, "(i) measure_waits' polls delta is exactly 16 (M7)");
	is($m->{publication_waits} - $m0->{publication_waits}, 1, "(i) the wait it gave up counts in backend_merges' publication_waits (fix 4)");
	cmp_ok($l->{claimed_pages}, 'ne', '', '(i) it had claimed its output');
	is($in_flight->($t, 1), $l->{claimed_pages}, '(i) RELEASED_OWNER holds exactly its claims');
	my %known = map { $_ => 1 } split /,/, $q->("SELECT coalesce(string_agg(chain_id::text, ','), '') FROM bitbm25.test_manifest('$idx'::regclass)");
	my %had = map { $_ => 1 } split /,/, $files0;
	is(join(',', grep { !$had{$_} && !$known{ (/^(\d+)-/)[0] // '' } } split /,/, $cache_files->($t)), '', '(i) no output cache file or draft');
	is($q->("SELECT generation FROM bitbm25.measure_manifest_state('$idx'::regclass)"), $l->{planned_generation}, "(i) no swap: the generation is the planned one ($l->{planned_generation})");
	is($s->query_safe('SELECT bitbm25.test_holdoff_count()'), '0', '(i) test_holdoff_count() is 0');
	# the VACUUM has the merge lock the moment s1 gave up, while the holder still holds the structure lock
	ok($poll->("SELECT count(*) = 1 FROM pg_locks WHERE pid = $vpid AND locktype = 'page' AND granted", 10), '(i) the VACUUM holds the merge lock as s1 gave up (pg_locks page -1 granted)');
	is($q->("SELECT count(*) FROM pg_locks WHERE pid = $hpid AND locktype = 'advisory' AND NOT granted"), '1', '(i) while the holder still holds the structure lock (it waits for the driver)');
	$d->query_safe("SELECT pg_advisory_unlock($key)");
	my (undef, $herr) = $finish->($h);
	is($herr, '', '(i) the driver releases the holder');
	my (undef, $verr) = $finish->($v);
	is($verr, '', '(i) and the VACUUM completes');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($s, $v);
}

# (j): a fresh backend's first wait is named (RC-M1; Task 8 fix round 1's Minor 9). A new
# connection whose first statement flushes and merges, its publication held at the structure lock
# as in (i): its pg_stat_activity wait is Extension / Bitbm25StructureLock, never the bare Extension.
# The order apart: a new connection's first statement is test_held_interrupts_registration(), with
# no draft or flush before it: the events were registered before interrupts were held off, which is
# when registration would be skipped (cache.rs, can_catch).
if (t49want('j'))
{
	my $t = $mfixture->();
	my $idx = "${t}_idx";
	my ($s, $pid) = $merging->($bpoint);
	$s->query_safe('SET bitbm25.test_publish_polls = 1000');
	$start->($s, $unit->($t));
	$parked->($pid, $bpoint, '(j) the fresh backend');
	my $key = ++$k;
	$d->query_safe("SELECT pg_advisory_lock($key)");
	$start->($h, "SELECT first_release || ' ' || last_release FROM hold('$idx'::regclass, $key, 0)");
	$watch->query_safe("SELECT await_advisory($hpid)");
	$q->("SELECT injection_points_detach('$bpoint')");
	$q->("SELECT injection_points_wakeup('$bpoint')");
	ok($seen->($pid), '(j) the parked backend waits on Bitbm25StructureLock');
	ok($poll->("SELECT wait_event_type = 'Extension' AND wait_event = 'Bitbm25StructureLock' FROM pg_stat_activity WHERE pid = $pid", 10), "(j) its wait_event_type is 'Extension' and its wait_event 'Bitbm25StructureLock', not the bare 'Extension'");
	$d->query_safe("SELECT pg_advisory_unlock($key)");
	$finish->($h);
	my (undef, $err) = $finish->($s);
	is($err, '', '(j) the statement completes');
	is($merges->($s)->{merges}, 1, '(j) and merged');
	my ($fresh) = $node->background_psql('postgres');
	is($fresh->query_safe('SELECT registered_before_hold::text || \'|\' || holdoff_at_registration::text FROM bitbm25.test_held_interrupts_registration()'), 'true|0', '(j) in a new connection\'s first statement the wait events were registered before interrupts were held off (hold-off count 0)');
	$fresh->quit;
	$s->quit;
}

$_->quit for ($d, $h, $w, $watch);
$node->stop;
done_testing();
