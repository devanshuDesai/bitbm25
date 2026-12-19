# The inserter's merge across sessions (write-path Task 10, spec §4.3 and §7; plan R7, R14, R19):
# no wrong results and no lost data, whichever way a statement's merge ends. Its single-backend
# cases are pg tests (insert_merge*_tests.rs); here are the ones that need a second session, a
# park at an injection point, or a server of our own.
#   (a) interrupts at each stage of the merge: a cancel and a statement_timeout at every park,
#       what each ending leaves (released pages, files, counters, hold-off count), the walk, the
#       deferred release, and the poll gap
#   (b) a statement that errors after it flushed makes no attempt
#   (c) a merge survives its transaction's rollback, and the index answers as a merge-off twin does
#   (d) the counters are per backend
#   (e) the forward mutation: a VACUUM's exclusion during an inserter merge, locks bypassed
#   (f) the inverse mutation: the inserter merges S1 away under a VACUUM that dropped its lock
#   (g) a held old snapshot keeps the merged inputs' pages retired
#   (h) three indexes merging at once
#   (i) no room for the claim
#   (j) extending outside the hold
#   (k) an over-budget run comes back
# The later cases of the plan (l)-(u) are added below the last block, in the same style: a fixture,
# a session parked at a point, a confirmation of the park, the act, the wake, the assertions.
# Every park is confirmed from pg_stat_activity.wait_event (the point's own name) before the test
# acts on it (RC-I17). No sleep is a synchronization: the only waits are bounded polls.
# Development aids, unset in a full run: T51_CASES=matrix,walk,deferred,gap,b,c,d,e,f,g,h,i,j,k runs
# those blocks only; T51_POINT=<part of a point's name> and T51_HOW=cancel|timeout narrow (a)'s
# matrix; T51_PARK_SECS shortens the wait for a park that a mutant removed.
# An injection point wakes one waiter of its name per injection_points_wakeup (each waiter takes a
# slot of its own), so `resume` takes the number parked at the name.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use JSON::PP;
use Time::HiRes qw(time usleep);

my $node = PostgreSQL::Test::Cluster->new('insert_merge');
$node->init;
$node->append_conf('postgresql.conf', "shared_preload_libraries = 'injection_points'\nautovacuum = off\nbitbm25.trace_swaps = on");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
$q->('CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;');
my $data = $node->data_dir;

# ---- helpers (the later cases use them as they are) ----

# T51_CASES=walk,deferred,e runs those blocks only (a development aid: a full run has no setting)
sub want { my $only = $ENV{T51_CASES} // ''; return $only eq '' || grep { $_ eq $_[0] } split /,/, $only }

# autovacuum off, and no heap truncation: its AccessExclusiveLock is Postgres's own
my $tbl = 'vacuum_truncate = off, autovacuum_enabled = off';
my $LIMIT = 131072;          # max_mutable_segment_size's least value: a flush at 128 KiB
# statement_timeout of a timeout case: the time its cancel case took to reach the same park, three
# times over and three seconds more, so the timer fires after the park and before the wake
my %reach;     # seconds from the statement's start to each park, as the cancel cases saw it
sub timeout_ms { int(3000 * ($reach{$_[0]} // 1)) + 3000 }
my $PARK_SECS = $ENV{T51_PARK_SECS} // 30;    # a park that isn't seen within this is a failure, not a hang

# One statement of the fixtures, a "unit": `n` rows of 2,000 bytes and a last row of `big` bytes of
# entropy text, which together pass the flush limit only with the last row. So a unit flushes the
# pending list exactly once, at its end, and leaves it empty: a segment of the same size each time
# (24 pages at the least limit, 48 at 256 KiB; two of them are under the inserter's cap, four
# times the limit, and three are not), whatever the unit before it left.
my %UNIT = ($LIMIT => [32, 76_000], 262144 => [64, 152_000], 4194304 => [100, 4_100_000]);
my %next;     # the next entropy seed of each table, which is also its next row id
sub unit_sql
{
	my ($t, $limit) = @_;
	my ($n, $big) = @{ $UNIT{ $limit // $LIMIT } };
	my ($from, $to) = ($next{$t}, $next{$t} + $n);
	$next{$t} = $to + 1;
	return "INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN $big ELSE 2000 END) FROM generate_series($from, $to) i";
}
# the rows of one unit: its small rows and its big one
sub unit_rows { $UNIT{ $_[0] // $LIMIT }[0] + 1 }

# a table `$t` (id serial, body text) with its index, merging on insert (unless `merge => 0`), holding
# `segments` flushed segments of one size (one unit each, merging off while they are made), and
# with `twin` a second index on it that never merges (`${t}_off`); with `retire` the two oldest
# segments merged by hand and their pages recycled.
my $tables = 0;
sub fixture
{
	my (%o) = @_;
	my $t = $o{name} // 't' . ++$tables;
	my $limit = $o{limit} // $LIMIT;
	my $with = "max_mutable_segment_size = $limit, pending_analyzed = false";
	$q->("CREATE TABLE $t (id serial, body text) WITH ($tbl); CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH ($with)");
	$q->("CREATE INDEX ${t}_off ON $t USING bitbm25 (body) WITH ($with)") if $o{twin};
	$next{$t} = 1;
	$q->(unit_sql($t, $limit)) for 1 .. ($o{segments} // 3);
	is(segments($t), $o{segments} // 3, "$t: " . ($o{segments} // 3) . ' segments, the pending list empty') if $o{check};
	if ($o{retire})
	{
		# a free list for the next statement's flush to leave part of, for its merge's first hold
		my $ids = $q->("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('${t}_idx'::regclass) ORDER BY chain_id LIMIT 2) s");
		is($q->("SELECT outcome FROM bitbm25.test_merge_run('${t}_idx'::regclass, ARRAY[$ids]::int8[], false, 1::int8 << 30, 1::int8 << 32)"), 'merged', "$t: its two oldest segments merged by hand");
		$q->("SELECT bitbm25.test_recycle('${t}_idx'::regclass)");
	}
	$q->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)") unless defined $o{merge} && !$o{merge};
	return $t;
}

sub segments { $q->("SELECT bitbm25.segment_count('$_[0]_idx'::regclass)") }
sub generation { $q->("SELECT generation FROM bitbm25.measure_manifest_state('$_[0]_idx'::regclass)") }

# the pages in flight under `$owner` (a transaction id, or 1: RELEASED_OWNER, the pages a cancelled
# attempt gave back), comma-separated
sub in_flight
{
	my ($t, $owner) = @_;
	return $q->("SELECT coalesce(string_agg(pages, ','), '') FROM bitbm25.test_in_flight('${t}_idx'::regclass) WHERE owner = $owner");
}

# the cache files of `$t`'s index (finished and temporary), and the merge scratch directories
sub cache_files
{
	my ($t) = @_;
	my $id = $q->("SELECT relfilenode FROM pg_class WHERE relname = '${t}_idx'");
	return join(',', sort map { s{^.*/}{}r } glob("$data/bitbm25_cache/*/*/$id-*/*"));
}
sub scratch_files { join(',', sort map { s{^.*/}{}r } glob("$data/base/pgsql_tmp/*")) }
# the cache files made since `$before` (cache_files) that no segment of the manifest owns: the
# output, installed or still a draft, of a merge that did not publish
sub strays
{
	my ($t, $before) = @_;
	my %known = map { $_ => 1 } split /,/, $q->("SELECT coalesce(string_agg(chain_id::text, ','), '') FROM bitbm25.test_manifest('${t}_idx'::regclass)");
	my %had = map { $_ => 1 } split /,/, $before;
	return grep { !$had{$_} && !$known{ (/^(\d+)-/)[0] // '' } } split /,/, cache_files($t);
}

# a session of its own (background psql), its pid, with `injection_points_set_local` in force: what
# it attaches runs in it alone
sub session
{
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->set_query_timer_restart();
	$s->query_safe('\set VERBOSITY verbose');
	$s->query_safe('SELECT injection_points_set_local()');
	my $pid = $s->query_safe('SELECT pg_backend_pid()');
	return ($s, $pid);
}
sub attach { my ($s, @points) = @_; $s->query_safe("SELECT injection_points_attach('$_', 'wait')") for @points }

# the statement starts and the call returns at once (it may park); `finish` ends it
sub start { my ($s, $sql) = @_; $s->query_until(qr/started/, "\\echo started\n$sql;\n") }
# the statement started last ends: its stderr (the session's errors so far), which it clears
sub finish
{
	my ($s) = @_;
	$s->query(q{SELECT 'finished'});
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}

# backend `$pid` is parked at `$point`: its wait_event is the point's name (RC-I17), seen within
# PARK_SECS. Fails the test, and stops the file, when it never is.
sub parked
{
	my ($pid, $point, $what) = @_;
	my $until = time + $PARK_SECS;
	my $seen = 0;
	while (time < $until)
	{
		$seen = $q->("SELECT count(*) FROM pg_stat_activity WHERE pid = $pid AND wait_event = '$point'") eq '1';
		last if $seen;
		usleep(5_000);
	}
	ok($seen, "$what: parked at $point (pg_stat_activity.wait_event)") or BAIL_OUT("$what: never parked at $point");
}

# the point is detached (so it parks no more) and its parked backend woken; with `$n` backends
# parked at one name, one by one (a wakeup wakes the one waiter whose slot it finds first, so the
# next is sent once that one has left)
sub resume
{
	my ($point, $n) = @_;
	$n //= 1;
	$q->("SELECT injection_points_detach('$point')");
	for my $left (reverse 0 .. $n - 1)
	{
		$q->("SELECT injection_points_wakeup('$point')");
		ok(eventually("SELECT count(*) = $left FROM pg_stat_activity WHERE wait_event = '$point'"), "woken from $point: $left still parked") if $n > 1;
	}
}

# a polled condition (a SQL boolean on the main session), within PARK_SECS
sub eventually
{
	my ($sql) = @_;
	my $until = time + $PARK_SECS;
	while (time < $until)
	{
		return 1 if $q->($sql) eq 't';
		usleep(5_000);
	}
	return 0;
}

# `$sql` as one JSON object (a one-row result) in session `$s`
sub row
{
	my ($s, $sql) = @_;
	return decode_json($s->query_safe("SELECT row_to_json(r)::text FROM ($sql) r"));
}
sub merges { row($_[0], 'SELECT * FROM bitbm25.backend_merges()') }
sub last_merge { row($_[0], 'SELECT * FROM bitbm25.test_last_merge()') }

# the log since byte `$from`
sub log_since { slurp_file($node->logfile, $_[0]) }
# the chain ids the attempt selected (the trace's `phase=selected` line), in the log text
sub selected { my ($log, $oid) = @_; return $log =~ /bitbm25 insert merge: index=$oid phase=selected inputs=([\d,]+)/ ? $1 : undef }
sub oid { $q->("SELECT '$_[0]_idx'::regclass::oid") }
# one word of row `$id`, a term the index and the heap can be compared on (test_check)
sub term { $q->("SELECT split_part(body, ' ', 2) FROM $_[0] WHERE id = $_[1]") }
sub exact { my ($t, $id, $what) = @_; is($q->("SELECT bitbm25.test_check('${t}_idx'::regclass, '" . term($t, $id) . "')"), 'ok', "$what: the index answers as the heap does (a word of row $id)") }

# ---- (a) interrupts at each stage ----

# Each park of the inserter merge's path, in the order the attempt reaches them, with what the
# interrupt must leave: the pages the claim held when it parked go back to RELEASED_OWNER exactly,
# no scratch or cache file remains, the statement ends with 57014, and the hold-off count is 0.
# `holds`: the output's size (one: 44 pages at 128 KiB, a first hold; two: 88 at 256 KiB, past
# EXTEND_STEP, a first hold then extension calls outside any hold).
my @points = (
	{ point => 'bitbm25-insert-merge-planning', holds => 'one', ends => 'interrupted', stopped_at => 'decode' },
	{ point => 'bitbm25-insert-merge-assembly', holds => 'one', ends => 'interrupted', stopped_at => 'assemble' },
	{ point => 'bitbm25-insert-merge-after-claim', holds => 'one', ends => 'interrupted', stopped_at => 'copy' },
	{ point => 'bitbm25-insert-merge-after-claim', holds => 'two', ends => 'interrupted', stopped_at => 'copy' },
	{ point => 'bitbm25-merge-claim-pre-extending', holds => 'two', ends => 'interrupted', stopped_at => 'claim-extend' },
	{ point => 'bitbm25-insert-merge-copy', holds => 'one', ends => 'interrupted', stopped_at => 'copy' },
	{ point => 'bitbm25-insert-merge-finished', holds => 'one', ends => 'interrupted', stopped_at => 'finished' },
	# the structure lock is free, so publication takes it without polling: the file is installed,
	# then the last check ends the attempt
	{ point => 'bitbm25-insert-merge-before-lock', holds => 'one', ends => 'interrupted', stopped_at => 'publish-last' },
	{ point => 'bitbm25-insert-merge-installed', holds => 'one', ends => 'interrupted', stopped_at => 'publish-last', installed => 1 },
	# the swap is not abandonable: it publishes, and the statement errors once the attempt is over
	{ point => 'bitbm25-insert-merge-in-publish', holds => 'one', ends => 'merged', stopped_at => '' },
	{ point => 'bitbm25-insert-merge-after-swap', holds => 'one', ends => 'merged', stopped_at => '' },
);

sub interrupt_case
{
	my ($c, $how) = @_;
	my $two = $c->{holds} eq 'two';
	my $label = "(a) $c->{point}" . ($two ? ' (two holds)' : '') . " $how";
	my $t = fixture(limit => $two ? 262144 : $LIMIT, retire => $two);
	my $idx = "${t}_idx";
	my ($s, $pid) = session();
	attach($s, $c->{point});
	my $key = $c->{point} . $c->{holds};
	my $timeout_ms = timeout_ms($key);
	$s->query_safe("SET statement_timeout = $timeout_ms") if $how eq 'timeout';
	my $flushes0 = $s->query_safe('SELECT bitbm25.backend_flushes()');
	my $xid = $s->query_safe('BEGIN; SELECT pg_current_xact_id()');
	my ($segments0, $files0, $log0) = (segments($t), cache_files($t), -s $node->logfile);
	is(in_flight($t, 1), '', "$label: nothing released before");
	my $began = time;
	start($s, unit_sql($t, $two ? 262144 : $LIMIT));
	parked($pid, $c->{point}, $label);
	$reach{$key} = time - $began if $how eq 'cancel';

	my $captured = in_flight($t, $xid);
	my $inputs = selected(log_since($log0), oid($t));
	note("$label: inputs " . ($inputs // 'none') . ", claim pages held at the park: " . ($captured eq '' ? 'none' : scalar(() = $captured =~ /\d+/g)));
	if ($c->{point} =~ /planning/)
	{
		ok(!defined $inputs, "$label: nothing selected yet");
	}
	else
	{
		ok(defined $inputs, "$label: the trace names the selected inputs ($inputs)");
	}
	if ($c->{point} =~ /after-claim|copy|finished|before-lock|installed|in-publish/)
	{
		isnt($captured, '', "$label: the claim's pages are in flight under the statement's transaction");
	}
	if ($c->{point} =~ /pre-extending/)
	{
		isnt($captured, '', "$label: the first hold recorded pages (from the free list the fixture recycled)");
	}
	if ($c->{point} =~ /planning|assembly/)
	{
		is($captured, '', "$label: nothing claimed yet");
	}
	if ($c->{point} =~ /after-claim/)
	{
		my $claim = log_since($log0) =~ /phase=claim pages=\S+ holds=(\d+)/ ? $1 : '?';
		is($claim, $two ? 2 : 1, "$label: the claim took " . ($two ? 'two holds' : 'one hold'));
	}
	if ($c->{installed})
	{
		is(scalar(strays($t, $files0)), 1, "$label: the installed output's cache file is there at the park");
	}

	if ($how eq 'cancel')
	{
		$q->("SELECT pg_cancel_backend($pid)");
	}
	else
	{
		# the timer fires in the parked backend: wait until the statement is older than the timeout
		ok(eventually("SELECT clock_timestamp() - query_start > interval '" . ($timeout_ms + 200) . " ms' FROM pg_stat_activity WHERE pid = $pid"), "$label: the statement has outlived statement_timeout ($timeout_ms ms) while parked");
	}
	resume($c->{point});
	my $err = finish($s);
	my $want = $how eq 'cancel' ? 'user request' : 'statement timeout';
	like($err, qr/ERROR:  57014: canceling statement due to $want/, "$label: the statement ends with 57014 ($want)");
	$s->query_safe('ROLLBACK');
	is($s->query_safe('SELECT bitbm25.test_holdoff_count()'), '0', "$label: the hold-off count is 0 in the next statement");
	my $m = merges($s);
	my $l = last_merge($s);
	note("$label: outcome $l->{outcome}, reached $l->{reached}, stopped_at '$l->{stopped_at}', released " . ($m->{release_deferred} ? 'deferred' : 'now'));
	is($m->{attempts}, 1, "$label: one attempt");
	is($m->{errored}, 0, "$label: not counted errored (the cancel is serviced after the attempt)");
	is($m->{release_deferred}, 0, "$label: nothing deferred");
	my $flushes = $s->query_safe('SELECT bitbm25.backend_flushes()') - $flushes0;
	is($flushes, 1, "$label: the statement flushed once");
	is($l->{stopped_at}, $c->{stopped_at}, "$label: the stop was first seen at the check '$c->{stopped_at}'");
	if ($c->{ends} eq 'merged')
	{
		is($l->{outcome}, 'merged', "$label: the merge was published before the interrupt was serviced");
		is($m->{merges}, 1, "$label: merges = 1");
		is(segments($t), $segments0 + $flushes - 1, "$label: segment_count: the flush's segments and one merge");
		is(in_flight($t, 1), '', "$label: no page released");
	}
	else
	{
		is($l->{outcome}, 'interrupted', "$label: the attempt ended interrupted");
		is($m->{interrupted}, 1, "$label: interrupted = 1");
		is($m->{merges}, 0, "$label: no merge");
		is(segments($t), $segments0 + $flushes, "$label: segment_count: the flush's segments alone");
		is(in_flight($t, 1), $captured, "$label: RELEASED_OWNER holds exactly the pages captured at the park");
		$q->("SELECT bitbm25.test_recycle('$idx'::regclass)");
		is(in_flight($t, 1), '', "$label: a recycling swap takes them out of flight");
		my %free = map { $_ => 1 } split /,/, $q->("SELECT bitbm25.test_free_pages('$idx'::regclass)");
		is(scalar(grep { !$free{$_} } split /,/, $captured), 0, "$label: and they are free");
	}
	is(scratch_files(), '', "$label: no scratch file remains");
	my @stray = strays($t, $files0);
	is(scalar(@stray), 0, "$label: no output cache file or draft remains (" . join(',', @stray) . ')') unless $c->{ends} eq 'merged';
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', "$label: every page accounted for");
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$s->quit;
	$q->("DROP TABLE $t");
}

# (T51_POINT=<substring of a point> and T51_HOW=cancel|timeout narrow the matrix: development aids)
for my $how (grep { !defined $ENV{T51_HOW} || $_ eq $ENV{T51_HOW} } qw(cancel timeout))
{
	interrupt_case($_, $how) for grep { want('matrix') && (!defined $ENV{T51_POINT} || $_->{point} =~ /\Q$ENV{T51_POINT}\E/) } @points;
}

# (a), inside the manifest walk (finding 2; I3, RC-I15): a manifest of four pages (the free list
# fragmented four times over: 3,200 runs), the planner's walk stopping every 2 pages
# (bitbm25.test_walk_stride; the walk's own stride is 128), parked after its first page at
# bitbm25-insert-merge-walk. The interrupt is sent there: the walk's own stop ends the attempt
# before selection (no `phase=selected` line), after at most one stride of pages more than the
# one read before the flag, and a probe count that is the public counter's.
for my $how (qw(cancel timeout))
{
	next unless want('walk');
	my $label = "(a) the manifest walk $how";
	my $t = fixture();
	my $idx = "${t}_idx";
	$q->("SELECT bitbm25.test_fragment_free('$idx'::regclass, 800)") for 1 .. 4;
	my ($pages) = $q->("SELECT pages FROM bitbm25.test_chains('$idx'::regclass) WHERE kind = 'manifest'");
	cmp_ok($pages, '>=', 4, "$label: the manifest has $pages pages");
	my ($s, $pid) = session();
	attach($s, 'bitbm25-insert-merge-walk');
	$s->query_safe('SET bitbm25.test_walk_stride = 2');
	$s->query_safe('SET statement_timeout = ' . timeout_ms('walk')) if $how eq 'timeout';
	my $probes0 = merges($s)->{probes};
	my $log0 = -s $node->logfile;
	$s->query_safe('BEGIN');
	my $began = time;
	start($s, unit_sql($t));
	parked($pid, 'bitbm25-insert-merge-walk', $label);
	$reach{walk} = time - $began if $how eq 'cancel';
	if ($how eq 'cancel')
	{
		$q->("SELECT pg_cancel_backend($pid)");
	}
	else
	{
		ok(eventually("SELECT clock_timestamp() - query_start > interval '" . (timeout_ms('walk') + 200) . " ms' FROM pg_stat_activity WHERE pid = $pid"), "$label: the statement has outlived statement_timeout");
	}
	resume('bitbm25-insert-merge-walk');
	like(finish($s), qr/ERROR:  57014: canceling statement due to (user request|statement timeout)/, "$label: the statement ends with 57014");
	$s->query_safe('ROLLBACK');
	my ($m, $l) = (merges($s), last_merge($s));
	is($l->{outcome}, 'interrupted', "$label: the attempt ended interrupted");
	is($l->{stopped_at}, 'walk', "$label: at the walk's own check");
	cmp_ok($l->{walked_pages}, '>', 1, "$label: past the page read before the flag ($l->{walked_pages} of $pages)");
	cmp_ok($l->{walked_pages}, '<=', 1 + 2, "$label: by at most one stride");
	cmp_ok($l->{walked_pages}, '<', $pages, "$label: and far short of the manifest");
	ok(!defined selected(log_since($log0), oid($t)), "$label: no selection was made");
	is($m->{probes} - $probes0, $l->{probes}, "$label: backend_merges' probes delta is the attempt's (RC-I8)");
	is($s->query_safe('SELECT bitbm25.test_holdoff_count()'), '0', "$label: the hold-off count is 0");
	$s->quit;
	$q->("DROP TABLE $t");
}

# (a), the deferred case (I2): a session U holds a live claim; s1, in a savepoint, parks at
# -finished with all its claims made; session F then fills the metapage's in-flight list, leaving
# less than RESERVE, so release has no room. s1 is cancelled and woken: release_deferred = 1; the
# savepoint rolls back and the transaction commits; F rolls back. The swap VACUUM ends with
# (ReclaimInFlight, run alone: see below) frees exactly s1's captured pages and F's filler, and
# U's claim stays listed and not free.
if (want('deferred'))
{
	my $t = fixture();
	my $idx = "${t}_idx";
	my $point = 'bitbm25-insert-merge-finished';
	my ($u) = session();
	my $uxid = $u->query_safe('BEGIN; SELECT pg_current_xact_id()');
	my $upages = $u->query_safe("SELECT bitbm25.test_claim_private('$idx'::regclass, 3)");
	my ($s, $pid) = session();
	attach($s, $point);
	$s->query_safe('BEGIN; SAVEPOINT a');
	start($s, unit_sql($t));
	parked($pid, $point, '(a) deferred');
	my $held = $q->("SELECT coalesce(string_agg(pages, ','), '') FROM bitbm25.test_in_flight('$idx'::regclass) WHERE owner NOT IN ($uxid, 0, 1)");
	isnt($held, '', '(a) deferred: s1 holds its claim, in a subtransaction of its own');
	my ($f) = session();
	$f->query_safe('BEGIN');
	# 128 bytes of room: under RESERVE (512), so no claim or release fits, and over what a manifest
	# swap needs for its own claim (the free list's one-page runs make a two-page manifest: 24
	# bytes), so VACUUM's swap can free the filler
	my $filler = $f->query_safe("SELECT bitbm25.test_fill_in_flight('$idx'::regclass, 128)");
	isnt($filler, '', '(a) deferred: F filled the metapage');
	$q->("SELECT pg_cancel_backend($pid)");
	resume($point);
	like(finish($s), qr/ERROR:  57014: canceling statement due to user request/, '(a) deferred: s1 ends with 57014');
	$s->query_safe('ROLLBACK TO a');
	my $m = merges($s);
	is($m->{release_deferred}, 1, '(a) deferred: release_deferred = 1');
	is($m->{interrupted}, 1, '(a) deferred: and the attempt is interrupted, not errored');
	is(in_flight($t, 1), '', '(a) deferred: nothing was released: no room for it');
	$s->query_safe('COMMIT');
	$f->query_safe('ROLLBACK');
	is(in_flight($t, $uxid), $upages, "(a) deferred: U's claim is listed");
	# the swap alone, not a VACUUM: with s1's rolled-back rows in the index, VACUUM's bulk delete
	# claims pages for its exclusions first, and the metapage has no room for that either (the
	# room a claim needs, RESERVE, is the room a release needs)
	$q->("SELECT bitbm25.test_recycle('$idx'::regclass)");
	my %free0 = map { $_ => 1 } split /,/, $q->("SELECT bitbm25.test_free_pages('$idx'::regclass)");
	$q->("SELECT bitbm25.test_reclaim_in_flight('$idx'::regclass)");
	my %free1 = map { $_ => 1 } split /,/, $q->("SELECT bitbm25.test_free_pages('$idx'::regclass)");
	my $freed = join(',', sort { $a <=> $b } grep { !$free0{$_} } keys %free1);
	is($freed, join(',', sort { $a <=> $b } split /,/, "$held,$filler"), "(a) deferred: ReclaimInFlight freed exactly s1's captured pages and F's filler");
	is(in_flight($t, $uxid), $upages, "(a) deferred: and U's claim is still listed");
	is(scalar(grep { $free1{$_} } split /,/, $upages), 0, "(a) deferred: and not free");
	$q->("VACUUM $t");
	is(in_flight($t, $uxid), $upages, "(a) deferred: a VACUUM now runs (the metapage has room again), U's claim still listed");
	$u->query_safe('ROLLBACK');
	$_->quit for ($u, $s, $f);
	$q->("VACUUM $t");
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(a) deferred: every page accounted for once U ended and VACUUM ran');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
}

# ---- (b) a top-level abort: a statement that flushes, then errors on a later row, makes no attempt (R5)
if (want('b'))
{
	my $t = fixture();
	my $idx = "${t}_idx";
	my ($s) = session();
	my ($n, $big) = @{ $UNIT{$LIMIT} };
	my ($from, $to) = ($next{$t}, $next{$t} + $n + 1);
	$next{$t} = $to + 1;
	my $f0 = $s->query_safe('SELECT bitbm25.backend_flushes()');
	$s->query(qq{INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = } . ($from + $n) . qq{ THEN $big ELSE 2000 END) || CASE WHEN i = $to THEN (1 \/ (i - $to))::text ELSE '' END FROM generate_series($from, $to) i});
	like($s->{stderr}, qr/ERROR:  22012: division by zero/, '(b) the statement errors on its last row');
	$s->{stderr} = '';
	is($s->query_safe('SELECT bitbm25.backend_flushes()') - $f0, 1, '(b) after it flushed');
	my $m = merges($s);
	is($m->{attempts}, 0, '(b) no attempt was made');
	is(segments($t), 4, '(b) the flush stays: its segment is published');
	is($q->("SELECT count(*) FROM $t WHERE id >= $from"), '0', '(b) none of the aborted rows is in the table');
	exact($t, $from + 3, '(b) an aborted row');
	exact($t, 3, '(b) a committed row');
	# the positive control: the next statement that flushes does make its attempt
	$s->query_safe(unit_sql($t));
	is(merges($s)->{attempts}, 1, '(b) the next flushing statement makes one');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$s->quit;
}

# ---- (c) a swap survives its transaction: BEGIN; flush, merge; ROLLBACK
if (want('c'))
{
	my $t = fixture(twin => 1);
	my $idx = "${t}_idx";
	my ($s) = session();
	$s->query_safe('BEGIN');
	$s->query_safe(unit_sql($t));
	$s->query_safe('ROLLBACK');
	my $m = merges($s);
	is("$m->{attempts} $m->{merges}", '1 1', '(c) the statement merged once');
	is(segments($t), 3, '(c) the merge stays after the rollback: 3 segments and the flush merged with one');
	is($q->("SELECT bitbm25.segment_count('${t}_off'::regclass)"), 4, '(c) the merge-off index on the table has all 4');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	my $words = $q->("SELECT string_agg(quote_literal(split_part(body, ' ', 2)), ',') FROM $t WHERE id IN (1, 40, 80, 120, 140)");
	is($q->("SELECT bitbm25.test_twin_rows('$idx'::regclass, '${t}_off'::regclass, ARRAY[$words], true)"), 'ok', '(c) the merged index answers as its merge-off twin does: rows and score bits (I5)');
	$s->quit;
}

# ---- (d) the counters are per backend
if (want('d'))
{
	my $t = fixture();
	my ($s1) = session();
	my ($s2) = session();
	$s1->query_safe(unit_sql($t));
	my $first = merges($s1);
	is("$first->{attempts} $first->{merges}", '1 1', '(d) the first backend counts its merge');
	is(join(' ', map { $_ // 'x' } @{ merges($s2) }{qw(attempts merges)}), '0 0', "(d) another backend's counters are still 0");
	is($q->('SELECT attempts::text || merges::text FROM bitbm25.backend_merges()'), '00', "(d) and so is a new connection's");
	my $t2 = fixture(segments => 3);
	$s2->query_safe(unit_sql($t2));
	is(join(' ', @{ merges($s2) }{qw(attempts merges)}), '1 1', '(d) the second backend counts its own');
	is(join(' ', @{ merges($s1) }{qw(attempts merges)}), '1 1', "(d) and the first's did not move");
	$s1->query_safe(unit_sql($t));
	is(join(' ', @{ merges($s1) }{qw(attempts merges)}), '2 2', "(d) the first's counters add up across its statements");
	$_->quit for ($s1, $s2);
}

# the pages of a runs text, `5-7,12`: 5 6 7 12
sub expand { map { /^(\d+)-(\d+)$/ ? ($1 .. $2) : length($_) ? $_ : () } split /,/, $_[0] }
# the manifest as `chain:exclusion:excluded` triples, oldest first
sub manifest { my ($t) = @_; $q->("SELECT coalesce(string_agg(chain_id || ':' || coalesce(exclusion_id::text, '-') || ':' || excluded, ',' ORDER BY ord), '') FROM (SELECT *, row_number() OVER () ord FROM bitbm25.test_manifest('${t}_idx'::regclass)) m") }
# the page locks (the merge lock) granted on `$t`'s index: LockPage(index, InvalidBlockNumber)
sub merge_locks { my ($t) = @_; $q->("SELECT count(*) FROM pg_locks WHERE locktype = 'page' AND page = -1 AND mode = 'ExclusiveLock' AND granted AND relation = '${t}_idx'::regclass") }

# ---- (e) the forward mutation (§7): with test_skip_merge_lock in both sessions, neither the merge
# lock nor the structure lock stops a VACUUM's exclusion landing on a segment an inserter merge is
# about to replace. The refusal of the merge's swap (R8) is what keeps a deleted row from coming
# back once its TID is reused.
if (want('e'))
{
	my $t = fixture(name => 'te');
	my $idx = 'te_idx';
	my ($n) = @{ $UNIT{$LIMIT} };
	my ($lo, $hi) = (2 * ($n + 1) + 1, 2 * ($n + 1) + $n);     # the small rows of the newest unit
	my $dead = $q->("SELECT string_agg(ctid::text, ';' ORDER BY id) FROM te WHERE id BETWEEN $lo AND $hi");
	my $packed = $q->("SELECT string_agg((((ctid::text::point)[0]::bigint << 16) | (ctid::text::point)[1]::bigint)::text, ',' ORDER BY id) FROM te WHERE id BETWEEN $lo AND $hi");
	my @words = split /\n/, $q->("SELECT split_part(body, ' ', 2) FROM te WHERE id BETWEEN $lo AND $hi AND id % 4 = 0 ORDER BY id");
	my $files0 = cache_files('te');
	# 1. the deletion of rows of the newest segment commits before s1 starts
	is($q->("WITH d AS (DELETE FROM te WHERE id BETWEEN $lo AND $hi RETURNING 1) SELECT count(*) FROM d"), $n, "(e) the $n rows of the newest segment are deleted, committed");
	my ($s1, $p1) = session();
	my ($s2, $p2) = session();
	$_->query_safe('SET bitbm25.test_skip_merge_lock = on') for ($s1, $s2);
	attach($s1, 'bitbm25-insert-merge-assembly');
	attach($s2, 'bitbm25-cleanup-before-merge');
	my $log0 = -s $node->logfile;
	start($s1, unit_sql('te'));
	# 2. s1 parks at -assembly, the trace naming its inputs
	parked($p1, 'bitbm25-insert-merge-assembly', '(e) s1');
	my $inputs = selected(log_since($log0), oid('te'));
	ok(defined $inputs, "(e) s1: the trace names the selected inputs ($inputs)");
	is(merge_locks('te'), 0, '(e) at the park no session holds the merge lock (page -1): neither protection is in play');
	is($q->("SELECT bitbm25.index_info('$idx'::regclass)->'pending'->>'rows'"), '0', "(e) the pending list is empty: s1's statement flushed it");
	my $g0 = generation('te');
	my $m0 = manifest('te');
	# 3. s2's VACUUM publishes an exclusion on S1, then parks
	start($s2, 'VACUUM (INDEX_CLEANUP on) te');
	parked($p2, 'bitbm25-cleanup-before-merge', '(e) s2');
	is(generation('te'), $g0 + 1, '(e) s2: the generation is G0 + 1 (the exclusion swap alone)');
	my $m1 = manifest('te');
	my @excluded = grep { !/^\d+:-:0$/ } split /,/, $m1;
	is(scalar(@excluded), 1, "(e) s2: one segment has an exclusion now: @excluded");
	my ($s1id, $ex, $count) = split /:/, $excluded[0];
	is($count, $n, "(e) s2: of the $n rows, S1 = chain $s1id");
	is(join(',', map { (split /:/)[0] } split /,/, $m1), join(',', map { (split /:/)[0] } split /,/, $m0), "(e) s2: every chain id is G0's");
	ok(scalar(grep { $_ eq $s1id } split /,/, $inputs), "(e) s2: S1 is among s1's inputs ($inputs)");
	# 4. replacement rows take the deleted rows' TIDs (VACUUM's heap pass has made them reusable)
	$q->("INSERT INTO te (body) SELECT 'replacement ' || i FROM generate_series(1, 200) i");
	my $reused = $q->("SELECT count(*) FROM te WHERE ctid = ANY (ARRAY['" . join("','", split /;/, $dead) . "']::tid[])");
	cmp_ok($reused, '>', 0, "(e) a replacement row took $reused of the deleted rows' TIDs");
	# 5. s1 wakes: its swap is refused
	resume('bitbm25-insert-merge-assembly');
	is(finish($s1), '', '(e) s1: the statement completes, no error');
	my $m = merges($s1);
	is("$m->{attempts} $m->{refused} $m->{merges}", '1 1 0', '(e) s1: counted refused, not merged');
	my $log = log_since($log0);
	like($log, qr/bitbm25 index te_idx: a merge's swap was refused \(an input or its exclusion changed\); its inputs stay output=\d+/, "(e) s1: the refusal is logged");
	my $oid = oid('te');
	like($log, qr/bitbm25 swap: index=$oid incarnation=\d+ generation=\d+ lsn=\S+ kind=merge who=inserter op=0 before=\d+ added=0 removed=0 manifest_claim_lsn=\S+ refused=1/, '(e) s1: the swap line says kind=merge added=0 removed=0 refused=1');
	is(generation('te'), $g0 + 2, '(e) s1: the generation is G0 + 2 (the refused swap publishes)');
	is(manifest('te'), $m1, "(e) s1: the segments and S1's exclusion are step 3's, judged apart from the generation");
	is(in_flight('te', 1), '', '(e) s1: no page released: the refusal published its claim unused');
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(e) s1: every page accounted for (the claimed pages are free)');
	is(join(',', strays('te', $files0)), '', '(e) s1: no cache file for the refused output');
	resume('bitbm25-cleanup-before-merge');
	is(finish($s2), '', '(e) s2: the VACUUM completes');
	# 6. none of the deleted rows is found, whatever took their TIDs
	my %gone = map { $_ => 1 } split /,/, $packed;
	my @found = map { split /,/, $q->("SELECT bitbm25.test_search('$idx'::regclass, '$_', 1000)") } @words;
	is(scalar(grep { $gone{$_} } @found), 0, '(e) test_search returns none of the deleted TIDs');
	is(join('+', map { $q->("SELECT count(*) FROM te WHERE body ==> '$_'") } @words), join('+', map { 0 } @words), '(e) and a query for their words finds no row');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	exact('te', 2, '(e)');
	$_->quit for ($s1, $s2);
}

# ---- (f) the inverse mutation (I5, I15): both protections are bypassed on purpose. s2's VACUUM
# runs with test_unlock_before_exclusion_swap on: it releases the structure lock at
# bitbm25-bulkdelete-unlocked (still holding the merge lock) and retakes it before its swap. s1,
# the inserter, bypasses the merge lock, so VACUUM's doesn't stop it: it merges S1 away while s2
# is parked. s2's ReplaceExclusions is refused atomically and VACUUM fails with exclusions-refused,
# the refused swap publishing its claims unused.
if (want('f'))
{
	my $t = fixture(name => 'tf');
	my $idx = 'tf_idx';
	my ($n) = @{ $UNIT{$LIMIT} };
	my ($lo, $hi) = (2 * ($n + 1) + 1, 2 * ($n + 1) + $n);
	my $s1id = (split /:/, (split /,/, manifest('tf'))[-1])[0];     # the newest segment, whose rows die
	my @words = split /\n/, $q->("SELECT split_part(body, ' ', 2) FROM tf WHERE id BETWEEN $lo AND $hi AND id % 4 = 0 ORDER BY id");
	$q->("DELETE FROM tf WHERE id BETWEEN $lo AND $hi");
	my ($s1) = session();
	my ($s2, $p2) = session();
	$s1->query_safe('SET bitbm25.test_skip_merge_lock = on');
	$s2->query_safe('SET bitbm25.test_unlock_before_exclusion_swap = on');
	attach($s2, 'bitbm25-bulkdelete-unlocked');
	my $g1 = generation('tf');
	start($s2, 'VACUUM (INDEX_CLEANUP on) tf');
	parked($p2, 'bitbm25-bulkdelete-unlocked', '(f) s2');
	is(generation('tf'), $g1, '(f) s2: it has published nothing yet');
	# s1's statement publishes its flush (G1 + 1), then its merge (G1 + 2), which replaces S1
	$s1->query_safe(unit_sql('tf'));
	is(join(' ', @{ merges($s1) }{qw(attempts merges)}), '1 1', '(f) s1: merged');
	ok(eventually("SELECT generation = " . ($g1 + 2) . " FROM bitbm25.measure_manifest_state('$idx'::regclass)"), '(f) s1\'s swap is visible: generation G1 + 2');
	is(scalar(grep { (split /:/)[0] == $s1id } split /,/, manifest('tf')), 0, "(f) S1 (chain $s1id) is gone from the manifest");
	my $m2 = manifest('tf');
	resume('bitbm25-bulkdelete-unlocked');
	like(finish($s2), qr/ERROR:  XX000: bitbm25 index tf_idx: the exclusions of this bulk delete were refused: a segment or its exclusion changed while they were written/, '(f) s2: VACUUM fails with exclusions-refused');
	is(generation('tf'), $g1 + 3, '(f) a third session reads G1 + 3: the refused exclusion swap published its claims unused');
	is(manifest('tf'), $m2, "(f) and the chain ids and exclusion ids are those at G1 + 2");
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(f) every page accounted for');
	$q->('VACUUM (INDEX_CLEANUP on) tf');
	my $live = $q->("SELECT sum(rows - excluded) FROM bitbm25.test_manifest('$idx'::regclass)");
	is($live, 3 * ($n + 1) + ($n + 1) - $n, "(f) a normal VACUUM then leaves the merged output without the $n rows (" . manifest('tf') . ')');
	is(join('+', map { $q->("SELECT count(*) FROM tf WHERE body ==> '$_'") } @words), join('+', map { 0 } @words), '(f) and a query for their words finds no row');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	exact('tf', 2, '(f)');
	$_->quit for ($s1, $s2);
}

# ---- (g) a held old snapshot (I7): session A reads in REPEATABLE READ while an inserter merge
# swaps. The merged inputs' pages, and the manifest the swap replaced, stay retired while A's
# snapshot is open, through two VACUUMs, and are freed (and reused) once it ends.
if (want('g'))
{
	my $t = fixture(name => 'tg');
	my $idx = 'tg_idx';
	my $word = term('tg', 2);
	my ($a) = session();
	$a->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
	my $before = $a->query_safe("SELECT count(*) FROM tg WHERE body ==> '$word'");
	my ($s1, $p1) = session();
	attach($s1, 'bitbm25-insert-merge-before-lock');
	my $log0 = -s $node->logfile;
	start($s1, unit_sql('tg'));
	parked($p1, 'bitbm25-insert-merge-before-lock', '(g) s1');
	my $retired0 = $q->("SELECT coalesce(string_agg(chain_id || '|' || pages, E'\n' ORDER BY ord), '') FROM (SELECT *, row_number() OVER () ord FROM bitbm25.test_retired('$idx'::regclass)) r");
	# the inputs' ids and pages, captured before publication
	my @inputs = split /,/, selected(log_since($log0), oid('tg')) // die '(g) no selected line';
	my %pages = map { split /\|/ } split /\n/, $q->("SELECT chain_id || '|' || pages FROM bitbm25.test_manifest('$idx'::regclass) WHERE chain_id IN (" . join(',', @inputs) . ')');
	is(scalar(keys %pages), scalar(@inputs), '(g) the inputs are in the manifest at -before-lock: ' . join(' ', map { "$_=$pages{$_}" } sort keys %pages));
	my ($manifest_pages) = $q->("SELECT pages FROM bitbm25.test_chains('$idx'::regclass) WHERE kind = 'manifest'");
	resume('bitbm25-insert-merge-before-lock');
	is(finish($s1), '', '(g) s1: the statement completes');
	is(merges($s1)->{merges}, 1, '(g) s1: the merge published');
	my $retired = sub { $q->("SELECT coalesce(string_agg(chain_id || '|' || pages, E'\n' ORDER BY ord), '') FROM (SELECT *, row_number() OVER () ord FROM bitbm25.test_retired('$idx'::regclass)) r") };
	my @now = split /\n/, $retired->();
	my %had = map { $_ => 1 } split /\n/, $retired0;
	my @new = grep { !$had{$_} } @now;
	is(join(' ', sort grep { !/^0\|/ } @new), join(' ', sort map { "$_|$pages{$_}" } @inputs), "(g) test_retired lists exactly the inputs' pages under their chain ids");
	my @zero = grep { /^0\|/ } @new;
	is(scalar(@zero), 1, '(g) and the manifest the swap replaced, apart under chain id 0 (the flush swap\'s was retired before the park)');
	is(scalar(expand((split /\|/, $zero[0])[1])), $manifest_pages, "(g) with its $manifest_pages pages");
	$q->("ALTER INDEX $idx SET (target_segment_count = 4096)");    # VACUUM merges nothing: the retired list is the cases'
	$q->("VACUUM tg") for 1 .. 2;
	my %still = map { $_ => 1 } map { expand((split /\|/)[1]) } split /\n/, $retired->();
	is(scalar(grep { !$still{$_} } map { expand($_) } values %pages), 0, '(g) two VACUUMs leave every input page retired: A\'s snapshot holds the horizon');
	is($a->query_safe("SELECT count(*) FROM tg WHERE body ==> '$word'"), $before, '(g) A answers as it did');
	is($a->query_safe("SELECT bitbm25.test_check('$idx'::regclass, '$word')"), 'ok', '(g) A answers exactly, as the heap does under its snapshot');
	$a->query_safe('COMMIT');
	my %free0 = map { $_ => 1 } split /,/, $q->("SELECT bitbm25.test_free_pages('$idx'::regclass)");
	$q->("VACUUM tg");
	my %free1 = map { $_ => 1 } split /,/, $q->("SELECT bitbm25.test_free_pages('$idx'::regclass)");
	my @input_pages = map { expand($_) } values %pages;
	is(scalar(grep { $free0{$_} } @input_pages), 0, '(g) the input pages were not free before');
	is(scalar(grep { !$free1{$_} } @input_pages), 0, '(g) after A commits, VACUUM frees every one of them');
	$q->(unit_sql('tg'));
	my @newest = expand($q->("SELECT pages FROM bitbm25.test_manifest('$idx'::regclass) ORDER BY chain_id DESC LIMIT 1"));
	cmp_ok(scalar(grep { $free1{$_} } @newest), '>', 0, '(g) and a later insert reuses some of them');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($a, $s1);
}

# ---- (h) three indexes merging at once: three granted merge locks (page -1), all three swap
if (want('h'))
{
	my @t = map { fixture(name => "th$_") } 1 .. 3;
	my $point = 'bitbm25-insert-merge-assembly';
	$q->("SELECT injection_points_attach('$point', 'wait')");    # for every backend: one name, three parked
	my (@s, @p);
	for (0 .. 2) { my ($s, $p) = session(); push @s, $s; push @p, $p }
	my @before = map { segments($_) } @t;
	start($s[$_], unit_sql($t[$_])) for 0 .. 2;
	parked($p[$_], $point, "(h) s" . ($_ + 1)) for 0 .. 2;
	is($q->("SELECT count(*) FROM pg_locks WHERE locktype = 'page' AND page = -1 AND mode = 'ExclusiveLock' AND granted AND relation IN (" . join(',', map { "'${_}_idx'::regclass" } @t) . ')'), 3, '(h) three granted page -1 locks, one on each index');
	resume($point, 3);
	is(finish($s[$_]), '', "(h) s" . ($_ + 1) . ': the statement completes') for 0 .. 2;
	for (0 .. 2)
	{
		is(join(' ', @{ merges($s[$_]) }{qw(attempts merges)}), '1 1', '(h) index ' . ($_ + 1) . ': its merge published');
		is(segments($t[$_]), $before[$_], '(h) index ' . ($_ + 1) . ": a flushed segment and a merge: $before[$_] segments");
		$q->("SELECT bitbm25.verify('$t[$_]_idx'::regclass)");
	}
	is(merge_locks($t[0]) + merge_locks($t[1]) + merge_locks($t[2]), 0, '(h) and the locks are released');
	$_->quit for @s;
}

# ---- (i) no room for the claim (claim_defers; C17, M4): s1's flushing statement parks at
# -assembly, after its own flush; only then session F fills the metapage's in-flight list. The
# claim's first hold finds no room: nothing is claimed, no chain id taken, no ERROR.
if (want('i'))
{
	my $t = fixture(name => 'ti');
	my $idx = 'ti_idx';
	my ($s, $p) = session();
	attach($s, 'bitbm25-insert-merge-assembly');
	start($s, unit_sql('ti'));
	parked($p, 'bitbm25-insert-merge-assembly', '(i) s1');
	my ($f) = session();
	$f->query_safe('BEGIN');
	my $filler = $f->query_safe("SELECT bitbm25.test_fill_in_flight('$idx'::regclass, 128)");
	isnt($filler, '', '(i) F filled the metapage after s1 parked');
	my $next = $q->("SELECT bitbm25.test_next_chain_id('$idx'::regclass)");
	resume('bitbm25-insert-merge-assembly');
	is(finish($s), '', '(i) s1: the statement completes, no ERROR');
	my ($m, $l) = (merges($s), last_merge($s));
	is($l->{outcome}, 'deferred_planning', '(i) the outcome is deferred_planning');
	is($m->{deferred_planning}, 1, '(i) counted once');
	is("$l->{chain_ids_taken}|$l->{claimed_pages}|$l->{holds}", '0||0', '(i) nothing claimed: no chain id taken, no pages, no hold that recorded');
	is($q->("SELECT bitbm25.test_next_chain_id('$idx'::regclass)"), $next, '(i) test_next_chain_id is unchanged (RC-I1)');
	is(scratch_files(), '', '(i) the scratch directory is empty');
	is($m->{merges}, 0, '(i) no merge');
	$f->query_safe('ROLLBACK');
	$q->("SELECT bitbm25.test_reclaim_in_flight('$idx'::regclass)");
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(i) every page accounted for once F ended and its filler was reclaimed');
	$_->quit for ($s, $f);
}

# ---- (j) extending outside the hold (C3; R14), on an output over 64 pages from an empty free list:
# s1 parks at bitbm25-merge-claim-pre-extending, after its first extension call, holding neither
# the metapage nor the extension lock. A reader's query and a second session's flush complete
# meanwhile, the flush's own claim taking blocks s1 extended. s1 wakes: its next hold records what
# is left and the claim repeats for the rest.
if (want('j'))
{
	my $t = fixture(name => 'tj', limit => 262144, segments => 1);    # the flush and S1: two inputs, 96 pages
	my $idx = 'tj_idx';
	is($q->("SELECT bitbm25.test_free_pages('$idx'::regclass)"), '', '(j) the free list is empty');
	my $point = 'bitbm25-merge-claim-pre-extending';
	my ($s1, $p1) = session();
	attach($s1, $point);
	my ($r) = session();
	$r->query_safe("SET statement_timeout = '10s'");
	my ($s2) = session();
	my $blocks = sub { $q->("SELECT pg_relation_size('$idx'::regclass) / 8192") };
	start($s1, unit_sql('tj', 262144));
	parked($p1, $point, '(j) s1');
	my $file0 = $blocks->();
	my $meta0 = $q->("SELECT bitbm25.test_blocks('$idx'::regclass)");
	cmp_ok($file0, '>', $meta0, "(j) s1's extended blocks are past meta.blocks ($file0 > $meta0)");
	is($r->query_safe("SELECT count(*) FROM tj WHERE body ==> '" . term('tj', 2) . "'"), '1', "(j) a reader's query completes while s1 is parked");
	$s2->query_safe(unit_sql('tj', 262144));
	is($s2->{stderr}, '', "(j) a second session's flushing statement completes");
	is(merges($s2)->{skipped_busy}, 1, '(j) its own merge was skipped: s1 holds the merge lock');
	my @flushed = expand($q->("SELECT pages FROM bitbm25.test_manifest('$idx'::regclass) ORDER BY chain_id DESC LIMIT 1"));
	cmp_ok($blocks->() - $file0, '<', scalar(@flushed), "(j) the flush's claim took blocks s1 extended: the file grew by " . ($blocks->() - $file0) . ' blocks, under its ' . scalar(@flushed) . ' pages');
	cmp_ok($q->("SELECT bitbm25.test_blocks('$idx'::regclass)"), '>', $meta0, '(j) while meta.blocks did');
	resume($point);
	is(finish($s1), '', '(j) s1: the statement completes');
	my $l = last_merge($s1);
	is($l->{outcome}, 'merged', '(j) s1 merged');
	my @claimed = split /,/, $l->{claimed_pages};
	cmp_ok($l->{holds}, '>=', 2, "(j) its claim took $l->{holds} holds");
	my @out = expand($q->("SELECT pages FROM bitbm25.test_manifest('$idx'::regclass) WHERE chain_id = (SELECT max(chain_id) FROM bitbm25.test_manifest('$idx'::regclass) WHERE rows > 100)"));
	is(scalar(@claimed), scalar(@out), '(j) the claim covers the output\'s exact length (' . scalar(@out) . ' pages)');
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(j) test_page_accounting is exact');
	is($blocks->(), $q->("SELECT bitbm25.test_blocks('$idx'::regclass)"), '(j) no block lies past meta.blocks after the swap');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($s1, $r, $s2);
}

# ---- (k) an over-budget run comes back (I12, I19): a REPEATABLE READ session holds retired runs
# while swaps grow the manifest's retired list (test_republish: the descriptor published again, the
# old schema chain and the old manifest retired each time); the run's
# estimate, whose AM terms grow with the manifest (R14), is read from test_prepare_run with the
# large manifest and the small one, and maintenance_work_mem is set between them. The attempt
# (test_insert_merge: aminsertcleanup's, on the index as it stands) leaves the run over budget.
# The session commits and a recycling swap shrinks the manifest; with nothing else changed, the
# next attempt prepares the run again (prepares + 1) and merges it. Then a run refused at 1 MB
# merges after SET maintenance_work_mem = '1GB'.
if (want('k'))
{
	my $t = fixture(name => 'tk', merge => 0);
	my $idx = 'tk_idx';
	my ($s1) = session();
	my $newest2 = sub { $q->("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('$idx'::regclass) ORDER BY chain_id DESC LIMIT 2) s") };
	my $estimate = sub { $q->("SELECT bitbm25.test_prepare_run('$idx'::regclass, ARRAY[" . $newest2->() . "]::int8[])") };
	# what admission asks of a run: the engine's and the AM's terms, and FIXED_BYTES (4 MiB) for the rest
	my $FIXED = 4 << 20;
	my $small = $estimate->();
	my ($a) = session();
	$a->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM tk');
	my ($retired0) = $q->("SELECT count(*) FROM bitbm25.test_retired('$idx'::regclass)");
	$q->("SELECT bitbm25.test_republish('$idx'::regclass)") for 1 .. 300;
	my $retired = $q->("SELECT count(*) FROM bitbm25.test_retired('$idx'::regclass)");
	cmp_ok($retired, '>=', $retired0 + 300, "(k) A's snapshot holds $retired retired entries ($retired0 before)");
	# the new descriptor is cold in this backend until one of its rows reads it (finding 1)
	$s1->query_safe("INSERT INTO tk (body) VALUES ('warm')");
	my $large = $estimate->();
	cmp_ok($large, '>', $small + 200_000, "(k) the run's estimate grows with the manifest: $small -> $large bytes");
	my $kb = int((($small + $large) / 2 + $FIXED) / 1024);
	cmp_ok($kb * 1024, '>', $small + $FIXED, "(k) maintenance_work_mem = ${kb}kB fits the run with the small manifest ($small + 4 MiB)");
	cmp_ok($kb * 1024, '<', $large + $FIXED, "(k) and not with the large one ($large + 4 MiB)");
	$s1->query_safe("SET maintenance_work_mem = '${kb}kB'");
	my $m0 = merges($s1);
	$s1->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	my ($m1, $l1) = (merges($s1), last_merge($s1));
	is(join(' ', $l1->{outcome}, $m1->{left_over_budget} - $m0->{left_over_budget}, $m1->{prepares} - $m0->{prepares}, $m1->{merges} - $m0->{merges}), 'no_run 1 1 0', '(k) the attempt prepared the run and left it over budget: no merge');
	$a->query_safe('COMMIT');
	$q->("SELECT bitbm25.test_recycle('$idx'::regclass)");
	is($q->("SELECT count(*) FROM bitbm25.test_retired('$idx'::regclass)"), 1, '(k) the session committed and a recycling swap emptied the retired list (but for the manifest it replaced itself)');
	cmp_ok($estimate->(), '<=', $small, '(k) the run\'s estimate is no more than the small manifest\'s');
	$s1->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	my ($m2, $l2) = (merges($s1), last_merge($s1));
	is(join(' ', $l2->{outcome}, $m2->{prepares} - $m1->{prepares}, $m2->{merges} - $m1->{merges}), 'merged 1 1', '(k) the next attempt prepared the run again (prepares + 1) and merged it');
	# a run refused at 1 MB, then at 6 MB (past the planning floor, under the run's need), merges once
	# the setting allows it
	$q->(unit_sql('tk')) for 1 .. 2;    # the index merges nothing on insert: two segments to merge
	$s1->query_safe("SET maintenance_work_mem = '1MB'");
	my $m3 = merges($s1);
	$s1->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	my ($m4, $l4) = (merges($s1), last_merge($s1));
	is(join(' ', $l4->{outcome}, $l4->{refusal}), 'deferred_planning planning-floor', '(k) at 1 MB the attempt defers: the planning floor alone is over budget');
	$s1->query_safe("SET maintenance_work_mem = '6MB'");
	$s1->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	my ($m5, $l5) = (merges($s1), last_merge($s1));
	is(join(' ', $l5->{refusal}, $m5->{left_over_budget} - $m4->{left_over_budget}, $m5->{merges} - $m4->{merges}), 'over-budget 1 0', "(k) at 6 MB the run is left over budget (the attempt ends $l5->{outcome})");
	$s1->query_safe("SET maintenance_work_mem = '1GB'");
	$s1->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	my ($m6, $l6) = (merges($s1), last_merge($s1));
	is(join(' ', $l6->{outcome}, $m6->{merges} - $m5->{merges}), 'merged 1', '(k) and merges after SET maintenance_work_mem = 1GB');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($s1, $a);
}

# ---- (a), the poll gap (I29): with trace_swaps on in a measure build the attempt logs the largest
# interval between two of its checks (`max_check_gap_us` of the `phase=end` line), its clock
# restarted after every injection point, so a park is no gap: an attempt parked for 2.5 s logs a
# gap far under that. The unparked runs' gaps are ledgered, with their output sizes (the plan's
# 64 MB output is the release gates' run; the bound itself is on work, `stop_gap_bounded`).
if (want('gap'))
{
	for my $point ('bitbm25-insert-merge-assembly', 'bitbm25-insert-merge-copy')
	{
		my $t = fixture();
		my ($s, $pid) = session();
		attach($s, $point);
		my $log0 = -s $node->logfile;
		start($s, unit_sql($t));
		parked($pid, $point, "(a) poll gap, $point");
		ok(eventually("SELECT clock_timestamp() - query_start > interval '2500 ms' FROM pg_stat_activity WHERE pid = $pid"), "(a) poll gap: parked for over 2.5 s at $point");
		resume($point);
		is(finish($s), '', '(a) poll gap: the statement completes');
		my ($gap) = log_since($log0) =~ /phase=end outcome=merged max_check_gap_us=(\d+)/;
		ok(defined $gap, '(a) poll gap: the attempt logs its largest gap');
		cmp_ok($gap // 1e9, '<', 1_000_000, "(a) poll gap: the park is no check gap (the gap is $gap us after a park of over 2.5 s)");
		$s->quit;
	}
	my $big = fixture(limit => 4194304, segments => 1);
	my ($s) = session();
	$s->query_safe("SET maintenance_work_mem = '1GB'");
	my $log0 = -s $node->logfile;
	$s->query_safe(unit_sql($big, 4194304));
	my $l = last_merge($s);
	my ($gap) = log_since($log0) =~ /phase=end outcome=\w+ max_check_gap_us=(\d+)/;
	is($l->{outcome}, 'merged', '(a) poll gap: an unparked merge of a large output');
	note("LEDGER (a) poll gap: unparked merge, output $l->{output_bytes} bytes: max_check_gap_us=$gap");
	$s->quit;
}

done_testing();
