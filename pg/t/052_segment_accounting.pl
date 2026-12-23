# Segment accounting and the memory of an inserter's merge (write-path Task 10; plan R18, R14, R19;
# review findings 7 and 8). A measure build: the trace lines (`bitbm25 swap:`, `maintenance:`,
# `anchor:`, `manifest claim:`, `claim:`, `insert merge:`) are read from the server log, and the
# observers (measure_manifest_state, measure_claims, measure_mappings, measure_scratch_server) and
# the attempt's own record (test_last_merge, test_last_merge_sites) from SQL.
#   main      eight concurrent inserters on a partition_by index, anchored: the operation shapes
#             (cleanup only, an ordinary VACUUM beside an INSERT, one cancelled at its first point),
#             the exact census, the manifest sampler, the global identity, the claims, every
#             attempt's own peak, and that the segment count has no constant bound; then four quiet
#             pairs of units, one fresh session each, that each merge at least once
#   rounds    a table of two bitbm25 indexes through two bulk-delete rounds: one operation each
#   parallel  VACUUM (PARALLEL 2) beside a serial VACUUM of the same data
#   cancelled a VACUUM cancelled in heap truncation: the census cannot tell, so the harness says so
#   validate  two concurrent CREATE INDEX CONCURRENTLY validations; validation then commit and
#             validation then abort
#   memory    the AM's maximizing cases (A1 to A6), each validated per site against its own charge,
#             and a left-over-budget run; consecutive statements; planner state
#   scratch   the server-wide scratch meter, read from a third session
#   obsolete  an attempt in a backend holding obsolete slots
#   cold      cold planning at 200 and at 2,000 segments
# Every park is confirmed from pg_stat_activity.wait_event (the point's own name) before the test
# acts on it; the only waits are bounded polls. Development aids, unset in a full run:
# T52_CASES=main,rounds,parallel,cancelled,validate,mem_runs,mem_entries,mem_meta,mem_claims,mem_swap,
# mem_cap,mem_consec,mem_planner,obsolete,scratch,cold (or `memory` for every mem_*) runs those blocks
# only; T52_COLD, T52_CAP and T52_SWAP shorten the three cases that run at the plan's size (2,000
# segments, a 4 MiB manifest, a 2 MB manifest of retired chains). An injection point wakes one waiter
# of its name per injection_points_wakeup, so `resume` takes the number parked at the name.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use JSON::PP;
use Time::HiRes qw(time usleep);

my $node = PostgreSQL::Test::Cluster->new('segment_accounting');
$node->init;
$node->append_conf('postgresql.conf', "shared_preload_libraries = 'injection_points'\nautovacuum = off\nbitbm25.trace_swaps = on\nmax_parallel_maintenance_workers = 2\nmax_worker_processes = 16");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
# The queries an equality check reads (M9): one that matches every row of `$t`, any of each row's
# first word, and the table's five commonest words, which rank the most rows. Read with scores, a
# row the index lost, or holds under another id, is a hit one side lacks.
sub checked
{
	my ($t) = @_;
	return split /\n/, $q->("SELECT (SELECT '[' || string_agg(DISTINCT split_part(body, ' ', 1), ' ') || ']' FROM $t) UNION ALL (SELECT w FROM $t, regexp_split_to_table(body, ' ') w WHERE w <> '' GROUP BY w ORDER BY count(DISTINCT id) DESC, w LIMIT 5)");
}
sub tin_array { 'ARRAY[' . join(',', map { "'$_'" } @_) . ']' }
$q->('CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;');
my $data = $node->data_dir;

sub want { my $only = $ENV{T52_CASES} // ''; return 1 if $only eq ''; my @l = split /,/, $only; return 1 if grep { $_ eq $_[0] } @l; return $_[0] =~ /^mem_/ && grep { $_ eq 'memory' } @l }

my $PARK_SECS = $ENV{T52_PARK_SECS} // 30;
my $FIXED = 4 << 20;                       # merge::FIXED_BYTES
my $tbl = 'vacuum_truncate = off, autovacuum_enabled = off, vacuum_index_cleanup = on';
my $LIMIT = 131072;                        # max_mutable_segment_size's least value

# ---- helpers (t/051's, the ones this file needs: they close over this file's $node) ----

# a session of its own (background psql), its pid, with `injection_points_set_local` in force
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
# backend `$pid` is parked at `$point`: its wait_event is the point's name, seen within PARK_SECS.
# Fails the test, and stops the file, when it never is.
sub parked
{
	my ($pid, $point, $what) = @_;
	my $seen = eventually("SELECT count(*) = 1 FROM pg_stat_activity WHERE pid = $pid AND wait_event = '$point'");
	ok($seen, "$what: parked at $point (pg_stat_activity.wait_event)") or BAIL_OUT("$what: never parked at $point");
}
# the point is detached (so it parks no more) and its parked backend woken; with `$n` backends
# parked at one name, one by one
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
sub row { my ($s, $sql) = @_; return decode_json($s->query_safe("SELECT row_to_json(r)::text FROM ($sql) r")) }
sub merges { row($_[0], 'SELECT * FROM bitbm25.backend_merges()') }
sub last_merge { row($_[0], 'SELECT * FROM bitbm25.test_last_merge()') }
sub log_since { slurp_file($node->logfile, $_[0]) }
sub oid { $q->("SELECT '$_[0]'::regclass::oid") }
my @OUTCOMES = qw(merges no_run deferred_planning skipped_busy output_over_cap interrupted publish_busy refused errored);    # backend_merges' counters
my @OUTCOME_NAMES = qw(merged no_run deferred_planning skipped_busy output_over_cap interrupted publish_busy refused errored);    # test_last_merge's outcome
sub outcome_sum { my ($m) = @_; my $n = 0; $n += $m->{$_} for @OUTCOMES; $n }

# One statement of the fixtures, a "unit": 32 rows of 2,000 bytes of entropy text and a last row of
# 76,000, which together pass the flush limit (131,072) only with the last row: a unit flushes the
# pending list about once, and a segment's size is the same each time. `$seed` keeps one session's
# texts apart from another's.
sub unit_insert
{
	my ($t, $grp, $seed) = @_;
	return "INSERT INTO $t (grp, body) SELECT $grp, bitbm25.test_entropy_text($seed + k, CASE WHEN k = 32 THEN 76000 ELSE 2000 END) FROM generate_series(0, 32) k";
}

my %IDX;     # index name => oid
my %TAB;     # table name => { oid, indexes => [names] }

# ---- the trace, read from the log ----

# the events of the log text, in order: type (swap, maintenance, anchor, manifest claim, claim,
# insert merge), the line's fields, and the backend pid
sub parse_trace
{
	my ($text) = @_;
	my @ev;
	for my $line (split /\n/, $text)
	{
		next unless $line =~ /\[(\d+)\] .*?LOG:  bitbm25 (swap|maintenance|anchor|manifest claim|claim|insert merge): (.*)$/;
		my ($pid, $type, $rest) = ($1, $2, $3);
		my %f = $rest =~ /(\w+)=(\S*)/g;
		push @ev, { %f, type => $type, pid => $pid, n => scalar(@ev) };
	}
	return @ev;
}

# The accounting of R18 over the trace between two anchors, per index. Returns the problems found
# (an empty list: the trace is complete and the identity holds), `ambiguous` (a VACUUM aborted after
# every cleanup of its table ended: the census can't say whether it counted), and each operation's
# own contribution beside the identity. `tables` name their indexes; `census` gives each table's
# (before, after) of vacuum_count + autovacuum_count; `samples` are measure_manifest_state readings
# ({index, generation, segments}). `strict` is the negative control: a checker that counts a
# table operation whose cleanups all ended as completed, which the census must refute.
sub accounting
{
	my (%a) = @_;
	my (@err, %rep);
	my @ev = @{ $a{events} };
	my %seg_at;                     # index name => { generation => segments }, from the anchors and the swaps
	my ($lo, $hi) = (1e12, -1);     # log positions: the first start anchor and the last end anchor
	for my $name (sort keys %{ $a{indexes} })
	{
		my $oid = $a{indexes}{$name};
		my ($s) = grep { $_->{type} eq 'anchor' && $_->{index} == $oid && $_->{label} eq $a{start} } @ev;
		my ($e) = grep { $_->{type} eq 'anchor' && $_->{index} == $oid && $_->{label} eq $a{end} } @ev;
		if (grep({ $_->{type} eq 'anchor' && $_->{index} == $oid && $_->{label} eq $a{start} } @ev) != 1 || grep({ $_->{type} eq 'anchor' && $_->{index} == $oid && $_->{label} eq $a{end} } @ev) != 1)
		{
			push @err, "$name: the log does not hold exactly one $a{start} anchor and one $a{end} anchor";
			next;
		}
		push @err, "$name: the incarnation moved between the anchors" if $s->{incarnation} ne $e->{incarnation};
		push @err, "$name: the end anchor precedes the start anchor" if $e->{n} < $s->{n};
		$lo = $s->{n} if $s->{n} < $lo;
		$hi = $e->{n} if $e->{n} > $hi;
		my @sw = grep { $_->{type} eq 'swap' && $_->{index} == $oid && $_->{n} > $s->{n} && $_->{n} < $e->{n} } @ev;
		# every generation in (start, end] exactly once, a zero-delta line included
		my %seen;
		$seen{ $_->{generation} }++ for @sw;
		my @want = ($s->{generation} + 1) .. $e->{generation};
		my @missing = grep { !$seen{$_} } @want;
		my @twice = grep { $seen{$_} > 1 } keys %seen;
		my @outside = grep { $_ <= $s->{generation} || $_ > $e->{generation} } keys %seen;
		push @err, "$name: generations missing from the trace: @missing" if @missing;
		push @err, "$name: generations traced twice: @twice" if @twice;
		push @err, "$name: generations traced outside ($s->{generation}, $e->{generation}]: @outside" if @outside;
		# the identity, and each line's `before` the count the lines before it leave
		my $count = $s->{segments};
		my %at = ($s->{generation} => $count);
		for my $w (sort { $a->{generation} <=> $b->{generation} } @sw)
		{
			push @err, "$name: generation $w->{generation}'s line says before=$w->{before}, the lines before it leave $count" if $w->{before} != $count;
			$count += $w->{added} - $w->{removed};
			$at{ $w->{generation} } = $count;
		}
		push @err, "$name: the end anchor has $e->{segments} segments, the trace replays to $count" if $count != $e->{segments};
		$seg_at{$name} = \%at;
		$rep{$name} = { start => $s->{segments}, end => $e->{segments}, swaps => scalar(@sw), generations => [$s->{generation}, $e->{generation}], added => eval { my $n = 0; $n += $_->{added} for @sw; $n }, removed => eval { my $n = 0; $n += $_->{removed} for @sw; $n } };
		# every sample lies between the anchors and equals the replay at its generation
		for my $m (grep { $_->{index} eq $name } @{ $a{samples} // [] })
		{
			if ($m->{generation} < $s->{generation} || $m->{generation} > $e->{generation}) { push @err, "$name: a sample at generation $m->{generation} lies outside the anchors"; next }
			if (!exists $at{ $m->{generation} }) { push @err, "$name: a sample at generation $m->{generation}, which no line replays"; next }
			push @err, "$name: the sample at generation $m->{generation} read $m->{segments} segments, the trace replays $at{$m->{generation}}" if $m->{segments} != $at{ $m->{generation} };
		}
	}
	return { errors => \@err, report => \%rep } if $hi < 0;
	# the operations: one start, one terminal record, in log order; a vacuum's swap names an open one
	my %name_of = reverse %{ $a{indexes} };
	my (%ops, %open);
	for my $e (grep { $_->{n} > $lo && $_->{n} < $hi } @ev)
	{
		next unless $name_of{ $e->{index} // -1 };
		my $key = "$e->{index}/" . ($e->{op} // 0);
		if ($e->{type} eq 'maintenance')
		{
			my $o = $ops{$key} //= { index => $e->{index}, op => $e->{op}, table => $e->{table}, kind => $e->{kind}, phases => [], added => 0, removed => 0, starts => 0, terminals => [], pid => $e->{pid} };
			push @{ $o->{phases} }, $e->{phase};
			$o->{pairs} += $e->{phase} eq 'bulkdelete-end' ? 1 : 0;
			if ($e->{phase} eq 'start') { $o->{starts}++; $open{$key} = 1 }
			elsif ($e->{phase} =~ /^(end|incomplete|abort)$/) { push @{ $o->{terminals} }, $e->{phase}; delete $open{$key} }
			$o->{cleanup_end} = 1 if $e->{phase} eq 'cleanup-end';
			$o->{tuples} = $e->{num_index_tuples} if $e->{phase} =~ /-end$/ && $e->{phase} ne 'end';
			$o->{returned} = { map { $_ => $e->{$_} } qw(num_pages num_index_tuples tuples_removed pages_free) } if $e->{phase} =~ /^(bulkdelete|cleanup)-end$/;
		}
		elsif ($e->{type} eq 'swap')
		{
			my $o = $ops{$key};
			if ($e->{who} eq 'vacuum')
			{
				push @err, "swap at generation $e->{generation} of $name_of{$e->{index}} has who=vacuum and op=$e->{op}, which no operation of the trace has open" if !$open{$key};
			}
			if ($o && $e->{op} != 0) { $o->{added} += $e->{added}; $o->{removed} += $e->{removed} }
		}
	}
	for my $key (sort keys %ops)
	{
		my $o = $ops{$key};
		push @err, "$key: $o->{starts} start records" if $o->{starts} != 1;
		push @err, "$key: " . scalar(@{ $o->{terminals} }) . " terminal records (@{ $o->{terminals} })" if @{ $o->{terminals} } != 1;
		push @err, "$key: incomplete: the operation was open at commit" if grep { $_ eq 'incomplete' } @{ $o->{terminals} };
	}
	# the census, exact per table: the table operations that committed, grouped by (table, op)
	my $ambiguous = 0;
	for my $tname (sort keys %{ $a{tables} })
	{
		my $t = $a{tables}{$tname};
		my %tops;
		push @{ $tops{ $_->{op} } }, $_ for grep { $_->{kind} eq 'vacuum' && $_->{table} == $t->{oid} } values %ops;
		my ($committed, $strict, @aborted) = (0, 0);
		for my $op (sort keys %tops)
		{
			my @os = @{ $tops{$op} };
			my @have = sort map { $name_of{ $_->{index} } } @os;
			my @tracked = sort @{ $t->{indexes} };
			my $all_cleanup = @os == @tracked && !grep { !$_->{cleanup_end} } @os;
			my $ended = !grep { ($_->{terminals}[0] // '') ne 'end' } @os;
			$strict++ if $all_cleanup;
			if ($ended)
			{
				push @err, "$tname: operation $op has index operations on (@have), the table tracks (@tracked)" if "@have" ne "@tracked";
				$committed++;
			}
			elsif (grep { ($_->{terminals}[0] // '') eq 'abort' } @os)
			{
				# aborted before every cleanup ended: it can't have reached the report; after: it may have
				$ambiguous = 1 if $all_cleanup;
				push @aborted, $op . ($all_cleanup ? ' after cleanup-end (ambiguous)' : ' before cleanup-end');
			}
		}
		my ($before, $after) = @{ $a{census}{$tname} };
		$rep{"table $tname"} = { committed => $committed, census => $after - $before, aborted => \@aborted, strict => $strict };
		my $counted = $a{strict} ? $strict : $committed;
		push @err, "$tname: the census moved by " . ($after - $before) . ", the committed table operations are $counted" if (!$ambiguous || $a{strict}) && $after - $before != $counted;
	}
	$rep{ops} = \%ops;
	return { errors => \@err, report => \%rep, ambiguous => $ambiguous };
}

sub show { my ($r) = @_; return join('; ', @{ $r->{errors} }) || 'none' }

# the operations of the log text, by index name then op id: the phases of each, in order
sub ops_in
{
	my ($text) = @_;
	my %by_oid = reverse %IDX;
	my %ops;
	for my $e (grep { $_->{type} eq 'maintenance' } parse_trace($text))
	{
		push @{ $ops{ $by_oid{ $e->{index} } // $e->{index} }{ $e->{op} }{phases} }, $e->{phase};
		$ops{ $by_oid{ $e->{index} } // $e->{index} }{ $e->{op} }{pid} = $e->{pid};
		$ops{ $by_oid{ $e->{index} } // $e->{index} }{ $e->{op} }{kind} = $e->{kind};
	}
	return \%ops;
}

# ---- one accounting interval: anchors, census and track_counts read beside them, quiescent ----

sub register_table
{
	my ($t, @indexes) = @_;
	$TAB{$t} = { oid => oid($t), indexes => [@indexes] };
	$IDX{$_} = oid($_) for @indexes;
}
sub census { my ($t) = @_; my @l = split /\n/, $q->("SELECT pg_stat_clear_snapshot(); SELECT vacuum_count + autovacuum_count FROM pg_stat_all_tables WHERE relid = '$t'::regclass"); return $l[-1] }
# the anchors of `@tables` (each index, one line), taken while quiescent
sub anchor
{
	my ($label, @tables) = @_;
	is($q->("SELECT count(*) FROM pg_stat_progress_vacuum"), 0, "anchor $label: no VACUUM in progress");
	is($q->("SELECT count(*) FROM pg_stat_activity WHERE state <> 'idle' AND pid <> pg_backend_pid() AND backend_type = 'client backend'"), 0, "anchor $label: no session is running a statement");
	is($q->('SHOW track_counts'), 'on', "anchor $label: track_counts is on");
	my %c;
	for my $t (@tables)
	{
		$q->("SELECT * FROM bitbm25.measure_anchor('$_'::regclass, '$label')") for @{ $TAB{$t}{indexes} };
		$c{$t} = census($t);
	}
	return \%c;
}

# the accounting over the log since `$from`, for the `@tables` anchored by `$c0` and `$c1`
sub account
{
	my ($from, $c0, $c1, $samples, @tables) = @_;
	my %census = map { $_ => [$c0->{$_}, $c1->{$_}] } @tables;
	return accounting(
		events => [parse_trace(log_since($from))], start => 'start', end => 'end',
		indexes => { map { $_ => $IDX{$_} } map { @{ $TAB{$_}{indexes} } } @tables },
		tables => { map { $_ => $TAB{$_} } @tables }, census => \%census, samples => $samples // []);
}

# ---- main: eight concurrent inserters on a partition_by index ----

if (want('main'))
{
	my $main_from = Test::More->builder->current_test;
	$q->("CREATE TABLE m (id bigserial, grp int, body text) WITH ($tbl)");
	# the build's rows come from eight groups, so the index has eight key ranges
	$q->("INSERT INTO m (grp, body) SELECT i % 8, 'w' || (i % 50) || ' x' || i FROM generate_series(1, 1600) i");
	$q->("CREATE INDEX m_idx ON m USING bitbm25 (body, grp) WITH (partition_by = 'grp', target_segment_count = 8, max_mutable_segment_size = $LIMIT, max_merged_segment_size = 1024, merge_on_insert = true, pending_analyzed = false)");
	$q->("CREATE INDEX m_b ON m USING bitbm25 (body) WITH (max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
	register_table('m', 'm_idx', 'm_b');
	$q->('CREATE TABLE done (g int, first int, last int, backend_merges jsonb, claims jsonb, waits jsonb)');
	$q->('CREATE TABLE att AS SELECT 0 AS sess, 0 AS round, 0::bigint AS delta, l.* FROM bitbm25.test_last_merge() l WHERE false');
	cmp_ok($q->("SELECT bitbm25.segment_count('m_idx'::regclass)"), '>=', 8, 'main: the build made a segment per range');

	my $from = -s $node->logfile;
	my $c0 = anchor('start', 'm');

	# `units` statements of session `$sess`, each a unit into range `$g` that records the attempt it
	# made (the backend's own record, read right after the statement) with how many attempts the
	# statement added to the backend's count (`delta`: one record keeps only the last of several),
	# and at its end (`$report`) the session's counters and claims
	my $writer = sub
	{
		my ($sess, $g, $first, $units, $report) = @_;
		my $last = $first + $units - 1;
		my $done = $report ? "INSERT INTO done SELECT $g, $first, $last, (SELECT to_jsonb(b) FROM bitbm25.backend_merges() b), (SELECT to_jsonb(c) FROM bitbm25.measure_claims() c), (SELECT to_jsonb(w) FROM bitbm25.measure_waits() w);" : '';
		return <<"SQL";
DO \$\$
DECLARE a0 bigint; a1 bigint; r int;
BEGIN
  FOR r IN $first .. $last LOOP
    SELECT attempts INTO a0 FROM bitbm25.backend_merges();
    INSERT INTO m (grp, body) SELECT $g, bitbm25.test_entropy_text($g * 1000000 + r * 40 + k, CASE WHEN k = 32 THEN 76000 ELSE 2000 END) FROM generate_series(0, 32) k;
    SELECT attempts INTO a1 FROM bitbm25.backend_merges();
    IF a1 > a0 THEN
      INSERT INTO att SELECT $sess, r, a1 - a0, l.* FROM bitbm25.test_last_merge() l;
    END IF;
    COMMIT;
  END LOOP;
  $done
END \$\$
SQL
	};
	my @samples;
	# eight sessions run `units` units each, while the manifests are sampled every 200 ms
	my $run = sub
	{
		my ($first, $units) = @_;
		my @s = map { (session())[0] } 0 .. 7;
		my $done0 = $q->('SELECT count(*) FROM done');
		start($s[$_], $writer->($_, $_, $first, $units, 1)) for 0 .. 7;
		my $until = time + 600;
		while (time < $until)
		{
			for my $name ('m_idx', 'm_b')
			{
				my ($g, $n) = split /\|/, $q->("SELECT generation, segments FROM bitbm25.measure_manifest_state('$name'::regclass)");
				push @samples, { index => $name, generation => $g, segments => $n };
			}
			last if $q->('SELECT count(*) FROM done') - $done0 >= 8;
			usleep(200_000);
		}
		is(finish($_), '', 'main: a writer ends without an error') for @s;
		$_->quit for @s;
	};
	# after each merging step (M9): both indexes verify, every page of the merging one is accounted
	# for, and it answers as the merge-off index does on every row: the same rows, and the same score
	# bits (`scored`), or wherever the two indexes' statistics are the same once VACUUMs have merged
	# and excluded each its own way (I17)
	my $judge = sub
	{
		my ($step, $scored) = @_;
		$q->("SELECT bitbm25.verify('m_idx'::regclass); SELECT bitbm25.verify('m_b'::regclass)");
		is($q->("SELECT unaccounted FROM bitbm25.test_page_accounting('m_idx'::regclass)"), '0', "main, $step: every page of m_idx accounted for");
		my $queries = tin_array(checked('m'));
		is($q->("SELECT bitbm25.test_twin_rows('m_idx'::regclass, 'm_b'::regclass, $queries, false)"), 'ok', "main, $step: m_idx answers as m_b does, every row");
		my $bits = $q->("SELECT bitbm25.test_twin_rows('m_idx'::regclass, 'm_b'::regclass, $queries, true)");
		if ($scored) { is($bits, 'ok', "main, $step: and with the same score bits") }
		else { like($bits, qr/^(ok$|stats-differ: )/, "main, $step: and score bits equal wherever the statistics are (" . substr($bits, 0, 60) . ')') }
	};
	my $flushed0 = 0;
	$run->(1, 3);
	$judge->('after the first run', 1);
	my ($segs_a, $gen_a) = split /\|/, $q->("SELECT segments, generation FROM bitbm25.measure_manifest_state('m_idx'::regclass)");
	my $flushes_a = () = log_since($from) =~ /bitbm25 swap: index=$IDX{m_idx} .*? kind=flush /g;
	$run->(4, 15);
	$judge->('after the second run', 1);
	my ($segs_b) = split /\|/, $q->("SELECT segments FROM bitbm25.measure_manifest_state('m_idx'::regclass)");
	my $flushes_b = () = log_since($from) =~ /bitbm25 swap: index=$IDX{m_idx} .*? kind=flush /g;
	cmp_ok($flushes_b, '>=', 4 * $flushes_a, "main: $flushes_b flushes in all, at least four times the first run's $flushes_a");
	cmp_ok($segs_b, '>', $segs_a, "main: over four times the flushes the segment count grew ($segs_a to $segs_b): the scheduler gives no constant bound");
	note("main: " . scalar(@samples) . " samples of the manifests");

	# The quiet pairs. How often the concurrent runs merge is their schedule's: an attempt plans
	# within twice the cap of new bytes, which a flush of eight ranges nearly fills, and publishes
	# within 16 polls, which one flush's hold can outlast, so a slow machine can merge none (R14,
	# R4). The claims need merges to judge, so with every writer gone four fresh sessions each insert
	# two units into one range, each statement flushing and attempting. A first attempt that defers
	# at the examined limit has verified the newest entries, its own flush's first, and remembers
	# the older ones it could not afford as misses; the second attempt then pays only for its own
	# flush and finds the two units side by side in its range, a run under the cap: each pair
	# merges at least once.
	for my $p (0 .. 3)
	{
		my ($s) = session();
		$s->query_safe($writer->(8 + $p, $p, 101, 2, 0));
		$s->quit;
	}
	my %pair = map { split /\|/ } split /\n/, $q->(q{SELECT sess, string_agg(outcome, ',' ORDER BY round) FROM att WHERE sess >= 8 GROUP BY sess});
	is(join(' ', map { scalar(split /,/, $pair{$_} // '') } 8 .. 11), '2 2 2 2', 'main: each quiet pair made two attempts (' . join(' ', map { $pair{$_} // 'none' } 8 .. 11) . ')');
	is(join(',', grep { ($pair{$_} // '') !~ /\bmerged\b/ } 8 .. 11), '', 'main: each quiet pair merged at least once (the sessions that did not are listed)');
	$judge->('after the quiet pairs', 1);

	# every attempt: its own peak within the estimate it was admitted on and FIXED_BYTES, an outcome
	# among the nine, and a merge's claim the exact length of its output (R14, C15, C17)
	my $cap = $q->("SELECT bitbm25.index_info('m_idx'::regclass)->'metapage'->>'capacity'");
	my @att = map { [split /\|/, $_, -1] } split /\n/, $q->(q{SELECT outcome, claimed_pages, output_bytes, heap_peak, coalesce(estimate::text, ''), holds, extended, max_hold_extended FROM att});
	my $attempts = @att;
	# what the attempts ended as, per run, and each writer's own counters: noted, and printed once a
	# check of this block has failed (a CI log keeps only the diagnostics)
	my @phase = ('', 'the first run', 'the second run', 'the quiet pairs');
	my $outcomes = join("\n",
		(map { "main: $phase[$_->[0]]: attempts by outcome: $_->[1]" } map { [split /\|/] } split /\n/, $q->(q{SELECT f, string_agg(outcome || '=' || n, ' ' ORDER BY outcome) FROM (SELECT CASE WHEN sess >= 8 THEN 3 WHEN round < 4 THEN 1 ELSE 2 END f, outcome, count(*) n FROM att GROUP BY 1, 2) h GROUP BY f ORDER BY f})),
		(map { "main: unmerged attempts, outcome|reached|refusal|limit|count: $_" } split /\n/, $q->(q{SELECT outcome, reached, refusal, split_part("limit", ':', 1), count(*) FROM att WHERE outcome <> 'merged' GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4})),
		(map { "main: writer (run from unit|session) and its nonzero backend_merges and measure_waits: $_" } split /\n/, $q->(q{SELECT first, g, (SELECT string_agg(key || '=' || value, ' ' ORDER BY key) FROM jsonb_each_text(backend_merges) WHERE value <> '0'), (SELECT string_agg(key || '=' || value, ' ' ORDER BY key) FROM jsonb_each_text(waits) WHERE value <> '0') FROM done ORDER BY first, g})));
	note($outcomes);
	my $shown = 0;
	my $show = sub
	{
		my $tb = Test::More->builder;
		return if $shown || !grep { !$_ } ($tb->summary)[$main_from .. $tb->current_test - 1];
		diag($outcomes);
		$shown = 1;
	};
	# the concurrent runs' own sample, apart from the quiet pairs' (Codex M6): each statement added
	# at most one attempt, so each record is one attempt, and each writer's records are as many as
	# its own counter says it made
	my $concurrent = $q->('SELECT count(*) FROM att WHERE sess < 8');
	cmp_ok($concurrent, '>=', 20, "main: the concurrent runs recorded $concurrent attempts ($attempts with the quiet pairs')");
	is($q->('SELECT count(*) FROM att WHERE delta <> 1'), '0', 'main: every statement made at most one attempt');
	is($q->(q{SELECT string_agg(d.g || ' from ' || d.first || ': ' || (d.backend_merges->>'attempts') || ' counted, ' || a.n || ' recorded', '; ' ORDER BY d.first, d.g) FROM done d, LATERAL (SELECT count(*) n FROM att WHERE sess = d.g AND round BETWEEN d.first AND d.last) a WHERE (d.backend_merges->>'attempts')::bigint <> a.n}), '', 'main: each writer recorded as many attempts as its backend_merges counted (the writers that did not are listed)');
	my %known = map { $_ => 1 } @OUTCOME_NAMES;
	is(join(',', grep { !$known{$_} } map { $_->[0] } @att), '', 'main: every attempt ended in a counted outcome');
	my @over = grep { length $_->[4] && $_->[3] > $_->[4] + $FIXED } @att;
	is(scalar(@over), 0, 'main: every attempt\'s own peak (test_last_merge().heap_peak) is within the estimate it was admitted on + FIXED_BYTES');
	my @merged = grep { $_->[0] eq 'merged' } @att;
	cmp_ok(scalar(@merged), '>=', 4, 'main: ' . scalar(@merged) . ' inserter merges to judge the claims by');
	my @inexact = grep { my $n = 0; $n += (/-/ ? (split /-/)[1] - (split /-/)[0] + 1 : 1) for split /,/, $_->[1]; $n != int(($_->[2] + $cap - 1) / $cap) } @merged;
	is(scalar(@inexact), 0, "main: every merge's claim is the exact length of its output (ceil(output_bytes / $cap) pages)");
	cmp_ok((sort { $b <=> $a } map { $_->[7] } @att)[0], '<=', 64, 'main: no attempt\'s hold extended more than 64 blocks');
	my @done = map { decode_json($_) } split /\n/, $q->(q{SELECT jsonb_build_object('g', g, 'm', backend_merges, 'c', claims) FROM done ORDER BY g});
	is(scalar(@done), 16, 'main: both runs of eight writers reported');
	is(scalar(grep { $_->{m}{attempts} != outcome_sum($_->{m}) } @done), 0, 'main: in each writer, attempts is the sum of the nine outcomes (I32)');
	is(join(',', map { $_->{c}{hold_repaired} } @done) =~ /[^0,]/ ? 'repaired' : 'none', 'none', 'main: measure_claims shows hold_repaired = 0 in every writer (R14)');
	cmp_ok((sort { $b <=> $a } map { $_->{c}{max_hold_extended} } @done)[0], '<=', 64, 'main: and max_hold_extended <= 64 in every writer');
	my @trace_max = log_since($from) =~ /max_hold_extended=(\d+)/g;
	cmp_ok((sort { $b <=> $a } @trace_max)[0], '<=', 64, 'main: and in every claim line of the trace (' . scalar(@trace_max) . ' lines)');
	$show->();

	# the sampler opens no segment: with one cache file removed, a pass over both indexes leaves
	# cache_bytes as it was (a sampler that opens the index's segments would build the file again)
	my $chain = $q->("SELECT chain_id FROM bitbm25.test_manifest('m_b'::regclass) ORDER BY chain_id LIMIT 1");
	$q->("SELECT bitbm25.test_remove_cache_file('m_b'::regclass, $chain)");
	my $bytes0 = $q->("SELECT bitbm25.cache_bytes('m_b'::regclass) + bitbm25.cache_bytes('m_idx'::regclass)");
	$q->("SELECT * FROM bitbm25.measure_manifest_state('m_b'::regclass); SELECT * FROM bitbm25.measure_manifest_state('m_idx'::regclass)");
	is($q->("SELECT bitbm25.cache_bytes('m_b'::regclass) + bitbm25.cache_bytes('m_idx'::regclass)"), $bytes0, 'main: a sampler pass leaves cache_bytes() as it was');

	# ---- the operation shapes (C6, M5), each one op id, one start and one terminal record ----
	my $ops_since = sub { ops_in(log_since($_[0])) };
	my $phases = sub { my ($ops, $name) = @_; my ($op) = sort keys %{ $ops->{$name} // {} }; return ($op, $op ? join(' ', @{ $ops->{$name}{$op}{phases} }) : '') };
	# (1) a VACUUM with no dead rows: cleanup only, no bulk delete
	my $l = -s $node->logfile;
	$q->('VACUUM m');
	my $ops = $ops_since->($l);
	my ($op_a, $p_a) = $phases->($ops, 'm_idx');
	my ($op_b, $p_b) = $phases->($ops, 'm_b');
	is($p_a, 'start cleanup-start cleanup-end end', 'main (1): a VACUUM with no dead rows: cleanup only, m_idx');
	is($p_b, 'start cleanup-start cleanup-end end', 'main (1): and m_b');
	is($op_a, $op_b, 'main (1): the two index operations share one op id');
	like($op_a, qr/^\d+$/, 'main (1): the op id is one decimal');
	$judge->('(1)', 1);

	# (2) an ordinary VACUUM: rows deleted, one bulk-delete pair per index
	my $deleted = $q->("WITH d AS (DELETE FROM m WHERE id % 5 = 0 RETURNING 1) SELECT count(*) FROM d");
	my $live = $q->('SELECT count(*) FROM m');
	$l = -s $node->logfile;
	$q->('VACUUM m');
	my $text = log_since($l);
	$ops = ops_in($text);
	for my $n ('m_idx', 'm_b')
	{
		my ($op, $p) = $phases->($ops, $n);
		is($p, 'start bulkdelete-start bulkdelete-end cleanup-start cleanup-end end', "main (2): an ordinary VACUUM, $n: one bulk-delete pair between start and cleanup");
		my ($tuples, $removed) = $text =~ /index=$IDX{$n} table=\d+ op=$op kind=vacuum phase=bulkdelete-end .*? num_index_tuples=(\d+) estimated_count=false tuples_removed=(\d+)/;
		is("$tuples $removed", "$live $deleted", "main (2): ${n}'s bulkdelete-end says num_index_tuples = the live rows and tuples_removed = the deleted ones");
		my %swap_ops = map { $_ => 1 } $text =~ /bitbm25 swap: index=$IDX{$n} \S+ generation=\d+ \S+ kind=\w+ who=vacuum op=(\d+) /g;
		is(join(',', sort keys %swap_ops), $op, "main (2): ${n}'s VACUUM swaps (an exclusion, a merge, a recycle) all carry its op id (I14)");
	}
	unlike($text, qr/failsafe/, 'main (2): no failsafe ran');
	$judge->('(2)', 0);

	# (3) a VACUUM beside an INSERT: parked at its first cleanup (its operation open, the pending
	# list flushed), a session inserts a unit that flushes; the operation's own swaps are its alone
	# and the identity is the global one (I14: no identity per operation)
	my ($v, $vpid) = session();
	my $point = 'bitbm25-cleanup-before-merge';
	attach($v, $point);
	$l = -s $node->logfile;
	start($v, 'VACUUM m');
	parked($vpid, $point, 'main (3) the VACUUM');
	my ($w) = session();
	my $g_before = $q->("SELECT generation FROM bitbm25.measure_manifest_state('m_idx'::regclass)");
	$w->query_safe(unit_insert('m', 3, 7_000_000));
	cmp_ok($q->("SELECT generation FROM bitbm25.measure_manifest_state('m_idx'::regclass)"), '>', $g_before, 'main (3): the INSERT flushed while the operation was open');
	resume($point);
	is(finish($v), '', 'main (3): the VACUUM completes');
	$w->quit;
	$ops = $ops_since->($l);
	my ($op_c, $p_c) = $phases->($ops, 'm_idx');
	is($p_c, 'start cleanup-start cleanup-end end', 'main (3): the VACUUM beside the INSERT, m_idx: cleanup only, one terminal record');
	$judge->('(3)', 0);

	# (4) a VACUUM cancelled at the same point: its operation ends `abort`, nothing of it reaches
	# the census, and the next VACUUM opens a new operation
	($v, $vpid) = session();
	attach($v, $point);
	$l = -s $node->logfile;
	my $stats0 = $q->("SELECT pg_stat_clear_snapshot(); SELECT vacuum_count FROM pg_stat_all_tables WHERE relid = 'm'::regclass") =~ s/.*\n//sr;
	start($v, 'VACUUM m');
	parked($vpid, $point, 'main (4) the VACUUM');
	$q->("SELECT pg_cancel_backend($vpid)");
	like(finish($v), qr/ERROR:  57014: canceling statement due to user request/, 'main (4): the VACUUM is cancelled');
	$q->("SELECT injection_points_detach('$point')");
	$ops = $ops_since->($l);
	my ($op_d, $p_d) = $phases->($ops, 'm_idx');
	is($p_d, 'start cleanup-start abort', 'main (4): m_idx\'s operation: start, cleanup-start, abort (the log has no end)');
	is(join(',', sort keys %{ $ops->{m_b} // {} }), '', 'main (4): m_b never began: the VACUUM was cancelled in the first index');
	is($q->("SELECT pg_stat_clear_snapshot(); SELECT vacuum_count FROM pg_stat_all_tables WHERE relid = 'm'::regclass") =~ s/.*\n//sr, $stats0, 'main (4): the cancelled VACUUM is not in PostgreSQL\'s census');
	$v->quit;

	# (5) the next VACUUM: a new operation
	$l = -s $node->logfile;
	$q->('VACUUM m');
	$ops = $ops_since->($l);
	my ($op_e, $p_e) = $phases->($ops, 'm_idx');
	is($p_e, 'start cleanup-start cleanup-end end', 'main (5): the next VACUUM is a complete operation');
	isnt($op_e, $op_d, 'main (5): with an op id of its own, not the cancelled one\'s');
	$judge->('(5)', 0);

	my $c1 = anchor('end', 'm');
	my $r = account($from, $c0, $c1, \@samples, 'm');
	is(show($r), 'none', 'main: the trace is complete, the identity holds, the census reconciles');
	is($r->{ambiguous}, 0, 'main: no operation aborted after its cleanup ended: the interval is not ambiguous');
	my @ev = parse_trace(log_since($from));
	my $own = $r->{report}{ops}{"$IDX{m_idx}/$op_c"};
	my ($sta) = grep { $_->{type} eq 'maintenance' && $_->{op} eq $op_c && $_->{index} == $IDX{m_idx} && $_->{phase} eq 'start' } @ev;
	my ($trm) = grep { $_->{type} eq 'maintenance' && $_->{op} eq $op_c && $_->{index} == $IDX{m_idx} && $_->{phase} eq 'end' } @ev;
	my @beside = grep { $_->{type} eq 'swap' && $_->{index} == $IDX{m_idx} && $_->{n} > $sta->{n} && $_->{n} < $trm->{n} && $_->{op} == 0 && $_->{kind} eq 'flush' } @ev;
	cmp_ok(scalar(@beside), '>=', 1, "main (3): an inserter's flush swap lies inside the VACUUM's operation, which reports its own contribution (added $own->{added}, removed $own->{removed}) beside the global identity");
	note explain { map { $_ => $r->{report}{$_} } grep { $_ ne 'ops' } keys %{ $r->{report} } };
	$show->();
}

# ---- rounds: a table of two bitbm25 indexes through two bulk-delete rounds ----
# maintenance_work_mem at its least makes the heap pass stop for index vacuuming twice: two pairs of
# bulk-delete callbacks to each index, interleaved (the rounds visit index A then index B), and one
# operation per index, the two sharing one op id: a table operation the census counts once.

# a table `$t` of `$rows` rows of short text with two bitbm25 indexes `${t}_a` and `${t}_b`
sub small_table
{
	my ($t, $rows, @opts) = @_;
	$q->("CREATE TABLE $t (id serial, grp int, body text) WITH ($tbl)");
	$q->("INSERT INTO $t (grp, body) SELECT i % 8, 'w' || (i % 100) || ' x' || i FROM generate_series(1, $rows) i");
	$q->("CREATE INDEX ${t}_a ON $t USING bitbm25 (body) WITH (max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
	$q->("CREATE INDEX ${t}_b ON $t USING bitbm25 (body) WITH (max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
	register_table($t, "${t}_a", "${t}_b");
}

if (want('rounds'))
{
	small_table('r2', 60000);
	# dead rows on about 60 heap pages: two fills of the dead-item store at 64 kB
	my $deleted = $q->("WITH d AS (DELETE FROM r2 WHERE id <= 9000 AND id % 2 = 0 RETURNING 1) SELECT count(*) FROM d");
	my $from = -s $node->logfile;
	my $c0 = anchor('start', 'r2');
	my ($ret, $out, $err) = $node->psql('postgres', "SET maintenance_work_mem = '64kB'; VACUUM (VERBOSE) r2");
	my ($scans) = $err =~ /finished vacuuming "postgres\.public\.r2": index scans: (\d+)/;
	is($scans, 2, 'rounds: the heap pass stopped twice for index vacuuming (VERBOSE: index scans: 2)');
	my $c1 = anchor('end', 'r2');
	my $ops = ops_in(log_since($from));
	my ($opa, $opb) = map { (sort keys %{ $ops->{$_} })[0] } 'r2_a', 'r2_b';
	is($opa, $opb, 'rounds: both indexes\' operations share one op id');
	is(join(' ', @{ $ops->{r2_a}{$opa}{phases} }), 'start bulkdelete-start bulkdelete-end bulkdelete-start bulkdelete-end cleanup-start cleanup-end end', 'rounds: r2_a has two bulk-delete pairs, then cleanup');
	is(join(' ', @{ $ops->{r2_b}{$opb}{phases} }), 'start bulkdelete-start bulkdelete-end bulkdelete-start bulkdelete-end cleanup-start cleanup-end end', 'rounds: r2_b has two, and kept its own state (it has its own start)');
	# the rounds interleave: the callbacks of the two indexes alternate in the log
	my @order = map { $_->{index} == $IDX{r2_a} ? 'a' : 'b' } grep { $_->{type} eq 'maintenance' && $_->{phase} eq 'bulkdelete-start' } parse_trace(log_since($from));
	is(join('', @order), 'abab', 'rounds: the bulk-delete callbacks alternate between the indexes (round 1: a, b; round 2: a, b)');
	my $r = account($from, $c0, $c1, [], 'r2');
	is(show($r), 'none', 'rounds: the trace is complete and the census counts the one table operation once');
	is($r->{report}{'table r2'}{committed}, 1, 'rounds: one table operation');
	is($r->{report}{'table r2'}{census}, 1, 'rounds: and the census moved by one');
	my ($removed) = log_since($from) =~ /index=$IDX{r2_a} table=\d+ op=$opa kind=vacuum phase=cleanup-end .*? tuples_removed=(\d+)/;
	is($removed, $deleted, 'rounds: the second round\'s result carries both rounds\' removed rows (tuples_removed accumulates)');
}

# ---- parallel: VACUUM (PARALLEL 2) beside a serial VACUUM of the same data ----
# amparallelvacuumoptions is 0, so the AM's callbacks run in the leader (vacuumparallel.c:570-582)
# while the two btrees go to a worker and the leader: the trace shows one operation in the leader's
# backend and the same result a serial run returns.
if (want('parallel'))
{
	for my $t ('pv_ser', 'pv_par')
	{
		$q->("CREATE TABLE $t (id serial, grp int, body text) WITH ($tbl)");
		$q->("CREATE INDEX ${t}_b1 ON $t (id)");
		$q->("CREATE INDEX ${t}_b2 ON $t (grp, id)");
		$q->("CREATE INDEX ${t}_a ON $t USING bitbm25 (body) WITH (max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
		$q->("INSERT INTO $t (grp, body) SELECT i % 8, 'w' || (i % 100) || ' x' || i FROM generate_series(1, 30000) i");
		$q->("DELETE FROM $t WHERE id % 3 = 0");
		register_table($t, "${t}_a");
	}
	my $live = $q->('SELECT count(*) FROM pv_ser');
	my $from = -s $node->logfile;
	my %res;
	for my $mode (['pv_ser', 'VACUUM (PARALLEL 0, VERBOSE)'], ['pv_par', 'VACUUM (PARALLEL 2, VERBOSE)'])
	{
		my ($t, $cmd) = @$mode;
		my $l = -s $node->logfile;
		my ($ret, $out, $err) = $node->psql('postgres', "SET min_parallel_index_scan_size = 0; $cmd $t");
		my $text = log_since($l);
		my $ops = ops_in($text);
		my ($op) = keys %{ $ops->{"${t}_a"} };
		is(join(' ', @{ $ops->{"${t}_a"}{$op}{phases} }), 'start bulkdelete-start bulkdelete-end cleanup-start cleanup-end end', "parallel: $t: one operation, one bulk-delete pair");
		my ($r1) = $text =~ /index=$IDX{"${t}_a"} table=\d+ op=$op kind=vacuum phase=bulkdelete-end generation=\d+ segments=\d+( .*)$/m;
		my ($r2) = $text =~ /index=$IDX{"${t}_a"} table=\d+ op=$op kind=vacuum phase=cleanup-end generation=\d+ segments=\d+( .*)$/m;
		my ($pages, $reusable) = $err =~ /index "${t}_a": pages: (\d+) in total, \d+ newly deleted, \d+ currently deleted, (\d+) reusable/;
		$res{$t} = { bulk => $r1 =~ s/^\s+//r, cleanup => $r2 =~ s/^\s+//r, verbose => "$pages $reusable", err => $err, pid => $ops->{"${t}_a"}{$op}{pid} };
		my ($np, $free) = $r2 =~ /num_pages=(\d+) .* pages_free=(\d+)/;
		is("$np $free", "$pages $reusable", "parallel: $t: the trace's num_pages and pages_free are VERBOSE's index line (pages in total, reusable)");
		like($res{$t}{bulk}, qr/num_index_tuples=$live estimated_count=false tuples_removed=\d+ /, "parallel: $t: bulkdelete-end's num_index_tuples is the $live live rows");
	}
	my ($n, $s) = $res{pv_par}{err} =~ /launched (\d+) parallel vacuum (workers?) for index vacuuming/ ? ($1, $2) : (0, '');
	cmp_ok($n, '>=', 1, 'parallel: VERBOSE says it launched parallel vacuum workers for index vacuuming');
	is($s, $n == 1 ? 'worker' : 'workers', "parallel: in the " . ($n == 1 ? 'singular' : 'plural') . " form for $n");
	unlike($res{pv_ser}{err}, qr/launched/, 'parallel: the serial run launched none');
	is($res{pv_par}{bulk}, $res{pv_ser}{bulk}, 'parallel: bitbm25\'s bulk-delete result is the serial run\'s');
	is($res{pv_par}{cleanup}, $res{pv_ser}{cleanup}, 'parallel: and its cleanup result');
	is($res{pv_par}{verbose}, $res{pv_ser}{verbose}, 'parallel: and its page fields in VERBOSE');
	# every callback ran in the backend that ran the VACUUM (the leader), whose pid the statement log names
	my @pids = map { $_->{pid} } grep { $_->{type} eq 'maintenance' && $_->{index} == $IDX{pv_par_a} } parse_trace(log_since($from));
	my %uniq = map { $_ => 1 } @pids;
	is(scalar(keys %uniq), 1, 'parallel: the AM\'s callbacks all ran in one process (the leader)');
	my ($leader) = log_since($from) =~ /\[(\d+)\] \S+ LOG:  statement: VACUUM \(PARALLEL 2, VERBOSE\) pv_par/;
	is((keys %uniq)[0], $leader, 'parallel: which is the process that ran the statement');
}

# ---- cancelled: a VACUUM cancelled in heap truncation, after bitbm25's cleanup (I1, C9) ----
# `vacuum_truncate` on, the table's tail deleted, another session holding ACCESS SHARE: the VACUUM
# waits in lazy_truncate_heap (wait_event VacuumTruncate) after its cleanup, and is cancelled
# there. The trace shows cleanup-end then abort; PostgreSQL did not count it (the census moved by
# 0), but the harness can't know that from the trace, so the interval is ambiguous, not passed.
# A checker that counts a table operation whose cleanups ended as completed, instead, disagrees
# with the census on this very run.
if (want('cancelled'))
{
	$q->("CREATE TABLE tr (id serial, body text) WITH (autovacuum_enabled = off)");
	$q->("INSERT INTO tr (body) SELECT 'w' || (i % 100) || ' x' || i FROM generate_series(1, 30000) i");
	$q->("CREATE INDEX tr_idx ON tr USING bitbm25 (body) WITH (max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
	register_table('tr', 'tr_idx');
	$q->("DELETE FROM tr WHERE id > 12000");
	my $from = -s $node->logfile;
	my $c0 = anchor('start', 'tr');
	my ($h) = session();
	$h->query_safe('BEGIN; LOCK TABLE tr IN ACCESS SHARE MODE');
	my ($v, $vpid) = session();
	start($v, 'VACUUM tr');
	ok(eventually("SELECT count(*) = 1 FROM pg_stat_activity WHERE pid = $vpid AND wait_event = 'VacuumTruncate'"), "cancelled: the VACUUM waits in lazy_truncate_heap (wait_event = 'VacuumTruncate')");
	$q->("SELECT pg_cancel_backend($vpid)");
	like(finish($v), qr/ERROR:  57014: canceling statement due to user request/, 'cancelled: the VACUUM is cancelled there');
	$h->query_safe('COMMIT');
	my $c1 = anchor('end', 'tr');
	my $ops = ops_in(log_since($from));
	my ($op) = keys %{ $ops->{tr_idx} };
	is(join(' ', @{ $ops->{tr_idx}{$op}{phases} }), 'start bulkdelete-start bulkdelete-end cleanup-start cleanup-end abort', 'cancelled: the trace shows cleanup-end, then abort');
	is($c1->{tr} - $c0->{tr}, 0, 'cancelled: PostgreSQL\'s census did not count it (the census moved by 0)');
	my $r = account($from, $c0, $c1, [], 'tr');
	is($r->{ambiguous}, 1, 'cancelled: the harness classifies the interval as ambiguous (invalid, rerun), not as passed');
	is(show($r), 'none', 'cancelled: and finds nothing else wrong with the trace');
	my $strict = accounting(events => [parse_trace(log_since($from))], start => 'start', end => 'end', indexes => { tr_idx => $IDX{tr_idx} }, tables => { tr => $TAB{tr} }, census => { tr => [$c0->{tr}, $c1->{tr}] }, strict => 1);
	like(show($strict), qr/tr: the census moved by 0, the committed table operations are 1/, 'cancelled: negative control: a checker that counts cleanup-end as completion fails on this run');
	$_->quit for ($h, $v);
}

# ---- validate: CREATE INDEX CONCURRENTLY's validation pass (I24, I35) ----
# A validation calls ambulkdelete and never amvacuumcleanup: its operation (kind=validate) ends where
# its bulk delete returns, so the entry is gone before the point bitbm25-validate-end-logged, and
# the transaction's commit or abort callback finds nothing to log a second time.
if (want('validate'))
{
	for my $t ('va1', 'va2', 'va3')
	{
		$q->("CREATE TABLE $t (id serial, body text) WITH ($tbl)");
		$q->("INSERT INTO $t (body) SELECT 'w' || (i % 100) || ' x' || i FROM generate_series(1, 3000) i");
	}
	my $point = 'bitbm25-validate-end-logged';
	my $from = -s $node->logfile;
	# two at once, each parked right after the AM logged its `end`
	$q->("SELECT injection_points_attach('$point', 'wait')");    # for every backend: one name, two parked
	my ($s1, $p1) = session();
	my ($s2, $p2) = session();
	start($s1, "CREATE INDEX CONCURRENTLY va1_idx ON va1 USING bitbm25 (body)");
	start($s2, "CREATE INDEX CONCURRENTLY va2_idx ON va2 USING bitbm25 (body)");
	ok(eventually("SELECT count(*) = 2 FROM pg_stat_activity WHERE wait_event = '$point'"), 'validate: both validations parked at bitbm25-validate-end-logged (pg_stat_activity.wait_event), their operations ended in the trace');
	# their operations already ended in the trace, before either transaction commits
	my $mid = ops_in(log_since($from));
	%IDX = (%IDX, va1_idx => oid('va1_idx'), va2_idx => oid('va2_idx'));
	$mid = ops_in(log_since($from));
	is(join(',', map { join(' ', @{ $mid->{$_}{(keys %{ $mid->{$_} })[0]}{phases} }) } 'va1_idx', 'va2_idx'), 'start bulkdelete-start bulkdelete-end end,start bulkdelete-start bulkdelete-end end', 'validate: at the park each pass has logged its end, at its bulk delete\'s return');
	resume($point, 2);
	is(finish($s1), '', 'validate: the first validation commits');
	is(finish($s2), '', 'validate: the second commits');
	my $ops = ops_in(log_since($from));
	my ($op1) = keys %{ $ops->{va1_idx} };
	my ($op2) = keys %{ $ops->{va2_idx} };
	isnt($op1, $op2, 'validate: each pass has an op id of its own');
	for my $n ('va1_idx', 'va2_idx')
	{
		my ($op) = keys %{ $ops->{$n} };
		is(scalar(keys %{ $ops->{$n} }), 1, "validate: $n: one operation");
		is($ops->{$n}{$op}{kind}, 'validate', "validate: $n: kind=validate");
		is(join(' ', @{ $ops->{$n}{$op}{phases} }), 'start bulkdelete-start bulkdelete-end end', "validate: $n: start, one bulk-delete pair, end at the bulk delete's return, and no second terminal record at commit");
	}
	isnt($ops->{va1_idx}{$op1}{pid}, $ops->{va2_idx}{$op2}{pid}, 'validate: the two passes ran in two backends');
	is($q->("SELECT count(*) FROM pg_index WHERE indexrelid IN ('va1_idx'::regclass, 'va2_idx'::regclass) AND indisvalid"), 2, 'validate: both indexes are valid');
	# validation then abort: an ERROR at the same point, after the AM logged `end`, before validation commits
	my ($s3) = session();
	$q->("SELECT injection_points_attach('$point', 'error')");
	$from = -s $node->logfile;
	$s3->query("CREATE INDEX CONCURRENTLY va3_idx ON va3 USING bitbm25 (body)");
	my $err = $s3->{stderr};
	like($err, qr/ERROR:.*bitbm25-validate-end-logged/, 'validate: the validation raised its ERROR at the point');
	$s3->{stderr} = '';
	$IDX{va3_idx} = oid('va3_idx');
	$ops = ops_in(log_since($from));
	my ($op3) = keys %{ $ops->{va3_idx} };
	is(join(' ', @{ $ops->{va3_idx}{$op3}{phases} }), 'start bulkdelete-start bulkdelete-end end', 'validate: validation then abort: exactly one terminal record, its end (no abort, no incomplete)');
	is($q->("SELECT indisvalid FROM pg_index WHERE indexrelid = 'va3_idx'::regclass"), 'f', 'validate: the aborted validation left the index invalid');
	$q->("SELECT injection_points_detach('$point')");
	$_->quit for ($s1, $s2, $s3);
}

# ---- memory: the AM's maximizing cases (C15, C17; R14's validation, review finding 7) ----
# Each attempt is read through its own attempt scope (test_last_merge().heap_peak), and each class
# A1 to A6 through test_last_merge_sites(): the case's classes have 0 < peak <= charge with peak at
# least the class's floor (the floor shows the case reached its site), every other class's peak is
# within its charge. The attempt here is `test_insert_merge`: aminsertcleanup's own attempt on the
# index as it stands (no flush of its own), so the inputs are the seeded pair.

my %next;     # the next entropy seed of each table
# a unit at flush limit `$limit`: 32 rows of 2,000 bytes and a last row that takes the pending list
# just past the limit, so the unit flushes once, at its end, leaving a segment of the same size
sub unit_sql
{
	my ($t, $limit) = @_;
	$limit //= $LIMIT;
	my $big = $limit == $LIMIT ? 76_000 : $limit - 55_000;
	my ($from, $to) = ($next{$t}, $next{$t} + 32);
	$next{$t} = $to + 1;
	return "INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN $big ELSE 2000 END) FROM generate_series($from, $to) i";
}
my $tables = 0;
# a table with an index that merges nothing on insert and `$o{segments}` flushed segments of one size
sub fixture
{
	my (%o) = @_;
	my $t = $o{name} // 'mt' . ++$tables;
	my $limit = $o{limit} // $LIMIT;
	my $with = "max_mutable_segment_size = $limit, pending_analyzed = false" . ($o{with} ? ", $o{with}" : '');
	$q->("CREATE TABLE $t (id serial, body text) WITH ($tbl)");
	$q->("CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH ($with)");
	$next{$t} = 1;
	$q->(unit_sql($t, $limit)) for 1 .. ($o{segments} // 2);
	return $t;
}
sub chain_ids { my ($t, $n) = @_; return $q->("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('${t}_idx'::regclass) ORDER BY chain_id DESC LIMIT $n) s") }
# the attempt's AM sites: class => { charge, peak }
sub sites
{
	my ($s) = @_;
	my %h;
	for my $l (split /\n/, $s->query_safe("SELECT class, coalesce(charge::text, ''), peak FROM bitbm25.test_last_merge_sites()"))
	{
		my ($c, $ch, $p) = split /\|/, $l;
		$h{$c} = { charge => $ch eq '' ? undef : $ch, peak => $p };
	}
	return \%h;
}
# the pages of a pages text such as `501-510,512`, and the maximal runs of consecutive blocks they make
sub pages_of { map { /^(\d+)-(\d+)$/ ? ($1 .. $2) : $_ } grep { length } split /,/, $_[0] }
sub runs_of { my @p = sort { $a <=> $b } map { pages_of($_) } @_; my $n = 0; for my $i (0 .. $#p) { $n++ if $i == 0 || $p[$i] != $p[$i - 1] + 1 } return $n }
# the sites' own checks: every class within its charge, the case's classes reached (peak > 0) and
# at their floors
sub check_sites
{
	my ($label, $s, $floors) = @_;
	my $h = sites($s);
	for my $c (sort keys %$h)
	{
		ok(defined $h->{$c}{charge} && $h->{$c}{peak} <= $h->{$c}{charge}, "$label: ${c}'s peak ($h->{$c}{peak}) is within its charge (" . ($h->{$c}{charge} // 'none') . ')');
	}
	for my $c (sort keys %$floors)
	{
		cmp_ok($h->{$c}{peak}, '>', 0, "$label: ${c}'s site was reached");
		cmp_ok($h->{$c}{peak}, '>=', $floors->{$c}, "$label: ${c}'s peak ($h->{$c}{peak}) is at its floor ($floors->{$c})");
	}
	return $h;
}
# maintenance_work_mem (kB) that admits the run `$ids` of `$t` with `$slack` bytes over its need
sub budget_kb { my ($t, $ids, $slack) = @_; my $need = $q->("SELECT bitbm25.test_prepare_run('${t}_idx'::regclass, ARRAY[$ids]::int8[])"); return (int(($need + $FIXED + $slack) / 1024), $need) }

# the manifest's encoded size now, as an attempt that defers at the planning floor records it (the
# attempt does nothing else: no flush, no merge)
sub manifest_bytes
{
	my ($t) = @_;
	my ($s) = session();
	$s->query_safe("SET maintenance_work_mem = '1MB'");
	$s->query_safe("SELECT bitbm25.test_insert_merge('${t}_idx'::regclass)");
	my $e = last_merge($s)->{manifest_bytes};
	$s->quit;
	return $e;
}
# a new session that warms its descriptor with one row, as a backend that has inserted has, with
# the budget `$kb` kB (and the claim trace when asked)
sub warm_session
{
	my ($t, $kb, %o) = @_;
	my ($s, $pid) = session();
	$s->query_safe("SET maintenance_work_mem = '${kb}kB'");
	$s->query_safe('SET bitbm25.test_claim_trace = on') if $o{trace};
	$s->query_safe("SET bitbm25.test_manifest_cap = '$o{cap}'") if $o{cap};
	$s->query_safe("INSERT INTO $t (body) VALUES ('warm')");
	return ($s, $pid);
}
sub attempt { my ($s, $t) = @_; $s->query_safe("SELECT bitbm25.test_insert_merge('${t}_idx'::regclass)"); return last_merge($s) }
sub state { my ($t) = @_; return $q->("SELECT row_to_json(r) FROM bitbm25.measure_manifest_state('${t}_idx'::regclass) r") }
# an attempt's own peak is within the estimate it was admitted on (R14 allows FIXED_BYTES more; these
# cases' peaks, 2 to 24 MB, need none of it, and with it the check would pass mem_runs' and
# mem_entries' peaks, under 4 MiB, at any estimate: M10)
sub within_estimate { my ($label, $l) = @_; cmp_ok($l->{heap_peak}, '<=', $l->{estimate}, "$label: the attempt's own peak ($l->{heap_peak}) is within its estimate ($l->{estimate}), FIXED_BYTES aside") }

# ---- manifest_runs_max (A1, A2, A4, A6 over runs) ----
# a manifest at least 90% one-page free runs beside two eligible small segments, so there is a
# candidate (RC-I10). I7: test_prepare_run already includes the AM terms at the current size, so
# the budget is its estimate + FIXED_BYTES + 2 MiB. Scaled: three test_fragment_free calls (each
# extends blocks in proportion to the free list it finds, which is quadratic: the plan's 2 MiB
# manifest of runs would take gigabytes of file), 2,400 runs and 19 KB; the gates run the same
# classes at the manifest bound.
if (want('mem_runs'))
{
	my $t = fixture(name => 'mr1', segments => 2);
	my $pair = chain_ids($t, 2);
	$q->("SELECT bitbm25.test_fragment_free('${t}_idx'::regclass, 800)") for 1 .. 3;
	my $E = manifest_bytes($t);
	my $st = decode_json(state($t));
	cmp_ok($st->{free_runs} * 8, '>=', 0.9 * $E, "mem_runs: the manifest ($E bytes) is at least 90% one-page free runs ($st->{free_runs} runs of 8 bytes)");
	is($st->{segments}, 2, 'mem_runs: beside the two eligible segments');
	my ($kb) = budget_kb($t, $pair, 2 << 20);
	my ($s) = warm_session($t, $kb);
	my $l = attempt($s, $t);
	is($l->{outcome}, 'merged', 'mem_runs: the attempt merges');
	is($l->{inputs}, $pair, 'mem_runs: its inputs are exactly the seeded pair');
	cmp_ok($l->{need}, '<=', $l->{budget}, "mem_runs: need ($l->{need}) <= budget ($l->{budget})");
	cmp_ok($l->{budget}, '<', $l->{need} + (4 << 20), 'mem_runs: and the budget is under need + 4 MiB');
	is($l->{manifest_bytes}, $E, 'mem_runs: planned over the manifest as shaped');
	check_sites('mem_runs', $s, { A1 => $E, A2 => $st->{segments} * 8, A4 => $E, A6 => 2 * $E });
	within_estimate('mem_runs', $l);
	$s->quit;
}

# ---- manifest_entries_max: the same with segment entries only ----
if (want('mem_entries'))
{
	$q->("CREATE TABLE me1 (id serial, grp int, body text) WITH ($tbl)");
	$q->("INSERT INTO me1 (body) SELECT 'w' || (i % 100) || ' x' || i FROM generate_series(1, 8000) i");
	$q->("CREATE INDEX me1_idx ON me1 USING bitbm25 (body) WITH (target_segment_count = 400, max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
	$next{me1} = 1;
	$q->(unit_sql('me1')) for 1 .. 2;
	my $pair = chain_ids('me1', 2);
	my $E = manifest_bytes('me1');
	my $st = decode_json(state('me1'));
	cmp_ok($st->{segments}, '>=', 400, "mem_entries: a manifest of $st->{segments} segment entries ($E bytes)");
	cmp_ok($st->{free_runs} * 8, '<=', 0.1 * $E, 'mem_entries: at least 90% entries, the free runs ' . $st->{free_runs} * 8 . ' bytes');
	my ($kb) = budget_kb('me1', $pair, 2 << 20);
	my ($s) = warm_session('me1', $kb);
	my $l = attempt($s, 'me1');
	is($l->{outcome}, 'merged', 'mem_entries: the attempt merges');
	cmp_ok($l->{need}, '<=', $l->{budget}, "mem_entries: need ($l->{need}) <= budget ($l->{budget})");
	check_sites('mem_entries', $s, { A1 => $E, A2 => $st->{segments} * 8, A4 => $E, A6 => 2 * $E });
	within_estimate('mem_entries', $l);
	$s->quit;
}

# ---- metadata_max (A3; RC-I10; review finding 7) ----
# Task 9's wide fixture through SQL (as wide_index builds it: the 190-word stopword_list, then
# test_widen_paths(idx, 1000): each numeric path a field and three columns), its segments flushed
# at the least limit, then max_mutable_segment_size = 64 MiB and max_merged_segment_size = 256 MiB so
# `insert_cap` (min(4 x flush, max_merged x 1024)) is 256 MiB and admits the wide output.
# Finding 7: openings are sequential and each frees its section entries before the next, so a cold
# attempt's A3 peak is the largest opening above the retained metadata at that point (each
# `Segment::from_bytes` is its own site, opened above what the earlier ones kept): at least the
# largest input header's `test_segment_metadata` and, because the openings do not overlap, below
# their sum (the charge). A mapping already verified in the backend sits in the attempt's base and
# is not opened again.
sub wide_fixture
{
	my ($t) = @_;
	my $stop = join(' ', map { sprintf('w%04d', $_) } 0 .. 189);
	$q->("CREATE TABLE $t (id serial, body text, doc jsonb) WITH ($tbl)");
	$q->("CREATE INDEX ${t}_idx ON $t USING bitbm25 (body, doc) WITH (max_mutable_segment_size = $LIMIT, max_merged_segment_size = 262144, stopword_list = '$stop', pending_analyzed = false)");
	$q->("SELECT bitbm25.test_widen_paths('${t}_idx'::regclass, 1000)");
	$next{$t} = 1;
	$q->(unit_sql($t)) for 1 .. 2;
	$q->("ALTER INDEX ${t}_idx SET (max_mutable_segment_size = 67108864)");
}
if (want('mem_meta'))
{
	wide_fixture('mw1');
	my @ids = split /,/, chain_ids('mw1', 2);
	my @headers = map { $q->("SELECT bitbm25.test_segment_metadata('mw1_idx'::regclass, $_)") } @ids;
	cmp_ok($headers[0], '>', 64 << 10, "mem_meta: each input header's metadata is over 64 KiB ($headers[0] and $headers[1] bytes, test_segment_metadata)");
	cmp_ok($headers[1], '>', 64 << 10, 'mem_meta: both');
	my $bytes = $q->("SELECT sum(bytes) FROM bitbm25.test_manifest('mw1_idx'::regclass)");
	my ($kb, $est) = budget_kb('mw1', "$ids[0],$ids[1]", 2 << 20);
	my ($s) = warm_session('mw1', $kb);
	# the slot tables' growth the attempt admits beside the headers (A3, Codex I2)
	my $growth = $s->query_safe("SELECT bitbm25.test_slot_growth('mw1_idx'::regclass)");
	my $l = attempt($s, 'mw1');
	is($l->{outcome}, 'merged', "mem_meta: the cold attempt merges the two wide segments ($bytes bytes in, $l->{output_bytes} out)");
	cmp_ok($l->{output_bytes}, '<=', 256 << 20, 'mem_meta: the output is under the insert cap (256 MiB)');
	my $sum = $headers[0] + $headers[1];
	my $max = $headers[0] > $headers[1] ? $headers[0] : $headers[1];
	my $h = check_sites('mem_meta', $s, { A3 => $max });
	is($h->{A3}{charge}, $sum + $growth, "mem_meta: A3's charge is the inputs' summed metadata and the slot tables' growth ($growth bytes)");
	cmp_ok($h->{A3}{peak}, '<', $sum, "mem_meta: and its peak ($h->{A3}{peak}) is under their sum: the openings are sequential, not at once (finding 7)");
	within_estimate('mem_meta', $l);
	$s->quit;
	# a mapping verified in the backend already is in the attempt's base: no opening, so a far lower A3
	wide_fixture('mw2');
	my @ids2 = split /,/, chain_ids('mw2', 2);
	my ($kb2) = budget_kb('mw2', "$ids2[0],$ids2[1]", 2 << 20);
	my ($w) = warm_session('mw2', $kb2);
	$w->query_safe("SELECT bitbm25.test_search('mw2_idx'::regclass, 'w1', 1)");
	cmp_ok(row($w, "SELECT metadata_bytes FROM bitbm25.measure_mappings('mw2_idx'::regclass)")->{metadata_bytes}, '>=', $max / 2, 'mem_meta: warm: the backend holds the inputs\' metadata before the attempt');
	my $lw = attempt($w, 'mw2');
	is($lw->{outcome}, 'merged', 'mem_meta: warm: the attempt merges');
	my $hw = sites($w);
	cmp_ok($hw->{A3}{peak}, '<', $max / 2, "mem_meta: warm: A3's peak ($hw->{A3}{peak}) is far below one opening ($max): the mappings were in the attempt's base");
	$w->quit;
	# the run's estimate is the wide output schema's: a budget a megabyte short of it leaves the run
	# over budget, with no chain id and no claim; the setting that admits it merges it
	wide_fixture('mw3');
	my @ids3 = split /,/, chain_ids('mw3', 2);
	my ($kb3, $est3) = budget_kb('mw3', "$ids3[0],$ids3[1]", 0);
	my ($b) = warm_session('mw3', int(($est3 + $FIXED - (1 << 20)) / 1024));
	my $m0 = merges($b);
	my $lb = attempt($b, 'mw3');
	my $m1 = merges($b);
	is(join(' ', $lb->{outcome}, $m1->{left_over_budget} - $m0->{left_over_budget}, $lb->{chain_ids_taken}, "[$lb->{claimed_pages}]"), 'no_run 1 0 []', 'mem_meta: a run 1 MiB over its budget is left over budget: no chain id, no claim');
	$b->query_safe("SET maintenance_work_mem = '" . int(($est3 + $FIXED + (1 << 20)) / 1024) . "kB'");
	my $lm = attempt($b, 'mw3');
	is($lm->{outcome}, 'merged', 'mem_meta: and the same run merges once the setting admits it');
	within_estimate('mem_meta', $lm);
	$b->quit;
}

# ---- claim_runs_max (A4, A5) ----
# 200 one-page free runs beside two eligible segments whose merge claims more than that, the budget
# sized as for manifest_runs_max. Finding 7: the metapage's fixed fields (124 bytes) take part of
# the half-page the allocator keeps for a record, so 500 runs do not fit an ordinary 8 KiB build
# (their record, 4,132 bytes, is over CAPACITY / 2 = 4,072) and the allocator would pass them by;
# 200 do fit, and the case requires the claim to take every one of them. Scaled: the segments are
# 1 MiB flushes (the output about 300 pages), not the 4 MB outputs of the plan's 500-run case.
if (want('mem_claims'))
{
	my $t = fixture(name => 'mc1', limit => 1048576, segments => 2);
	my $pair = chain_ids($t, 2);
	my $free = $q->("SELECT bitbm25.test_fragment_free('${t}_idx'::regclass, 200)");
	my @free = split /,/, $free;
	is(scalar(@free), 200, 'mem_claims: 200 one-page free runs');
	is(join(',', split /,/, $q->("SELECT bitbm25.test_free_pages('${t}_idx'::regclass)")), $free, 'mem_claims: and they are the whole free list');
	my $E = manifest_bytes($t);
	my ($kb) = budget_kb($t, $pair, 2 << 20);
	my ($s) = warm_session($t, $kb, trace => 1);
	my $l = attempt($s, $t);
	is($l->{outcome}, 'merged', 'mem_claims: the attempt merges');
	is($l->{inputs}, $pair, 'mem_claims: the seeded pair');
	my %claimed = map { $_ => 1 } pages_of($l->{claimed_pages});
	my $n = scalar(keys %claimed);
	cmp_ok($n, '>', 200 + 64, "mem_claims: the claim is $n pages: the 200 free runs and more than 64 blocks to extend");
	is(scalar(grep { $claimed{$_} } @free), 200, 'mem_claims: the claim consumed every one of the 200 free runs');
	my @holds = grep { $_->{kind} eq 'merge' } @{ decode_json($s->query_safe("SELECT coalesce(json_agg(row_to_json(h) ORDER BY claim, hold), '[]') FROM bitbm25.test_claim_holds() h")) };
	my $runs = runs_of(map { $_->{recorded} } @holds);
	cmp_ok($runs, '>=', 200, "mem_claims: the claim's holds recorded $runs runs of blocks (test_claim_holds)");
	check_sites('mem_claims', $s, { A4 => $E, A5 => 8 * $runs });
	within_estimate('mem_claims', $l);
	# the claim extended its blocks outside its holds (R14, I45): none past 64 in a hold, none repaired
	cmp_ok((sort { $b <=> $a } map { $_->{hold_extended} } @holds)[0], '<=', 64, "mem_claims: no hold extended more than 64 blocks (the claim extended " . ($n - 200) . ' in all)');
	my $c = row($s, 'SELECT * FROM bitbm25.measure_claims()');
	is(join(' ', $c->{hold_repaired}, $c->{max_hold_extended} <= 64 ? 'within' : 'over'), '0 within', 'mem_claims: measure_claims: hold_repaired 0, max_hold_extended within 64');
	$s->quit;
}

# ---- swap_max (A6) ----
# Retired one-page chains held by a REPEATABLE READ snapshot make the manifest at least 90% retired
# entries (test_pad_manifest: 33 bytes an entry; the plan's 50 merge-and-VACUUM cycles retire a few
# pages each); the run's estimate sets the budget. 60,000 entries make a manifest of 2 MB and a need
# near 100 MiB, as the plan sizes it; T52_SWAP=6000 shortens a development run.
if (want('mem_swap'))
{
	my $t = fixture(name => 'ms1', segments => 2);
	my $pair = chain_ids($t, 2);
	my ($snap) = session();
	$snap->query_safe("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM $t");
	for (my $left = $ENV{T52_SWAP} // 60000; $left > 0; $left -= 40000)
	{
		$q->("SELECT bitbm25.test_pad_manifest('${t}_idx'::regclass, " . ($left > 40000 ? 40000 : $left) . ')');
	}
	my $E = manifest_bytes($t);
	cmp_ok($q->("SELECT count(*) FROM bitbm25.test_retired('${t}_idx'::regclass)") * 33, '>=', 0.9 * $E, "mem_swap: the manifest ($E bytes) is at least 90% retired entries");
	my ($kb) = budget_kb($t, $pair, 2 << 20);
	my ($s) = warm_session($t, $kb);
	my $l = attempt($s, $t);
	is($l->{outcome}, 'merged', 'mem_swap: the attempt merges');
	is($l->{inputs}, $pair, 'mem_swap: the seeded pair');
	check_sites('mem_swap', $s, { A6 => 2 * $E });
	within_estimate('mem_swap', $l);
	$snap->query_safe('COMMIT');
	$_->quit for ($s, $snap);
}

# ---- manifest_at_cap (A1 at the bound) ----
# A manifest grown to within one page under the manifest bound is planned, its A1 site's peak within
# its charge, and the attempt merges the seeded pair, its swap (A6) and its peak within their
# charges and its estimate; grown past it, the next attempt ends deferred_planning with no page walked and
# the refusal manifest-too-large, with maintenance_work_mem = 1 GB. The bound is INSERT_MANIFEST_BYTES
# (4 MiB: about 120,000 retired chains, a 1 GB index file); T52_CAP=131072 shortens a development run.
if (want('mem_cap'))
{
	my $t = fixture(name => 'mk1', segments => 2);
	my $pair = chain_ids($t, 2);
	my $CAP = $ENV{T52_CAP} // 4194304;
	my ($snap) = session();
	$snap->query_safe("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM $t");
	my $E = manifest_bytes($t);
	for my $try (1 .. 12)
	{
		last if $E > $CAP - 8192 && $E <= $CAP;
		my $n = int(($CAP - 4096 - $E) / 33);
		$q->("SELECT bitbm25.test_pad_manifest('${t}_idx'::regclass, " . ($n > 40000 ? 40000 : $n) . ')');
		$E = manifest_bytes($t);
	}
	cmp_ok($E, '>', $CAP - 8192, "mem_cap: the manifest ($E bytes) is within one page of the bound ($CAP)");
	cmp_ok($E, '<=', $CAP, 'mem_cap: and not over it');
	my ($s) = warm_session($t, 1048576, cap => $CAP);
	my $l = attempt($s, $t);
	isnt($l->{refusal}, 'manifest-too-large', 'mem_cap: planned at the bound');
	is($l->{outcome}, 'merged', "mem_cap: and the attempt merges ($l->{output_bytes} bytes out)");
	is($l->{inputs}, $pair, 'mem_cap: the seeded pair');
	check_sites('mem_cap', $s, { A1 => $E, A6 => 2 * $E });
	within_estimate('mem_cap', $l);
	$q->("SELECT bitbm25.verify('${t}_idx'::regclass)");
	$q->("SELECT bitbm25.test_pad_manifest('${t}_idx'::regclass, 400)");
	my $over = manifest_bytes($t);
	cmp_ok($over, '>', $CAP, "mem_cap: grown past the bound ($over bytes)");
	my $m0 = merges($s);
	my $lo = attempt($s, $t);
	is(join(' ', $lo->{outcome}, $lo->{refusal}, $lo->{walked_pages}), 'deferred_planning manifest-too-large 0', 'mem_cap: the next attempt defers at planning, walking no page');
	$snap->query_safe('COMMIT');
	$_->quit for ($s, $snap);
}

# ---- consecutive statements in one backend: one merged, one cancelled at -copy, one errored ----
# Each has its own attempt scope, and after each the backend's live bytes return to their level
# before it, plus the slots' metadata_bytes delta (measure_mappings), plus at most 16 KiB of planner
# state (Rejections, slot tables and their capacities; RC-I11, as Task 9's retained-metadata test allows).
if (want('mem_consec'))
{
	my $t = fixture(name => 'mq1', segments => 6);
	my $idx = "${t}_idx";
	my ($s, $pid) = warm_session($t, 65536);
	my $live = sub { row($s, 'SELECT live FROM bitbm25.measure_heap_scope(false)')->{live} };
	my $meta = sub { row($s, "SELECT metadata_bytes FROM bitbm25.measure_mappings('$idx'::regclass)")->{metadata_bytes} };
	my $step = sub
	{
		my ($label, $before, $m_before, $outcome) = @_;
		my ($after, $m_after) = ($live->(), $meta->());
		my $l = last_merge($s);
		is($l->{outcome}, $outcome, "mem_consec: $label ends $outcome");
		cmp_ok($after, '<=', $before + ($m_after - $m_before) + 16384, "mem_consec: $label: live bytes ($after) return to their level before it ($before) + the slots' metadata delta (" . ($m_after - $m_before) . ') + 16 KiB');
		cmp_ok($l->{heap_peak}, '>', 0, "mem_consec: $label: its own attempt scope has a peak ($l->{heap_peak})");
		cmp_ok($l->{heap_peak}, '<=', $l->{estimate} + $FIXED, "mem_consec: $label: and within its estimate + FIXED_BYTES") if defined $l->{estimate};
		return ($after, $m_after, $l);
	};
	# a first statement warms what a backend keeps for good (its caches, its tables)
	$s->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	is(last_merge($s)->{outcome}, 'merged', 'mem_consec: a first merge warms the backend');
	my ($l0, $m0) = ($live->(), $meta->());
	# (1) merged
	$s->query_safe("SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	my ($l1, $m1, $r1) = $step->('the merged statement', $l0, $m0, 'merged');
	# (2) cancelled at -copy
	my $point = 'bitbm25-insert-merge-copy';
	attach($s, $point);
	start($s, "SELECT bitbm25.test_insert_merge('$idx'::regclass)");
	parked($pid, $point, 'mem_consec: the cancelled statement');
	$q->("SELECT pg_cancel_backend($pid)");
	resume($point);
	like(finish($s), qr/57014/, 'mem_consec: the statement is cancelled');
	my ($l2, $m2, $r2) = $step->('the cancelled statement', $l1, $m1, 'interrupted');
	is($r2->{stopped_at}, 'copy', 'mem_consec: it stopped in the copy');
	# (3) errored at finish, in a DO block with EXCEPTION
	$s->query_safe('BEGIN');
	$s->query_safe("SET LOCAL bitbm25.test_error_at = 'finish'");
	$s->query_safe("DO \$\$ BEGIN PERFORM bitbm25.test_insert_merge('$idx'::regclass); EXCEPTION WHEN OTHERS THEN NULL; END \$\$");
	$s->query_safe('COMMIT');
	my ($l3, $m3, $r3) = $step->('the errored statement', $l2, $m2, 'errored');
	$s->quit;
}

# ---- planner_state_stops_growing (RC-I11) ----
# 50 attempts in one backend over a fixed index, each leaving a run over its budget and
# remembering it: the backend's live bytes after attempt 50 are within 16 KiB of those after
# attempt 10. That bounds what persists; it says nothing about the peak's accounting, which the
# obsolete-slots case shows. The manifest is the shaped one (2,400 free runs, 19 KB): a decode that
# was kept would grow by 19 KB an attempt.
if (want('mem_planner'))
{
	my $t = fixture(name => 'mp1', segments => 2);
	$q->("SELECT bitbm25.test_fragment_free('${t}_idx'::regclass, 800)") for 1 .. 3;
	my ($s) = warm_session($t, 6144);
	my $live = sub { row($s, 'SELECT live FROM bitbm25.measure_heap_scope(false)')->{live} };
	my %at;
	for my $k (1 .. 50)
	{
		$s->query_safe("SELECT bitbm25.test_insert_merge('${t}_idx'::regclass)");
		$at{$k} = $live->() if $k == 10 || $k == 50;
	}
	my $m = merges($s);
	is(join(' ', $m->{attempts}, $m->{left_over_budget}, $m->{merges}), '50 50 0', 'mem_planner: 50 attempts, each leaving the run over budget (remembered), none merging');
	cmp_ok($at{50}, '<=', $at{10} + 16384, "mem_planner: live bytes after attempt 50 ($at{50}) <= those after attempt 10 ($at{10}) + 16 KiB");
	$s->quit;
}

# ---- obsolete slots (RC-I11; I9): an attempt in a backend holding slots of segments merged away ----
# Backend B maps four segments with a query; a second session merges them away and adds two more; B's
# attempt prunes the four obsolete slots (their `metadata_bytes` M, read from measure_mappings) and
# tells its scope what that freed of what was live before it, so its base drops by M and the attempt is
# not credited for caches it merely found and freed: its peak is the same, within 1%, as the same
# attempt's in a fresh backend over the same state. With bitbm25.test_skip_pruned_credit = on the
# credit is skipped and the peak is lower than the fresh backend's by at least 0.9 x M, so the
# comparison can see a missing credit (I9's control). Each backend first runs a throwaway attempt
# elsewhere: what a backend keeps for good (its caches, its tables) is warmed in all three alike.
sub obsolete_table
{
	my ($t) = @_;
	$q->("CREATE TABLE $t (id serial, body text, doc jsonb) WITH ($tbl)");
	$q->("CREATE INDEX ${t}_idx ON $t USING bitbm25 (body, doc) WITH (max_mutable_segment_size = $LIMIT, max_merged_segment_size = 262144, pending_analyzed = false)");
	$q->("SELECT bitbm25.test_widen_paths('${t}_idx'::regclass, 300)");
	$next{$t} = 1;
}
sub obsolete_merge_away
{
	my ($t) = @_;
	my $all = chain_ids($t, 4);
	$q->("SELECT outcome FROM bitbm25.test_merge_run('${t}_idx'::regclass, ARRAY[$all]::int8[], false, 1::int8 << 30, 1::int8 << 32)");
	$q->(unit_sql($t)) for 1 .. 2;
	# the wide segments are over the least limit's cap: the cap of the attempt is a large one
	$q->("ALTER INDEX ${t}_idx SET (max_mutable_segment_size = 67108864)");
}
if (want('obsolete'))
{
	my $peak = sub
	{
		my ($s, $t) = @_;
		$s->query_safe("SELECT bitbm25.test_insert_merge('${t}_idx'::regclass)");
		my $l = last_merge($s);
		is($l->{outcome}, 'merged', "obsolete: $t: the attempt merges") or diag explain $l;
		return $l->{heap_peak};
	};
	# each backend's row goes in before the segments, so each segment holds the rows its twin's does;
	# each backend first runs a throwaway attempt on an index of its own: what a backend keeps for
	# good (its caches, its tables) is warmed in all three alike
	my $backend = sub
	{
		my ($t, $w) = @_;
		fixture(name => $w, segments => 3);
		obsolete_table($t);
		my ($s) = warm_session($t, 1048576);
		$s->query_safe("SELECT bitbm25.test_insert_merge('${w}_idx'::regclass)");
		$q->(unit_sql($t)) for 1 .. 4;
		return $s;
	};
	# the fresh backend
	my $f = $backend->('ob0', 'ow1');
	obsolete_merge_away('ob0');
	my $fresh = $peak->($f, 'ob0');
	# the backend that holds obsolete slots
	my $b = $backend->('ob1', 'ow2');
	$b->query_safe("SELECT bitbm25.test_search('ob1_idx'::regclass, 'w1', 1)");
	my $M = row($b, "SELECT metadata_bytes FROM bitbm25.measure_mappings('ob1_idx'::regclass)")->{metadata_bytes};
	cmp_ok($M, '>=', 1 << 20, "obsolete: the four slots B holds retain $M bytes of metadata");
	obsolete_merge_away('ob1');
	my $credited = $peak->($b, 'ob1');
	# the control: the same state with the credit skipped
	my $c = $backend->('ob2', 'ow3');
	$c->query_safe("SELECT bitbm25.test_search('ob2_idx'::regclass, 'w1', 1)");
	my $M2 = row($c, "SELECT metadata_bytes FROM bitbm25.measure_mappings('ob2_idx'::regclass)")->{metadata_bytes};
	obsolete_merge_away('ob2');
	$c->query_safe('SET bitbm25.test_skip_pruned_credit = on');
	my $skipped = $peak->($c, 'ob2');
	my $numbers = "fresh $fresh, credited $credited, skipped $skipped; the obsolete slots retain $M and $M2";
	cmp_ok(abs($credited - $fresh), '<=', $fresh / 100, "obsolete: the credited peak is the fresh backend's within 1% ($numbers)");
	cmp_ok($fresh - $skipped, '>=', $M2 * 9 / 10, 'obsolete: with the credit skipped the peak is lower than the fresh backend\'s by at least 0.9 x M');
	$_->quit for ($f, $b, $c);
}

# ---- the server-wide scratch meter (RC-I7; review finding 8's TAP half) ----
# Sessions s1 and s2 each park an inserter merge at -copy on two indexes; a third session reads
# measure_scratch_server(false): live = base + L1 + L2 within one page each, L read from each session's
# test_last_merge().output_bytes after wake (the copy reads the assembled file whole). A reset while
# both are parked leaves peak >= live. After s1 merges and s2 errors at `finish`, live returns to base.
# The control (I10; finding 8): a session with bitbm25.test_skip_scratch_attach = on runs a merging
# statement, so its merge writes scratch unattached, and the third session's read raises
# scratch-meter-incomplete WHILE that writer is still alive and parked (the miss is in the shared
# segment at once, not when the writer next attaches or exits), keeps raising after the writer's next
# statement, and does until a reset with nothing writing; a reset while another writer holds counted
# scratch raises and leaves the miss. A second variant ends the writer by disconnecting, a third a
# counted writer terminated while parked, whose bytes come back as it goes (its attempt unwinds in the
# held region; the exit callback that covers a backend dying with bytes held is not reachable from a test).
if (want('scratch'))
{
	my $point = 'bitbm25-insert-merge-copy';
	my $page = 8192;
	my $merging = sub { my ($t) = @_; fixture(name => $t, segments => 1); $q->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)"); return $t };
	# the third session: one reading, or the error that says the meter is incomplete
	my $read = sub { my ($reset) = @_; my ($ret, $out, $err) = $node->psql('postgres', 'SELECT live, peak FROM bitbm25.measure_scratch_server(' . ($reset ? 'true' : 'false') . ')'); return ($ret, $out, $err) };
	my $live = sub { my ($ret, $out, $err) = $read->(0); die "the meter raised: $err" if $ret; my ($l, $p) = split /\|/, $out; return ($l, $p) };
	my ($base) = $live->();
	is($base, 0, 'scratch: no scratch file is held at the start');
	my @t = map { $merging->("sc$_") } 1 .. 2;
	$q->("SELECT injection_points_attach('$point', 'wait')");    # for every backend: one name, two parked
	my ($s1, $p1) = session();
	my ($s2, $p2) = session();
	$s2->query_safe("SET bitbm25.test_error_at = 'finish'");
	start($s1, unit_sql($t[0]));
	start($s2, unit_sql($t[1]));
	parked($p1, $point, 'scratch: s1');
	parked($p2, $point, 'scratch: s2');
	my ($parked, $peak0) = $live->();
	my ($ret, $out, $err) = $read->(1);
	is($ret, 0, 'scratch: a reset while both are parked reads (nothing was missed)');
	my ($rl, $rp) = split /\|/, $out;
	cmp_ok($rp, '>=', $rl, "scratch: and leaves peak ($rp) >= live ($rl)");
	resume($point, 2);
	is(finish($s1), '', 'scratch: s1 merges');
	like(finish($s2), qr/ERROR/, 'scratch: s2 errors at finish');
	my ($l1, $l2) = map { last_merge($_)->{output_bytes} } ($s1, $s2);
	is(join(' ', map { last_merge($_)->{outcome} } ($s1, $s2)), 'merged errored', 'scratch: s1 merged, s2 errored');
	cmp_ok(abs($parked - ($base + $l1 + $l2)), '<=', 2 * $page, "scratch: at the park live ($parked) was base ($base) + L1 ($l1) + L2 ($l2) within one page each");
	ok(eventually("SELECT live = 0 FROM bitbm25.measure_scratch_server(false)"), 'scratch: after both ended, live returns to base');
	my ($after, $peak1) = $live->();
	cmp_ok($peak1, '>=', $parked, "scratch: and peak ($peak1) kept the parked pair's total");
	$_->quit for ($s1, $s2);
	# the control: an unattached writer, alive and parked
	for my $how ('statement', 'disconnect')
	{
		my $t = $merging->("scu_$how");
		$q->("SELECT injection_points_attach('$point', 'wait')");
		my ($u, $up) = session();
		$u->query_safe('SET bitbm25.test_skip_scratch_attach = on');
		start($u, unit_sql($t));
		parked($up, $point, "scratch: the unattached writer ($how)");
		my ($ret, $out, $err) = $read->(0);
		isnt($ret, 0, "scratch: $how: a third session's read fails while the unattached writer is alive and parked");
		like($err, qr/scratch-meter-incomplete/, "scratch: $how: with scratch-meter-incomplete");
		resume($point);
		if ($how eq 'statement')
		{
			is(finish($u), '', 'scratch: statement: the writer\'s statement completes');
			$u->query_safe('SELECT 1');    # a second statement: an entry point that attaches and reports its missed bytes
			like(($read->(0))[2], qr/scratch-meter-incomplete/, 'scratch: statement: the read raises after its next statement, and keeps raising');
			$u->quit;
		}
		else
		{
			finish($u);
			$u->quit;    # disconnects: its exit callback reports, with the same result
			like(($read->(0))[2], qr/scratch-meter-incomplete/, 'scratch: disconnect: the read raises after the writer left');
		}
		like(($read->(0))[2], qr/scratch-meter-incomplete/, "scratch: $how: and again: it keeps raising");
		# a reset while another writer holds counted scratch raises and leaves the miss; with nothing writing it clears it
		if ($how eq 'statement')
		{
			my $t2 = $merging->("scc_$how");
			$q->("SELECT injection_points_attach('$point', 'wait')");
			my ($c, $cp) = session();
			start($c, unit_sql($t2));
			parked($cp, $point, 'scratch: a counted writer holds scratch');
			like(($read->(1))[2], qr/scratch-meter-incomplete/, 'scratch: a reset while a counted writer holds scratch raises, and leaves the miss');
			like(($read->(0))[2], qr/scratch-meter-incomplete/, 'scratch: and the miss is still there');
			resume($point);
			finish($c);
			$c->quit;
		}
		my ($rret, $rout) = $read->(1);
		is($rret, 0, "scratch: $how: a reset with nothing writing clears the miss");
		my ($ret2) = $read->(0);
		is($ret2, 0, "scratch: $how: and the meter reads again");
	}
	# a counted writer terminated while parked gives its bytes back at its exit
	{
		my $t = $merging->('sct');
		$q->("SELECT injection_points_attach('$point', 'wait')");
		my ($k, $kp) = session();
		start($k, unit_sql($t));
		parked($kp, $point, 'scratch: the counted writer to terminate');
		my ($held) = $live->();
		cmp_ok($held, '>', 0, "scratch: it holds $held bytes");
		# the park is inside the attempt's held region: the termination takes effect when it wakes
		$q->("SELECT pg_terminate_backend($kp)");
		resume($point);
		ok(eventually("SELECT count(*) = 0 FROM pg_stat_activity WHERE pid = $kp"), 'scratch: the terminated writer has gone');
		ok(eventually("SELECT live = 0 FROM bitbm25.measure_scratch_server(false)"), 'scratch: and its bytes returned to base');
		eval { $k->quit };
	}
}

# ---- cold planning (I20) ----
# With 200 and then 2,000 segments, a fresh backend's attempt keeps maps <= 64 and probes <= 256, and
# its plan_ms is recorded at both sizes (the manifest walk grows linearly; the file maps do not).
# The sizes are the plan's; T52_COLD=200,1000 shortens a development run.
if (want('cold'))
{
	for my $n (split /,/, $ENV{T52_COLD} // '200,2000')
	{
		my $t = "cp$n";
		$q->("CREATE TABLE $t (id serial, body text) WITH ($tbl)");
		$q->("INSERT INTO $t (body) SELECT 'w' || (i % 100) || ' x' || i FROM generate_series(1, " . ($n * 6) . ') i');
		$q->("CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH (target_segment_count = $n, max_mutable_segment_size = $LIMIT, pending_analyzed = false)");
		# the build's target keeps merges from leaving fewer segments than it made: lower it, so the inserter has runs to plan
		$q->("ALTER INDEX ${t}_idx SET (target_segment_count = 1)");
		my $st = decode_json(state($t));
		cmp_ok($st->{segments}, '>=', $n * 0.8, "cold: $st->{segments} segments");
		my ($s) = warm_session($t, 1048576);
		my $l = attempt($s, $t);
		my $m = merges($s);
		cmp_ok($l->{maps}, '<=', 64, "cold: a fresh backend's attempt over $n segments maps $l->{maps} (<= 64)");
		cmp_ok($l->{probes}, '<=', 256, "cold: and probes $l->{probes} (<= 256)");
		cmp_ok($l->{maps}, '>', 0, 'cold: and mapped something');
		note("cold: $n segments: plan_ms=$m->{plan_ms}, maps=$l->{maps}, probes=$l->{probes}, outcome=$l->{outcome}");
		$s->quit;
	}
}

done_testing();
