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
#   (l) no block jumped: three claims past each other's extensions, from an empty free list
#   (m) a fragmented free list under eight concurrent flushes while a merge's claim is parked
#   (n) the manifest grows before the claim; (o) before the swap
#   (p) repeated cancellations of a claim extend the file by its length, once
#   (q) each kind of stop adds one to one outcome
#   (r) errors at each boundary, after the transaction: the claims a dead writer leaves
#   (s) the manifest claim's holds   (t) an empty admitted hold, then a cancel
#   (u) a later hold refused: the first hold's pages stay with their owner
# Every park is confirmed from pg_stat_activity.wait_event (the point's own name) before the test
# acts on it (RC-I17). No sleep is a synchronization: the only waits are bounded polls.
# Development aids, unset in a full run: T51_CASES=matrix,walk,deferred,gap,b,c,d,e,f,g,h,i,j,k runs
# those blocks only (also l,m,n,o,p,q,r,s,t,u); T51_POINT=<part of a point's name> and T51_HOW=cancel|timeout narrow (a)'s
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
# times over and three seconds more, so the timer fires after the park and before the wake. No timer
# is sure to: a machine that stalls for longer (other agents' builds stalled one for 3.8 s) fires it
# before the park, and the statement ends 57014 without parking. That try is dropped and the case
# runs again with twice the timer, `$TRIES` tries at most (`early_timeout`). The timer is SET LOCAL,
# so that it ends with the statement's transaction and the session's later statements run without it.
my %reach;     # seconds from the statement's start to each park, as the cancel cases saw it
sub timeout_ms { int(3000 * ($reach{$_[0]} // 1)) + 3000 }
my $TRIES = 4;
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

# A timeout case's statement, started in session `$s` (backend `$pid`) inside a transaction with a
# timer of `$timer` ms, ended before it parked at `$point`: its transaction is aborted, the timer's
# 57014 its error. True then, and the try's session ended, when try `$try` is not the last: the case
# runs again with twice the timer. False once it parks (or when it does neither within PARK_SECS,
# which `parked` then fails), on the last try, and for a cancel case.
sub early_timeout
{
	my ($s, $pid, $point, $how, $try, $timer, $label) = @_;
	return 0 unless $how eq 'timeout' && $try < $TRIES;
	return 0 unless eventually("SELECT wait_event = '$point' OR state = 'idle in transaction (aborted)' FROM pg_stat_activity WHERE pid = $pid");
	return 0 if $q->("SELECT state FROM pg_stat_activity WHERE pid = $pid") ne 'idle in transaction (aborted)';
	like(finish($s), qr/ERROR:  57014: canceling statement due to statement timeout/, "$label: try $try: the timer ($timer ms) fired before the park; the case runs again with twice the timer");
	$s->quit;
	return 1;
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

# a polled condition (a SQL boolean on the main session), within PARK_SECS (and `$more` seconds)
sub eventually
{
	my ($sql, $more) = @_;
	my $until = time + $PARK_SECS + ($more // 0);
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
sub exact { my ($t, $id, $what) = @_; is($q->("SELECT bitbm25.test_check('${t}_idx'::regclass, '" . term($t, $id) . "')"), 'ok', "$what: the index answers as the heap does (a word of row $id)") }

# ---- helpers of (l) to (u) ----

# one statement of session `$s` run to its end (stdout and stderr, which it clears)
sub finish_out
{
	my ($s) = @_;
	my ($out) = $s->query(q{SELECT 'finished'});
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return ($out, $err);
}
# a statement's stderr, whatever it was (a NOTICE included), cleared
sub run
{
	my ($s, $sql) = @_;
	$s->query($sql);
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}
sub cap { $q->("SELECT bitbm25.index_info('$_[0]_idx'::regclass)->'metapage'->>'capacity'") }
sub file_blocks { $q->("SELECT pg_relation_size('$_[0]_idx'::regclass) / 8192") }
sub meta_blocks { $q->("SELECT bitbm25.test_blocks('$_[0]_idx'::regclass)") }
sub next_chain { $q->("SELECT bitbm25.test_next_chain_id('$_[0]_idx'::regclass)") }
sub free_pages { split /,/, $q->("SELECT bitbm25.test_free_pages('$_[0]_idx'::regclass)") }
# every record of the metapage's in-flight list, `owner:pages` each, in owner order
sub all_in_flight { my ($t) = @_; $q->("SELECT coalesce(string_agg(owner || ':' || pages, ' ' ORDER BY owner, pages), '') FROM bitbm25.test_in_flight('${t}_idx'::regclass)") }
# `test_write_claimed`'s statement: len bytes through a claim of the index
sub wc { "SELECT claim, holds, total, extended, readback_ok FROM bitbm25.test_write_claimed('$_[0]_idx'::regclass, $_[1])" }
# the row `wc` printed in `$out`: claim, holds, pages, extended, read-back
sub wc_row { my ($out) = @_; my @r = $out =~ /^(\d+)\|(\d+)\|(\d+)\|(\d+)\|([tf])$/m or return (); return @r }
# the claim holds `$s` recorded since its last call (the setting bitbm25.test_claim_trace is on in it)
sub claim_rows { decode_json($_[0]->query_safe("SELECT coalesce(json_agg(row_to_json(h) ORDER BY claim, hold), '[]') FROM bitbm25.test_claim_holds() h")) }
sub pages_in { scalar(grep { length } split /,/, $_[0]) }
# the nine outcomes of `backend_merges` sum to its attempts (I32)
my @OUTCOMES = qw(merges no_run deferred_planning skipped_busy output_over_cap interrupted publish_busy refused errored);
sub outcome_sum { my ($m) = @_; my $n = 0; $n += $m->{$_} for @OUTCOMES; $n }
# the attempt between `$m0` and `$m1` (backend_merges rows) counted exactly one outcome, `$name`
sub one_outcome
{
	my ($label, $m0, $m1, $name) = @_;
	my %d = map { $_ => $m1->{$_} - $m0->{$_} } ('attempts', @OUTCOMES);
	is(join(' ', map { "$_=$d{$_}" } grep { $d{$_} } sort keys %d), join(' ', sort("attempts=1", "$name=1")), "$label: one attempt, counted $name and nothing else");
	is($m1->{attempts}, outcome_sum($m1), "$label: attempts is the sum of the outcomes");
}

# What admission asks of the run `calibrate` times, and how far the manifest has to grow to make it
# refuse: a table of its own, three segments and a flush (merging off), the newest two segments'
# estimate (test_prepare_run) and the manifest's size (an attempt that defers at the planning floor
# records it) before and after `k` calls of test_fragment_free(800) (the free list's runs are 8
# bytes each), `k` the fewest that raise the estimate by 200 kB. Cached by the segments' size.
my %calibrated;
sub calibrate
{
	my ($limit) = @_;
	return @{ $calibrated{$limit} } if $calibrated{$limit};
	my $c = fixture(segments => 3, merge => 0, limit => $limit);
	my $cidx = "${c}_idx";
	$q->(unit_sql($c, $limit));
	my $newest2 = sub { $q->("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('$cidx'::regclass) ORDER BY chain_id DESC LIMIT 2) s") };
	my $estimate = sub { $q->("SELECT bitbm25.test_prepare_run('$cidx'::regclass, ARRAY[" . $newest2->() . "]::int8[])") };
	my ($s) = session();
	$s->query_safe("SET maintenance_work_mem = '1MB'");
	my $bytes = sub { $s->query_safe("SELECT bitbm25.test_insert_merge('$cidx'::regclass)"); last_merge($s)->{manifest_bytes} };
	my ($e0, $m0) = ($estimate->(), $bytes->());
	my ($k, $e1, $m1) = (0, $e0, $m0);
	while ($e1 < $e0 + 200_000)
	{
		die "calibrate: the estimate never grew ($e0 -> $e1 after $k calls)" if ++$k > 40;
		$q->("SELECT bitbm25.test_fragment_free('$cidx'::regclass, 800)");
		($e1, $m1) = ($estimate->(), $bytes->());
	}
	$s->quit;
	$q->("DROP TABLE $c");
	$calibrated{$limit} = [$e0, $e1, $m0, $m1, $k];
	return ($e0, $e1, $m0, $m1, $k);
}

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
	my $key = $c->{point} . $c->{holds};
	my ($t, $idx, $s, $pid, $timeout_ms, $flushes0, $xid, $segments0, $files0, $log0, $began);
	for my $try (1 .. $TRIES)
	{
		$t = fixture(limit => $two ? 262144 : $LIMIT, retire => $two);
		$idx = "${t}_idx";
		($s, $pid) = session();
		attach($s, $c->{point});
		$timeout_ms = timeout_ms($key) * 2**($try - 1);
		$flushes0 = $s->query_safe('SELECT bitbm25.backend_flushes()');
		$xid = $s->query_safe('BEGIN; SELECT pg_current_xact_id()');
		$s->query_safe("SET LOCAL statement_timeout = $timeout_ms") if $how eq 'timeout';
		($segments0, $files0, $log0) = (segments($t), cache_files($t), -s $node->logfile);
		is(in_flight($t, 1), '', "$label: nothing released before");
		$began = time;
		start($s, unit_sql($t, $two ? 262144 : $LIMIT));
		last unless early_timeout($s, $pid, $c->{point}, $how, $try, $timeout_ms, $label);
		$q->("SELECT bitbm25.verify('$idx'::regclass)");
		$q->("DROP TABLE $t");
	}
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
		ok(eventually("SELECT clock_timestamp() - query_start > interval '" . ($timeout_ms + 200) . " ms' FROM pg_stat_activity WHERE pid = $pid", $timeout_ms / 1000), "$label: the statement has outlived statement_timeout ($timeout_ms ms) while parked");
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
	my ($t, $idx, $pages, $s, $pid, $timer, $probes0, $log0, $began);
	for my $try (1 .. $TRIES)
	{
		$t = fixture();
		$idx = "${t}_idx";
		$q->("SELECT bitbm25.test_fragment_free('$idx'::regclass, 800)") for 1 .. 4;
		($pages) = $q->("SELECT pages FROM bitbm25.test_chains('$idx'::regclass) WHERE kind = 'manifest'");
		cmp_ok($pages, '>=', 4, "$label: the manifest has $pages pages");
		($s, $pid) = session();
		attach($s, 'bitbm25-insert-merge-walk');
		$s->query_safe('SET bitbm25.test_walk_stride = 2');
		$timer = timeout_ms('walk') * 2**($try - 1);
		$probes0 = merges($s)->{probes};
		$log0 = -s $node->logfile;
		$s->query_safe('BEGIN');
		$s->query_safe("SET LOCAL statement_timeout = $timer") if $how eq 'timeout';
		$began = time;
		start($s, unit_sql($t));
		last unless early_timeout($s, $pid, 'bitbm25-insert-merge-walk', $how, $try, $timer, $label);
		$q->("SELECT bitbm25.verify('$idx'::regclass)");
		$q->("DROP TABLE $t");
	}
	parked($pid, 'bitbm25-insert-merge-walk', $label);
	$reach{walk} = time - $began if $how eq 'cancel';
	if ($how eq 'cancel')
	{
		$q->("SELECT pg_cancel_backend($pid)");
	}
	else
	{
		ok(eventually("SELECT clock_timestamp() - query_start > interval '" . ($timer + 200) . " ms' FROM pg_stat_activity WHERE pid = $pid", $timer / 1000), "$label: the statement has outlived statement_timeout ($timer ms)");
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
# savepoint rolls back and the transaction commits; F rolls back. A VACUUM, with s1's rolled-back
# rows to exclude, then succeeds on that metapage: it frees the claims of writers that ended before
# it claims pages for its exclusions (Task 10 fix 5, E1), so exactly s1's and F's records leave
# flight, every page is accounted for, and U's claim stays listed and not free.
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
	my $fxid = $f->query_safe('BEGIN; SELECT pg_current_xact_id()');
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
	# a VACUUM, not the swap alone: s1's rolled-back rows are in the index (its flush published),
	# so the bulk delete claims pages for their exclusions, with the metapage's reserve kept
	my $sxid = $q->("SELECT owner FROM bitbm25.test_in_flight('$idx'::regclass) WHERE owner NOT IN ($uxid, $fxid, 0, 1)");
	# the rows the index counts live: its segments' rows less their exclusions, and the pending list's
	my $indexed = "SELECT (SELECT coalesce(sum(rows - excluded), 0) FROM bitbm25.test_manifest('$idx'::regclass)) + (bitbm25.index_info('$idx'::regclass)->'pending'->>'rows')::bigint - (SELECT count(*) FROM $t)";
	cmp_ok($q->($indexed), '>', 0, "(a) deferred: the index holds s1's rolled-back rows");
	my ($rc, $out, $err) = $node->psql('postgres', "VACUUM $t");
	is($rc, 0, '(a) deferred: VACUUM succeeds on the metapage the dead writers filled') or diag $err;
	is($q->($indexed), '0', "(a) deferred: and excluded s1's rolled-back rows (or merged them away): the index counts the table's rows");
	is(all_in_flight($t), "$uxid:$upages", "(a) deferred: s1's ($sxid) and F's ($fxid) records left flight, U's claim is still listed");
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', "(a) deferred: and every page is accounted for (s1's captured pages and F's filler free or reused)");
	my %free1 = map { $_ => 1 } split /,/, $q->("SELECT bitbm25.test_free_pages('$idx'::regclass)");
	is(scalar(grep { $free1{$_} } split /,/, $upages), 0, "(a) deferred: and U's pages are not free");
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
	# a word of the row the statement makes at $from + 3, from that row's own text (the heap will not hold it)
	my $aborted = $q->("SELECT w FROM regexp_split_to_table(bitbm25.test_entropy_text($from + 3, 2000), ' ') w WHERE length(w) >= 5 LIMIT 1");
	my $f0 = $s->query_safe('SELECT bitbm25.backend_flushes()');
	$s->query(qq{INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = } . ($from + $n) . qq{ THEN $big ELSE 2000 END) || CASE WHEN i = $to THEN (1 \/ (i - $to))::text ELSE '' END FROM generate_series($from, $to) i});
	like($s->{stderr}, qr/ERROR:  22012: division by zero/, '(b) the statement errors on its last row');
	$s->{stderr} = '';
	is($s->query_safe('SELECT bitbm25.backend_flushes()') - $f0, 1, '(b) after it flushed');
	my $m = merges($s);
	is($m->{attempts}, 0, '(b) no attempt was made');
	is(segments($t), 4, '(b) the flush stays: its segment is published');
	is($q->("SELECT count(*) FROM $t WHERE id >= $from"), '0', '(b) none of the aborted rows is in the table');
	like($aborted, qr/^[a-z]{5,}$/, "(b) an aborted row's word, from its own text: $aborted");
	is($q->("SELECT bitbm25.test_check('$idx'::regclass, '$aborted')"), 'ok', "(b) an aborted row: the index answers for its word as the heap does");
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
	is($q->("SELECT bitbm25.test_twin_rows('$idx'::regclass, '${t}_off'::regclass, " . tin_array(checked($t)) . ", true)"), 'ok', '(c) the merged index answers as its merge-off twin does on every row: rows and score bits (I5)');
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
	is(exact_all($idx, undef, checked('tf')), '', '(f) the index answers as the heap does on every row: its rows, and the top ten\'s scores');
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
	my $in_a = sub { $a->query_safe($_[0]) };
	is(exact_all($idx, $in_a, checked('tg', $in_a)), '', '(g) A answers exactly on every row it sees, as the heap does under its snapshot');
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

# ---- (l) no block jumped (R14, round 3; I30, I42), from an empty free list. Three claims past each
# other's extensions, each of `test_write_claimed`, whose first call the case reads from the
# claim's own rows (`extend_calls`) and fails, never passes, if s1's first call extended fewer than
# 64 blocks. B is meta.blocks.
#   1. s1 (200 pages) records nothing in its first hold, saves the watermark B, and parks at
#      bitbm25-claim-pre-extending after its first extension call: 64 blocks from B on, past
#      meta.blocks, no lock held.
#   2. s3 (60 pages) takes 60 of them (extended 0).
#   3. s2 (64 pages), one hold, takes the other 4 and must extend 60: it parks at
#      bitbm25-extend-sized inside its hold, holding the exclusive metapage and the extension lock.
#   4. s1 is woken. It reads no metapage: its next call asks min(64, 200 - (B + 64 - B)) = 64 from its
#      saved watermark and a lockless size, and ExtendBufferedRelBy waits for the extension lock: the
#      case sees that wait in pg_locks (s1's extend lock not granted) and pg_stat_activity
#      (Lock/extend), not an LWLock wait on the metapage. Then s2 is woken.
# After both: nothing unaccounted, nothing past meta.blocks, the three claims exact, s2's extension
# 60, the file longer by exactly their 324 pages, and s1's claim of three holds, none extending
# more than 64. RED: with extend's size read before its lock, s2 parks before taking it, s1's call
# extends 64 during the park, and s2's meta.blocks jumps them.
if (want('l'))
{
	my $t = fixture(name => 'tl', segments => 1, merge => 0);
	my $idx = 'tl_idx';
	my $cap = cap($t);
	my $point = 'bitbm25-claim-pre-extending';
	is($q->("SELECT bitbm25.test_free_pages('$idx'::regclass)"), '', '(l) the free list is empty');
	my $B = meta_blocks($t);
	is(file_blocks($t), $B, "(l) the file ends at meta.blocks ($B)");
	my ($s1, $p1) = session();
	my ($s2, $p2) = session();
	my ($s3) = session();
	$_->query_safe('SET bitbm25.test_claim_trace = on') for ($s1, $s2, $s3);
	attach($s1, $point);
	attach($s2, 'bitbm25-extend-sized');
	start($s1, wc($t, 200 * $cap));
	parked($p1, $point, '(l) s1');
	is(file_blocks($t) - meta_blocks($t), 64, "(l) s1's first call extended 64 blocks, past meta.blocks");
	is(in_flight($t, $q->("SELECT backend_xid FROM pg_stat_activity WHERE pid = $p1")), '', '(l) s1 recorded nothing in its first hold');
	is($q->("SELECT count(*) FROM pg_locks WHERE pid = $p1 AND locktype = 'extend'"), 0, '(l) s1 holds no extension lock at the park');
	my @r3 = wc_row($s3->query_safe(wc($t, 60 * $cap)));
	is("@r3[1 .. 4]", '1 60 0 t', '(l) s3 took 60 of them in one hold, extending nothing');
	start($s2, wc($t, 64 * $cap));
	parked($p2, 'bitbm25-extend-sized', '(l) s2');
	resume($point);
	ok(eventually("SELECT count(*) = 1 FROM pg_locks WHERE pid = $p1 AND locktype = 'extend' AND NOT granted"), "(l) s1's extend lock is not granted: it waits for s2's, in pg_locks");
	is($q->("SELECT wait_event_type || '/' || coalesce(wait_event, '') FROM pg_stat_activity WHERE pid = $p1"), 'Lock/extend', '(l) and pg_stat_activity shows Lock/extend, not an LWLock on the metapage');
	resume('bitbm25-extend-sized');
	my ($out2, $err2) = finish_out($s2);
	my ($out1, $err1) = finish_out($s1);
	is("$err1$err2", '', '(l) both claims complete');
	my @r2 = wc_row($out2);
	my @r1 = wc_row($out1);
	is("@r2[1 .. 4]", '1 64 60 t', '(l) s2: one hold, 64 pages, extended 60');
	is("@r1[1 .. 4]", '3 200 264 t', '(l) s1: three holds, 200 pages, 264 blocks extended (200 outside holds, 64 in one)');
	is(file_blocks($t) - $B, 324, '(l) the file grew by exactly the three claims\' 324 pages');
	is(meta_blocks($t), file_blocks($t), '(l) no block lies past meta.blocks');
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(l) test_page_accounting shows none unaccounted');
	my %by = (s1 => claim_rows($s1), s2 => claim_rows($s2), s3 => claim_rows($s3));
	my @h1 = @{ $by{s1} };
	is(scalar(@h1), 3, '(l) s1 made three holds');
	is(join('|', map { pages_in($_->{recorded}) } @h1), '0|140|60', "(l) s1's holds recorded 0, then the 76 blocks past meta.blocks and 64 more, then the last 60");
	is(join('|', map { $_->{hold_extended} } @h1), '0|64|0', "(l) and s1's extension in holds is 64 at most, once");
	is((sort { $b <=> $a } map { $_->{hold_extended} } @h1)[0], 64, '(l) max_hold_extended = 64');
	is($h1[1]{extend_calls}, '64,64,12', "(l) s1's calls outside holds: 64 at the park (it fails if fewer), 64 after the wake from its saved watermark, then the 12 left");
	is(join('+', map { $_->{pre_extended} } @h1), '0+140+60', "(l) s1's blocks outside holds, by hold");
	is(join('|', map { "$_->{hold}:$_->{free_scans}" } @h1), '1:1|2:0|3:0', '(l) one free scan');
	my @h2 = @{ $by{s2} };
	is(join('|', map { "$_->{hold}:" . pages_in($_->{recorded}) . ":$_->{hold_extended}:$_->{pre_extended}" } @h2), '1:64:60:0', "(l) s2's one hold recorded 64 pages and extended 60");
	is(join('|', map { "$_->{hold}:" . pages_in($_->{recorded}) . ":$_->{hold_extended}" } @{ $by{s3} }), '1:60:0', "(l) s3's one hold recorded 60 and extended none");
	is($h1[0]{kind} . $h2[0]{kind}, 'write_claimedwrite_claimed', '(l) the claims are kind write_claimed');
	$q->("SELECT bitbm25.test_recycle('$idx'::regclass)");
	is(in_flight($t, 1), '', '(l) a swap takes the released pages out of flight');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($s1, $s2, $s3);
}

# ---- (m) a fragmented free list under concurrent flushes (I27; moved from claim_hold_bounded, I30):
# ten one-page free runs, then eight sessions flushing at once while one merge's claim (88 pages)
# is parked at bitbm25-merge-claim-pre-extending. Each of them completes while the merge is parked
# (no lock of the claim's is held between extension calls), their claims taking the blocks the
# merge extended. Each session's own claim rows, read in that session after its statement, show one
# free scan per claim and every hold extending 64 blocks at most: the merge's too, whatever its
# holds (a repeated round extends up to 64 in each, so its sum may pass 64; I42). The interference
# itself: the merge parks past its first extension call, so the file runs past the metapage's
# blocks; the eight statements take those blocks first, so the metapage's blocks grow by more than
# the file does meanwhile (index_info's `blocks`); and once the merge completes no block is
# unaccounted but the ten test_fragment_free leaves between its free pages.
if (want('m'))
{
	my $t = fixture(name => 'tm', limit => 262144, segments => 1, merge => 0);    # the flush and S1: two inputs, as (j)'s
	my $idx = 'tm_idx';
	$q->("SELECT bitbm25.test_fragment_free('$idx'::regclass, 10)");
	is(scalar(free_pages($t)), 10, '(m) the free list is ten one-page runs');
	my $unaccounted = sub { $q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)") };
	my $between = $unaccounted->();
	my $meta_blocks = sub { $q->("SELECT bitbm25.index_info('$idx')->'metapage'->>'blocks'") };
	$q->("ALTER INDEX $idx SET (merge_on_insert = true)");
	my $point = 'bitbm25-merge-claim-pre-extending';
	my ($m, $mp) = session();
	my @f = map { (session())[0] } 1 .. 8;
	$_->query_safe('SET bitbm25.test_claim_trace = on') for ($m, @f);
	attach($m, $point);
	start($m, unit_sql($t, 262144));
	parked($mp, $point, '(m) the merge');
	my ($file_park, $meta_park) = (file_blocks($t), $meta_blocks->());
	cmp_ok($file_park, '>', $meta_park, "(m) the parked merge extended the file to $file_park blocks, past the metapage's $meta_park");
	start($_, unit_sql($t, 262144)) for @f;
	my @errs = map { (finish_out($_))[1] } @f;
	is(join('', @errs), '', '(m) the eight flushing statements complete while the merge is parked');
	my ($grown, $took) = (file_blocks($t) - $file_park, $meta_blocks->() - $meta_park);
	# the pending list is shared: whichever statement takes the structure lock first flushes every
	# record there is, so the eight statements flush (and make an attempt) once or a few times in all
	my ($flushed, $attempts, $skipped, $merged) = (0, 0, 0, 0);
	for my $f (@f)
	{
		$flushed += $f->query_safe('SELECT bitbm25.backend_flushes()');
		my $c = merges($f);
		($attempts, $skipped, $merged) = ($attempts + $c->{attempts}, $skipped + $c->{skipped_busy}, $merged + $c->{merges});
	}
	cmp_ok($flushed, '>=', 1, "(m) the eight statements flushed $flushed times in all (the first to take the lock flushes the others' records)");
	is("$attempts $merged", "$skipped 0", "(m) each of their attempts ($attempts) skipped its merge: the parked one holds the lock");
	resume($point);
	is((finish_out($m))[1], '', '(m) the merge completes');
	my $l = last_merge($m);
	is($l->{outcome}, 'merged', '(m) and merged');
	my $bad = 0;
	my ($claims, $scans, $most) = (0, 0, 0);
	for my $s ($m, @f)
	{
		my %scans;
		for my $h (@{ claim_rows($s) })
		{
			$scans{$h->{claim}} += $h->{free_scans};
			$most = $h->{hold_extended} if $h->{hold_extended} > $most;
			$bad++ if $h->{hold_extended} > 64;
		}
		$claims += keys %scans;
		$scans += grep { $_ != 1 } values %scans;
	}
	cmp_ok($claims, '>=', 16, "(m) $claims claims were observed across the nine sessions");
	is($scans, 0, '(m) each claim scanned the free list once');
	is($bad, 0, "(m) no hold extended more than 64 blocks (the most: $most)");
	cmp_ok($l->{holds}, '>=', 2, "(m) the merge's claim took $l->{holds} holds, extending $l->{extended} blocks (max in a hold $l->{max_hold_extended})");
	cmp_ok($l->{max_hold_extended}, '<=', 64, '(m) the merge\'s own record: no hold past 64');
	cmp_ok($grown, '<', $took, "(m) the eight statements took $took blocks (the metapage's blocks grew by that) and the file grew by $grown, fewer: they took the blocks the parked merge had extended");
	my $inputs = scalar(split /,/, $l->{inputs});
	is($q->("SELECT count(*) FROM bitbm25.test_manifest('$idx'::regclass)"), 1 + 1 + $flushed - $inputs + 1, "(m) the flushes and the merge of its $inputs inputs are published");
	$q->("SELECT bitbm25.test_recycle('$idx'::regclass)");
	is($unaccounted->(), $between, "(m) and no block is left unaccounted but the $between test_fragment_free left between its free pages");
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	exact($t, 3, '(m)');
	$_->quit for ($m, @f);
}

# ---- (n) and (o): the manifest grows before the claim (n), before the swap (o) (C16)
# s1's flushing statement has its run admitted within the budget `maintenance_work_mem` sets from the
# run's estimate and the grown manifest's (`calibrate`: a table of its own, grown the same way) and
# parks at -before-claim-lock (n) or -before-lock (o). Session F grows the manifest with
# test_fragment_free(800) until the estimate at the new encoded size exceeds the budget; s1 wakes.
# Run twice, each refusal apart (I7): the estimate over the budget, with test_manifest_cap unset and the
# grown size under 4 MiB (`over-budget`, the locked check's need over the budget); and the encoded size
# over bitbm25.test_manifest_cap (set between the two sizes) with a 1 GB budget (`manifest-too-large`).
# The positive control grows nothing and merges.
#   (n) the claim's first hold refuses before free_now (its claim line says grown=), the outcome is
#       deferred_planning, nothing is claimed (the metapage's in-flight list is as F left it), no
#       chain id is taken (N2 = N1: F's own swaps took theirs between N0 and N1) and scratch is
#       empty; the INSERT commits.
#   (o) the claims are made; under the structure lock the swap's admission refuses (phase=grown
#       at=swap), the outcome is deferred_planning, one chain id taken, the claims exactly under
#       RELEASED_OWNER until a swap, no output cache file, and s1 makes no swap of its own: the
#       generation after s1 is the one F left.
# RED: nothing before free_now reads the manifest's size (n), and no check precedes the swap's
# work (o); and Task 9 took the chain id before the claim, so N2 = N1 + 1.
for my $at ('claim', 'swap')
{
	next unless want($at eq 'claim' ? 'n' : 'o');
	for my $kind ('budget', 'cap', 'control')
	{
		my $point = $at eq 'claim' ? 'bitbm25-insert-merge-before-claim-lock' : 'bitbm25-insert-merge-before-lock';
		my $label = '(' . ($at eq 'claim' ? 'n' : 'o') . ") $kind";
		my ($e0, $e1, $m0, $m1, $k) = calibrate($LIMIT);
		my $FIXED = 4 << 20;
		my $kb = int((($e0 + $e1) / 2 + $FIXED) / 1024);
		my $t = fixture(merge => 1);
		my $idx = "${t}_idx";
		my ($s, $pid) = session();
		if ($kind eq 'budget')
		{
			cmp_ok($kb * 1024, '>', $e0 + $FIXED, "$label: maintenance_work_mem = ${kb}kB fits the run at the small manifest ($e0 + 4 MiB)");
			cmp_ok($kb * 1024, '<', $e1 + $FIXED, "$label: and not at the grown one ($e1 + 4 MiB, $k calls of 800 runs)");
			$s->query_safe("SET maintenance_work_mem = '${kb}kB'");
		}
		else
		{
			$s->query_safe("SET maintenance_work_mem = '1GB'");
			if ($kind eq 'cap')
			{
				my $cap = int(($m0 + $m1) / 2);
				cmp_ok($cap, '>', $m0 + 100, "$label: test_manifest_cap = $cap, over the small manifest ($m0 bytes)");
				cmp_ok($cap, '<', $m1 - 100, "$label: and under the grown one ($m1 bytes)");
				$s->query_safe("SET bitbm25.test_manifest_cap = '$cap'");
			}
		}
		attach($s, $point);
		my ($files0, $log0, $m_before) = (cache_files($t), -s $node->logfile, merges($s));
		start($s, unit_sql($t));
		parked($pid, $point, $label);
		my ($n0, $g0) = (next_chain($t), generation($t));
		if ($kind ne 'control')
		{
			$q->("SELECT bitbm25.test_fragment_free('$idx'::regclass, 800)") for 1 .. $k;
		}
		my ($n1, $g1, $flight1) = (next_chain($t), generation($t), all_in_flight($t));
		resume($point);
		is(finish($s), '', "$label: the statement commits, no error");
		my ($m, $l) = (merges($s), last_merge($s));
		my ($n2, $g2) = (next_chain($t), generation($t));
		my $log = log_since($log0);
		is(scratch_files(), '', "$label: the scratch directory is empty");
		if ($kind eq 'control')
		{
			is($l->{outcome}, 'merged', "$label: nothing grew: the run merges");
			is($l->{chain_ids_taken}, 1, "$label: and took its chain id");
		}
		else
		{
			is($l->{outcome}, 'deferred_planning', "$label: the outcome is deferred_planning");
			one_outcome($label, $m_before, $m, 'deferred_planning');
			my @checked = $l->{locked} =~ /(?:^|;)$at:(\d+):(\w+):([\w-]*)/;
			my ($bytes, $need, $why) = map { $_ // 'none' } @checked[0 .. 2];
			is($why, $kind eq 'budget' ? 'over-budget' : 'manifest-too-large', "$label: the locked check at the $at refused: $why (locked: $l->{locked})");
			cmp_ok($bytes =~ /^\d+$/ ? $bytes : 0, '>', $m0, "$label: at the grown manifest's size, $bytes bytes (from $m0)");
			if ($kind eq 'budget')
			{
				cmp_ok($need =~ /^\d+$/ ? $need : 0, '>', $l->{budget}, "$label: the check's need ($need) is over the budget ($l->{budget})");
			}
			if ($at eq 'claim')
			{
				like($log, qr/phase=claim grown=\d+ holds=0 free_scans=0/, "$label: the claim line says grown=");
				is($l->{chain_ids_taken}, 0, "$label: no chain id taken");
				is($l->{claimed_pages}, '', "$label: nothing claimed");
				is($n2, $n1, "$label: N2 = N1: test_next_chain_id is as F left it (N0 $n0, N1 $n1, N2 $n2)");
				is(all_in_flight($t), $flight1, "$label: the metapage's in-flight list is as F left it");
				is($g2, $g1, "$label: and the generation");
			}
			else
			{
				like($log, qr/phase=grown at=swap manifest=\d+ estimate=\S+ budget=\d+/, "$label: the swap's refusal is traced (phase=grown at=swap)");
				is($l->{chain_ids_taken}, 1, "$label: the claim took its chain id");
				cmp_ok($l->{claimed_pages}, 'ne', '', "$label: and made its claims");
				is(in_flight($t, 1), $l->{claimed_pages}, "$label: they are exactly under RELEASED_OWNER until a swap");
				is(scalar(strays($t, $files0)), 0, "$label: no output cache file remains");
				is($g2, $g1, "$label: s1 made no swap of its own: the generation is the one F left ($g1)");
			}
		}
		$q->("SELECT bitbm25.verify('$idx'::regclass)");
		$s->quit;
	}
}

# ---- (p) repeated cancellations (I28), from an empty free list: three sessions in turn run
# test_write_claimed(200 pages), each cancelled at bitbm25-claim-pre-extending after its first
# extension call; then a fourth completes it. The file grows by 200 blocks in all, none is left
# past meta.blocks. RED: a pre-extension that ignored the blocks already past meta.blocks left the
# fourth extending its whole 200: 392 blocks, 192 left over.
if (want('p'))
{
	my $t = fixture(name => 'tp', segments => 1, merge => 0);
	my $idx = 'tp_idx';
	my $point = 'bitbm25-claim-pre-extending';
	my $cap = cap($t);
	my $B = meta_blocks($t);
	for my $n (1 .. 3)
	{
		my ($s, $pid) = session();
		attach($s, $point);
		start($s, wc($t, 200 * $cap));
		parked($pid, $point, "(p) cancelled claim $n");
		$q->("SELECT pg_cancel_backend($pid)");
		my (undef, $err) = finish_out($s);
		like($err, qr/ERROR:  57014: canceling statement due to user request/, "(p) claim $n is cancelled at its park");
		is(file_blocks($t) - $B, 64 * $n, "(p) after $n cancellation" . ($n > 1 ? 's' : '') . ' the file is ' . 64 * $n . ' blocks longer: each added the blocks the earlier ones left');
		$s->quit;
	}
	is(all_in_flight($t), '', '(p) none of the cancelled claims recorded a page');
	my ($s4) = session();
	my ($out) = $s4->query_safe(wc($t, 200 * $cap));
	my @r = wc_row($out);
	is("@r[1 .. 4]", ($r[1] // '?') . ' 200 ' . ($r[3] // '?') . ' t', '(p) the fourth completes its 200 pages, read back');
	is(file_blocks($t) - $B, 200, '(p) the file grew by 200 blocks in all');
	is(meta_blocks($t), file_blocks($t), '(p) and none is left past meta.blocks');
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(p) every page accounted for');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$s4->quit;
}

# ---- (q) stop_reasons_typed (I32): one attempt ending at each kind of stop adds exactly one to one
# outcome, and `attempts` is the sum of the outcomes after each. Here: a cancel while parked at
# bitbm25-merge-claim-pre-extending is `interrupted`; a full metapage ((i)'s) and a grown manifest
# ((n)'s) are `deferred_planning`. The two stops of the publication wait, a cancel while polling
# (`interrupted`, not `publish_busy`) and the give-up (`publish_busy`), are t/049 (d) and (i).
if (want('q'))
{
	my ($s, $pid) = session();
	my $outcomes = sub { merges($s) };
	# a cancel at the claim's park (the first hold recorded the recycled free pages)
	{
		my $t = fixture(limit => 262144, retire => 1);
		my $point = 'bitbm25-merge-claim-pre-extending';
		attach($s, $point);
		my $m0 = $outcomes->();
		$s->query_safe('BEGIN');
		start($s, unit_sql($t, 262144));
		parked($pid, $point, '(q) cancel');
		$q->("SELECT pg_cancel_backend($pid)");
		resume($point);
		like(finish($s), qr/57014/, '(q) the statement is cancelled');
		$s->query_safe('ROLLBACK');
		one_outcome('(q) a cancel while parked in the claim', $m0, $outcomes->(), 'interrupted');
	}
	# a full metapage at the claim's first hold
	{
		my $t = fixture();
		my $point = 'bitbm25-insert-merge-assembly';
		attach($s, $point);
		my $m0 = $outcomes->();
		start($s, unit_sql($t));
		parked($pid, $point, '(q) full');
		my ($f) = session();
		$f->query_safe('BEGIN');
		isnt($f->query_safe("SELECT bitbm25.test_fill_in_flight('${t}_idx'::regclass, 128)"), '', '(q) F filled the metapage');
		resume($point);
		is(finish($s), '', '(q) the statement completes');
		one_outcome('(q) a full metapage', $m0, $outcomes->(), 'deferred_planning');
		$f->query_safe('ROLLBACK');
		$f->quit;
	}
	# a grown manifest at the claim's first hold
	{
		my ($e0, $e1, $m0b, $m1b, $k) = calibrate($LIMIT);
		my $t = fixture();
		my $point = 'bitbm25-insert-merge-before-claim-lock';
		my $cap = int(($m0b + $m1b) / 2);
		$s->query_safe("SET maintenance_work_mem = '1GB'; SET bitbm25.test_manifest_cap = '$cap'");
		attach($s, $point);
		my $m0 = $outcomes->();
		start($s, unit_sql($t));
		parked($pid, $point, '(q) grown');
		$q->("SELECT bitbm25.test_fragment_free('${t}_idx'::regclass, 800)") for 1 .. $k;
		resume($point);
		is(finish($s), '', '(q) the statement completes');
		one_outcome('(q) a grown manifest', $m0, $outcomes->(), 'deferred_planning');
	}
	$s->quit;
}

# ---- (r) errors at each boundary, after the transaction (RC-I17; the in-transaction half is the pg
# test errors_at_each_boundary). For test_error_at = after-claim (one hold and two), finish, installed,
# before-meta and between-holds, in BEGIN; SELECT pg_current_xact_id(); <a flushing INSERT>; a DO
# block whose EXCEPTION clause catches the attempt's ERROR; COMMIT: the claims the attempt made are
# listed in flight from a second session, under an owner that has ended; a ReclaimInFlight swap
# (VACUUM's, alone: see (a)'s deferred case) then frees exactly those pages, and no output cache
# file exists. For between-holds the first hold's pages are the ones freed.
if (want('r'))
{
	for my $c (
		{ at => 'after-claim', two => 0 }, { at => 'after-claim', two => 1 }, { at => 'finish', two => 0 },
		{ at => 'installed', two => 0 }, { at => 'before-meta', two => 0 }, { at => 'between-holds', two => 1 },
	)
	{
		my $label = "(r) $c->{at}" . ($c->{two} ? ' (two holds)' : '');
		my $limit = $c->{two} ? 262144 : $LIMIT;
		my $t = fixture(limit => $limit, retire => $c->{two}, merge => 0);
		my $idx = "${t}_idx";
		my ($files0, $flight0, %free0) = (cache_files($t), all_in_flight($t), map { $_ => 1 } free_pages($t));
		my ($s) = session();
		my $xid = $s->query_safe('BEGIN; SELECT pg_current_xact_id()');
		$s->query_safe(unit_sql($t, $limit));
		$s->query_safe("SET LOCAL bitbm25.test_error_at = '$c->{at}'");
		is(run($s, 'DO $$ BEGIN PERFORM bitbm25.test_insert_merge(' . "'$idx'" . '::regclass); EXCEPTION WHEN OTHERS THEN NULL; END $$'), '', "$label: the DO block catches the attempt's ERROR");
		$s->query_safe('COMMIT');
		is(merges($s)->{errored}, 1, "$label: the attempt is counted errored");
		my %had = map { $_ => 1 } split / /, $flight0;
		my @new = grep { !$had{$_} } split / /, all_in_flight($t);
		is(scalar(@new), 1, "$label: one record of claims is new in the in-flight list, read from a second session: @new");
		my ($owner, $pages) = split /:/, ($new[0] // ':');
		isnt($owner, '1', "$label: not under RELEASED_OWNER: an owner that has ended (transaction $xid)");
		my @claimed = expand($pages);
		cmp_ok(scalar(@claimed), '>', 0, "$label: it lists " . scalar(@claimed) . ' pages');
		is(scalar(strays($t, $files0)), 0, "$label: no output cache file or draft exists");
		is(scratch_files(), '', "$label: no scratch file");
		$q->("SELECT bitbm25.test_reclaim_in_flight('$idx'::regclass)");
		my %free1 = map { $_ => 1 } free_pages($t);
		# the pages of a first hold that came from the free list are listed free all along (the claim only
		# kept them from being handed out); the others become free now
		my $freed = join(',', sort { $a <=> $b } grep { !$free0{$_} } keys %free1);
		is($freed, join(',', sort { $a <=> $b } grep { !$free0{$_} } @claimed), "$label: ReclaimInFlight frees exactly those pages that were not listed free");
		is(scalar(grep { !$free1{$_} } @claimed), 0, "$label: and every one of them is free afterwards");
		is(all_in_flight($t), $flight0, "$label: the in-flight list is as it was");
		is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', "$label: every page accounted for");
		$q->("SELECT bitbm25.verify('$idx'::regclass)");
		$s->quit;
	}
}

# ---- (s) the manifest claim's holds (C13, I30; moved from claim_hold_bounded, RC-I17): a manifest
# grown past 64 pages is swapped. Its retired entries are held by a REPEATABLE READ snapshot, as (k)'s
# (test_pad_manifest: retired chains of one page each, in one swap: about 33 bytes an entry, so
# 66 pages take 17,000 blocks, where test_fragment_free's free runs would take blocks quadratic in
# the pages it wants). The swapping session's claim rows of kind `manifest` show two holds (the
# free list is empty, and the claim is over 64 pages: the first hold records nothing), one free
# scan, and no hold extending more than 64 blocks (I11: the claim trace lacks the per-hold
# fields). RED: a claim whose first hold extends everything extends it all in one hold (C13).
if (want('s'))
{
	my $t = fixture(name => 'ts', merge => 0);
	my $idx = 'ts_idx';
	my ($snap) = session();
	$snap->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM ts');
	my $pages = 0;
	while ($pages < 66)
	{
		$pages = $q->("SELECT bitbm25.test_pad_manifest('$idx'::regclass, " . ($pages ? 1000 : 17000) . ')');
	}
	cmp_ok($pages, '>', 64, "(s) the manifest is $pages pages");
	is($q->("SELECT pages FROM bitbm25.test_chains('$idx'::regclass) WHERE kind = 'manifest'"), $pages, '(s) as test_chains says');
	is($q->("SELECT bitbm25.test_free_pages('$idx'::regclass)"), '', '(s) the free list is empty');
	my ($s) = session();
	$s->query_safe('SET bitbm25.test_claim_trace = on');
	my $log0 = -s $node->logfile;
	my $gen = generation($t);
	$s->query_safe("SELECT bitbm25.test_republish('$idx'::regclass)");
	is(generation($t), $gen + 1, '(s) the swap published (a new schema chain, and a manifest of its own)');
	my @rows = grep { $_->{kind} eq 'manifest' } @{ claim_rows($s) };
	my %by;
	push @{ $by{ $_->{claim} } }, $_ for @rows;
	is(scalar(keys %by), 1, '(s) one manifest claim');
	my @h = map { @$_ } values %by;
	is(scalar(@h), 2, '(s) of two holds');
	is(join('|', map { pages_in($_->{recorded}) > 0 ? 'recorded' : 'none' } @h), 'none|recorded', '(s) the first records nothing, the second its pages');
	cmp_ok(pages_in($h[1]{recorded}), '>', 64, '(s) the claim is over 64 pages (' . pages_in($h[1]{recorded}) . ')');
	is(join('|', map { $_->{free_scans} } @h), '1|0', '(s) one free scan');
	cmp_ok((sort { $b <=> $a } map { $_->{hold_extended} } @h)[0], '<=', 64, '(s) no hold extended more than 64 blocks');
	like(log_since($log0), qr/bitbm25 manifest claim: index=\d+ incarnation=\d+ generation=\d+ pages=\S+ holds=2 free_scans=1 pre_extended=\d+ hold_extended=\d+ max_hold_extended=(\d+)/, '(s) the manifest claim line says holds=2 free_scans=1');
	my ($max) = log_since($log0) =~ /bitbm25 manifest claim: .* holds=2 free_scans=1 .*? max_hold_extended=(\d+)/;
	cmp_ok($max // 1e9, '<=', 64, "(s) with max_hold_extended $max");
	$snap->query_safe('COMMIT');
	$q->("SELECT bitbm25.test_recycle('$idx'::regclass)");
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(s) every page accounted for');
	$_->quit for ($snap, $s);
}

# ---- (t) an empty admitted hold, then a cancel (I5): a claim over 64 pages from an empty free list,
# so the first hold passes admission and room and records no pages. s1 parks at
# bitbm25-merge-claim-pre-extending and is cancelled: its chain id was taken (1), nothing was
# claimed or released, nothing is in flight for its transaction, and the metapage's next chain id
# is the attempt's own plus one.
if (want('t'))
{
	my $t = fixture(name => 'tt', limit => 262144, segments => 1);    # the flush and S1: two inputs, 96 pages
	my $idx = 'tt_idx';
	my $point = 'bitbm25-merge-claim-pre-extending';
	is($q->("SELECT bitbm25.test_free_pages('$idx'::regclass)"), '', '(t) the free list is empty');
	my ($s, $pid) = session();
	attach($s, $point);
	my $xid = $s->query_safe('BEGIN; SELECT pg_current_xact_id()');
	start($s, unit_sql($t, 262144));
	parked($pid, $point, '(t) s1');
	is(in_flight($t, $xid), '', "(t) at the park the first hold has recorded nothing for the statement's transaction");
	$q->("SELECT pg_cancel_backend($pid)");
	resume($point);
	like(finish($s), qr/ERROR:  57014: canceling statement due to user request/, '(t) the statement is cancelled');
	$s->query_safe('ROLLBACK');
	my ($m, $l) = (merges($s), last_merge($s));
	is($l->{outcome}, 'interrupted', '(t) the attempt ended interrupted');
	is($l->{chain_ids_taken}, 1, '(t) chain_ids_taken is 1: the admitted hold took its id though it recorded no page');
	is($l->{claimed_pages}, '', '(t) claimed_pages is empty');
	is($m->{release_deferred}, 0, '(t) release_deferred is 0');
	is(in_flight($t, $xid) . '|' . in_flight($t, 1), '|', '(t) nothing in flight for its xid, and nothing released');
	is(next_chain($t), $l->{next_chain_id} + 1, "(t) test_next_chain_id is the record's next_chain_id ($l->{next_chain_id}) + 1");
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(t) every page accounted for: the blocks it extended count free');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$s->quit;
}

# ---- (u) a later hold refused (I5; finding 9): a claim over 64 pages whose first hold records ten
# free pages seeded after the statement's own flush (session F fragments the free list into ten
# runs while s1 is parked at -before-claim-lock, and the claim's first hold takes them). s1 parks
# again at bitbm25-merge-claim-pre-extending, and only then F fills the metapage's in-flight list,
# leaving less than RESERVE. s1 wakes: its second hold finds no room (Full), the outcome is
# deferred_planning, chain_ids_taken 1, the record's claimed pages the first hold's ten. Release
# needs the room a claim does, so it is deferred (release_deferred = 1): the ten pages stay with
# their original owner, this transaction, not under RELEASED_OWNER. Once the transaction and F have
# ended, a ReclaimInFlight swap frees exactly the ten and F's filler (nothing else goes), and
# nothing is left unaccounted.
if (want('u'))
{
	my $t = fixture(name => 'tu', limit => 262144, segments => 1);
	my $idx = 'tu_idx';
	my ($before_claim, $pre_extending) = ('bitbm25-insert-merge-before-claim-lock', 'bitbm25-merge-claim-pre-extending');
	my ($s, $pid) = session();
	attach($s, $before_claim, $pre_extending);
	my $xid = $s->query_safe('BEGIN; SELECT pg_current_xact_id()');
	my $files0 = cache_files($t);
	start($s, unit_sql($t, 262144));
	parked($pid, $before_claim, '(u) s1 before its claim');
	$q->("SELECT bitbm25.test_fragment_free('$idx'::regclass, 10)");
	my @free = free_pages($t);
	is(scalar(@free), 10, '(u) after the statement\'s own flush the free list is ten one-page runs');
	resume($before_claim);
	parked($pid, $pre_extending, '(u) s1 in its claim');
	my $first = in_flight($t, $xid);
	is($first, join(',', @free), "(u) the first hold recorded exactly the ten seeded pages ($first)");
	my ($f) = session();
	my $fxid = $f->query_safe('BEGIN; SELECT pg_current_xact_id()');
	my $filler = $f->query_safe("SELECT bitbm25.test_fill_in_flight('$idx'::regclass, 16)");
	isnt($filler, '', '(u) F filled the metapage after s1 parked');
	resume($pre_extending);
	is(finish($s), '', '(u) s1: the statement completes, no ERROR');
	my ($m, $l) = (merges($s), last_merge($s));
	is($l->{outcome}, 'deferred_planning', '(u) the outcome is deferred_planning: the second hold found no room');
	is($l->{chain_ids_taken}, 1, '(u) chain_ids_taken is 1');
	is($l->{claimed_pages}, $first, "(u) the record's claimed pages are the first hold's ten");
	is($l->{holds}, 1, '(u) one hold recorded');
	is($m->{release_deferred}, 1, '(u) release_deferred is 1: the release had no room');
	is(in_flight($t, $xid), $first, '(u) the ten pages stay with their original owner');
	is(in_flight($t, 1), '', '(u) none is under RELEASED_OWNER');
	is(scalar(strays($t, $files0)), 0, '(u) no output cache file remains');
	$s->query_safe('COMMIT');
	$f->query_safe('ROLLBACK');
	my %had = map { $_ => 1 } split / /, all_in_flight($t);
	$q->("SELECT bitbm25.test_reclaim_in_flight('$idx'::regclass)");
	my %kept = map { $_ => 1 } split / /, all_in_flight($t);
	my @gone = sort grep { !$kept{$_} } keys %had;
	is(join(' ', @gone), join(' ', sort("$xid:$first", "$fxid:$filler")), "(u) a later ReclaimInFlight swap takes exactly s1's ten and F's filler out of flight");
	is(scalar(grep { !$kept{$_} && !$had{$_} } keys %kept), 0, '(u) and nothing else changes');
	is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '10', '(u) every page accounted for but the ten blocks between the seeded runs, which test_fragment_free leaves as no one\'s');
	$q->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($s, $f);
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
