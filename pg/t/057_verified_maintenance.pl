# Write-path Tasks 9 and 10 (R8, R31; reviews C13, C15, C18, I6, I13, I15): maintenance on the
# mappings it verified, across sessions.
#   (a) a competing destination: VACUUM's build of a missing cache file parks after its copy while
#       another session puts the wrong segment's bytes (a header-valid file) at its path; VACUUM
#       checksums what it finds, logs cache-file-mismatch and puts a verified file in its place,
#       so a fresh session answers exactly. Positive control: a valid copy is kept (same inode),
#       nothing logged.
#   (b) S1 kept live across two attempts (RC-I18): an inserter merge cancelled at
#       bitbm25-insert-merge-finished leaves its inputs in the manifest, and the next attempt, after
#       a query mapped S1 again, checksums it afresh (it is no longer the verified slot). Control:
#       without the query the verified slot serves it and nothing is checksummed.
#   (c) the rebuild race in a bulk delete: a damaged file found by the bulk delete's verification,
#       rebuilt under (a)'s schedule; the rows it keeps stay found, the deleted ones go.
#   (d) the inverse exclusion race: VACUUM's bulk delete released the structure lock (still holding
#       the merge lock) when an inserter that bypasses the merge lock merged the segment it read
#       away; its exclusion swap is refused atomically (G1 + 3, the refusal's claims published
#       unused), and the segments and exclusions are those the merge left (finding 20).
#   (e) retained mappings (C18): a writer-only session over many cycles of flushing merges and
#       VACUUMs in another keeps no slot of an obsolete segment; a reader's cursor keeps its own.
#   (f) a refused VACUUM merge: VACUUM's merge parks before its swap; a session bypassing the
#       merge lock merges the same segments first; VACUUM's swap is refused, one LOG line naming
#       its output, no cache file for that output, the winner's one file for its own, exact page
#       accounting, verify clean, and the winner's inputs' mappings dropped.
#   (g) retention: a table that keeps its newest rows, its index over VACUUM's budget; over many
#       VACUUMs the segments and the index's size stay bounded by the live rows.
# Every park is confirmed from pg_stat_activity.wait_event before the test acts on it.
# Development aids, unset in a full run: T57_CASES=a,b,c,d,e,f,g runs those cases only; T57_CYCLES=n is (e)'s cycles.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use JSON::PP;
use Time::HiRes qw(time usleep);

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

sub want { my $only = $ENV{T57_CASES} // ''; return $only eq '' || grep { $_ eq $_[0] } split /,/, $only }

# ---- helpers of (b), (d), (e) and (f): a merging index and sessions of their own

my %next;    # the next row id of each table made by merging_table
# One unit: 32 rows of 2,000 bytes of entropy text and a last row of 76,000, which together pass the
# flush limit (128 KiB) only with the last row. A statement of one unit flushes once, at its end,
# leaving the pending list empty, and each such segment is the same size.
sub unit_sql
{
	my ($t) = @_;
	my ($from, $to) = ($next{$t}, $next{$t} + 32);
	$next{$t} = $to + 1;
	return "INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN 76000 ELSE 2000 END) FROM generate_series($from, $to) i";
}

# a table `$t` whose index holds `$n` segments (one unit each, merging off while they are made), then
# merges on insert
sub merging_table
{
	my ($t, $n) = @_;
	$sql->("CREATE TABLE $t (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off); CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH (max_mutable_segment_size = 131072, pending_analyzed = false)");
	$next{$t} = 1;
	$sql->(unit_sql($t)) for 1 .. $n;
	is($sql->("SELECT bitbm25.segment_count('${t}_idx'::regclass)"), $n, "$t: $n segments, the pending list empty");
	$sql->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)");
}

# a session of its own, errors not fatal, with injection_points_set_local in force; and its pid
sub session
{
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->set_query_timer_restart();
	$s->query_safe('SELECT injection_points_set_local()');
	return ($s, $s->query_safe('SELECT pg_backend_pid()'));
}
# the statement starts and the call returns at once (it may park); `stmt_end` ends it, giving its stderr
sub start { my ($s, $q) = @_; $s->query_until(qr/started/, "\\echo started\n$q;\n") }
sub stmt_end
{
	my ($s) = @_;
	$s->query(q{SELECT 'finished'});
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}
sub attach { my ($s, @points) = @_; $s->query_safe("SELECT injection_points_attach('$_', 'wait')") for @points }

# backend `$pid` is parked at `$point` (its wait_event, seen within 30 s); a BAIL_OUT when never
sub parked
{
	my ($pid, $point, $what) = @_;
	my $until = time + 30;
	my $seen = 0;
	while (time < $until)
	{
		$seen = $sql->("SELECT count(*) FROM pg_stat_activity WHERE pid = $pid AND wait_event = '$point'") eq '1';
		last if $seen;
		usleep(5_000);
	}
	ok($seen, "$what: parked at $point (pg_stat_activity.wait_event)") or BAIL_OUT("$what: never parked at $point");
}

sub row { my ($s, $q) = @_; return decode_json($s->query_safe("SELECT row_to_json(r)::text FROM ($q) r")) }
sub last_merge { row($_[0], 'SELECT * FROM bitbm25.test_last_merge()') }
sub merges { row($_[0], 'SELECT * FROM bitbm25.backend_merges()') }
sub generation { $sql->("SELECT generation FROM bitbm25.measure_manifest_state('$_[0]_idx'::regclass)") }
# the manifest as `chain:exclusion:excluded` triples, oldest first
sub manifest { my ($t) = @_; $sql->("SELECT coalesce(string_agg(chain_id || ':' || coalesce(exclusion_id::text, '-') || ':' || excluded, ',' ORDER BY ord), '') FROM (SELECT *, row_number() OVER () ord FROM bitbm25.test_manifest('${t}_idx'::regclass)) m") }
sub mapping { my ($s, $t, $chain) = @_; return $s->query_safe("SELECT state || ',' || token FROM bitbm25.test_mapping_state('${t}_idx'::regclass, $chain)") }

# ---- (a) a competing destination
# each case on its own two segments: a cleanup VACUUM reads (and so rebuilds) only the files of a
# run it merges, just before merging it (the merged inputs' files stay until they are recycled)
for my $valid (0, 1)
{
	next unless want('a');
	my $case = $valid ? '(a) positive control' : '(a)';
	my $ta = "ta$valid";
	two_segments($ta);
	my ($s1) = files($ta);
	my $chain = chain_of($s1);
	my $whole = slurp_file($s1);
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
		# (by its bytes: VACUUM removes the wrong file before it makes the new one, which ext4 can give
		# the same inode)
		ok(slurp_file($s1) eq $whole, "$case: the verified file replaced it");
	}
	is($sql->("SELECT bitbm25.test_segments('${ta}_idx'::regclass)"), 1, "$case: the run was merged");
	is($count->($ta, 'x17'), $heap->($ta, 'x17'), "$case: a fresh session answers as the heap does");
	is($count->($ta, 'w3'), $heap->($ta, 'w3'), "$case: and for a term in every segment");
	$sql->("SELECT bitbm25.verify('${ta}_idx'::regclass)");
}

# ---- (b) S1 kept live across two attempts (C13, RC-I18)
# The first inserter merge over S1 is cancelled at -finished, so S1 stays in the manifest, and the
# cancel keeps the verified slot. A query maps S1 again (a new slot, unverified: a new token); the
# second attempt checksums it afresh and merges it. The control skips the query: the verified slot
# serves the second attempt and nothing is checksummed.
for my $evict (1, 0)
{
	next unless want('b');
	my $case = $evict ? '(b)' : '(b) control';
	my $t = "tb$evict";
	merging_table($t, 3);
	my ($s, $pid) = session();
	attach($s, 'bitbm25-insert-merge-finished');
	start($s, unit_sql($t));
	parked($pid, 'bitbm25-insert-merge-finished', $case);
	$sql->("SELECT pg_cancel_backend($pid)");
	$resume->('bitbm25-insert-merge-finished');
	like(stmt_end($s), qr/ERROR:  canceling statement due to user request/, "$case: the first attempt's statement is cancelled");
	my $l1 = last_merge($s);
	is($l1->{outcome}, 'interrupted', "$case: the first attempt ended interrupted, at its -finished park");
	my @in1 = split /,/, $l1->{inputs};
	my $s1 = $in1[0];
	ok(defined $s1 && scalar(grep { (split /:/)[0] == $s1 } split /,/, manifest($t)), "$case: S1 (chain " . ($s1 // '?') . ") is still in the manifest");
	my ($state1, $token1) = split /,/, mapping($s, $t, $s1);
	is($state1, 'verified', "$case: the cancelled attempt left S1's slot verified");
	if ($evict)
	{
		$s->query_safe("SELECT bitbm25.test_forget_slots('${t}_idx'::regclass)");
		$s->query_safe("SELECT count(*) FROM $t WHERE body ==> 'zzzzzzzz'");    # maps every segment of the index
		my ($state2, $token2) = split /,/, mapping($s, $t, $s1);
		is($state2, 'unverified', "$case: a query mapped S1 again, unverified");
		isnt($token2, $token1, "$case: in a new slot (a new token)");
	}
	$s->query_safe(unit_sql($t));
	my $l2 = last_merge($s);
	is($l2->{outcome}, 'merged', "$case: the second attempt merged");
	ok(scalar(grep { $_ == $s1 } split /,/, $l2->{inputs}), "$case: its inputs contain S1 ($l2->{inputs})");
	my $checked = scalar(grep { $_ == $s1 } split /,/, $l2->{checksummed});
	if ($evict) { is($checked, 1, "$case: and it checksummed S1 afresh ($l2->{checksummed})") }
	else { is($checked, 0, "$case: it did not checksum S1: the verified slot serves it (checksummed: '$l2->{checksummed}')") }
	$sql->("SELECT bitbm25.verify('${t}_idx'::regclass)");
	$s->quit;
}

# ---- (c) the rebuild race in a bulk delete
if (want('c'))
{
	two_segments('tc');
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

# ---- (d) the inverse exclusion race (I15, finding 20)
# VACUUM's bulk delete releases the structure lock at bitbm25-bulkdelete-unlocked, still holding the
# merge lock; an inserter that bypasses the merge lock merges S1 away meanwhile (its statement's flush
# is the generation's G1 + 1 and its merge G1 + 2). VACUUM retakes the lock and its exclusion swap is
# refused atomically: it publishes its claims unused (G1 + 3) and leaves the segments and exclusions
# as the merge left them.
if (want('d'))
{
	merging_table('td', 3);
	my $idx = 'td_idx';
	my $s1id = (split /:/, (split /,/, manifest('td'))[-1])[0];     # the newest segment, whose rows die
	my ($lo, $hi) = (2 * 33 + 1, 2 * 33 + 32);
	$sql->("DELETE FROM td WHERE id BETWEEN $lo AND $hi");
	my ($s1) = session();
	my ($s2, $p2) = session();
	$s1->query_safe('SET bitbm25.test_skip_merge_lock = on');
	$s2->query_safe('SET bitbm25.test_unlock_before_exclusion_swap = on');
	attach($s2, 'bitbm25-bulkdelete-unlocked');
	my $g1 = generation('td');
	start($s2, 'VACUUM (INDEX_CLEANUP on) td');
	parked($p2, 'bitbm25-bulkdelete-unlocked', '(d) VACUUM');
	is(generation('td'), $g1, '(d) VACUUM has published nothing yet');
	$s1->query_safe(unit_sql('td'));
	is(merges($s1)->{merges}, 1, '(d) the inserter merged');
	is(generation('td'), $g1 + 2, '(d) its flush and its merge are published: generation G1 + 2');
	is(scalar(grep { (split /:/)[0] == $s1id } split /,/, manifest('td')), 0, "(d) S1 (chain $s1id) is gone from the manifest");
	my $m2 = manifest('td');
	$resume->('bitbm25-bulkdelete-unlocked');
	like(stmt_end($s2), qr/ERROR:  bitbm25 index td_idx: the exclusions of this bulk delete were refused: a segment or its exclusion changed while they were written/, '(d) VACUUM fails with exclusions-refused');
	is(generation('td'), $g1 + 3, '(d) the refused exclusion swap published its claims unused: G1 + 3');
	is(manifest('td'), $m2, "(d) the segment and exclusion identities are those at G1 + 2");
	is($sql->("SELECT unaccounted FROM bitbm25.test_page_accounting('$idx'::regclass)"), '0', '(d) every page accounted for');
	$sql->('VACUUM (INDEX_CLEANUP on) td');
	is($sql->("SELECT sum(rows - excluded) FROM bitbm25.test_manifest('$idx'::regclass)"), 33 * 3 + 33 - 32, '(d) a normal VACUUM then leaves the merged output without the 32 rows');
	# a word of a surviving row and one of a deleted row, each from the row's own text
	my ($kept, $gone) = map { $sql->("SELECT w FROM regexp_split_to_table(bitbm25.test_entropy_text($_, 2000), ' ') w WHERE length(w) >= 5 LIMIT 1") } (1, $lo);
	cmp_ok($count->('td', $kept), '>=', 1, "(d) and the index answers: a surviving row's word ($kept) matches");
	is($count->('td', $kept), $heap->('td', $kept), '(d) as many rows as the heap holds');
	is($count->('td', $gone), $heap->('td', $gone), "(d) and a deleted row's word ($gone) as the heap does");
	$sql->("SELECT bitbm25.verify('$idx'::regclass)");
	$_->quit for ($s1, $s2);
}

# ---- (e) retained mappings (C18)
# A writer-only session (a pooled connection that only inserts) and another that deletes and VACUUMs,
# the index merging down to one segment (target_segment_count = 1): on odd cycles the writer's budget
# (6 MB) lets its attempt examine, map and checksum the newest run but leaves it over budget, and
# VACUUM, in the other session, then merges that run away; on even cycles the writer merges (64 MB).
# VACUUM runs at the session's 64 MB: its merges are admitted as the inserter's are (Task 10 fix 5,
# E2), the whole index's merge stops fitting it a few dozen cycles in, and a run whose merge doesn't
# fit is merged in parts that do (Task 10 fix 6, F2). The case allows 10 segments after any VACUUM.
# After each of the writer's attempts, its mappings hold no obsolete segment of the index: slots at
# most its live segments and exclusions (pruning drops what the manifest no longer holds), none of
# them a mapping of a file unlinked since. A reader's cursor over a part, open for the first ten
# cycles, keeps its own mapping meanwhile.
if (want('e'))
{
	my $cycles = $ENV{T57_CYCLES} // 200;
	merging_table('te', 3);
	my $idx = 'te_idx';
	$sql->("ALTER INDEX $idx SET (target_segment_count = 1)");
	my ($w) = session();
	my ($r) = session();
	# a word the rows hold (of row 50, which the cycles' deletes reach only after the reader's ten)
	my $word = $sql->("SELECT w FROM regexp_split_to_table(bitbm25.test_entropy_text(50, 2000), ' ') w WHERE length(w) >= 5 LIMIT 1");
	$r->query_safe("BEGIN ISOLATION LEVEL REPEATABLE READ");
	my $n0 = $r->query_safe("SELECT count(*) FROM (SELECT id FROM te WHERE body ==> '$word') x");
	cmp_ok($n0, '>=', 1, "(e) the reader's word ($word) matches $n0 rows");
	$r->query_safe("DECLARE c CURSOR FOR SELECT id FROM te WHERE body ==> '$word'");
	$r->query_safe("FETCH 1 FROM c");
	my $reader0 = $r->query_safe("SELECT slots FROM bitbm25.measure_mappings('$idx'::regclass)");
	cmp_ok($reader0, '>=', 1, "(e) the reader's cursor holds $reader0 mappings");
	my ($worst, $maxslots, $unlinked, $examined, $most) = (0, 0, 0, 0, 0);
	for my $cycle (1 .. $cycles)
	{
		$w->query_safe("SET maintenance_work_mem = '" . ($cycle % 2 ? '6MB' : '64MB') . "'");
		my $m0 = merges($w);
		$w->query_safe(unit_sql('te'));
		my $m1 = merges($w);
		$examined++ if $m1->{left_over_budget} > $m0->{left_over_budget};
		my ($slots, $unl) = split /,/, $w->query_safe("SELECT slots || ',' || unlinked FROM bitbm25.measure_mappings('$idx'::regclass)");
		my $live = $sql->("SELECT count(*) + count(exclusion_id) FROM bitbm25.test_manifest('$idx'::regclass)");
		$worst = $slots - $live if $slots - $live > $worst;
		$maxslots = $slots if $slots > $maxslots;
		$unlinked += $unl;
		$sql->("DELETE FROM te WHERE id IN (SELECT id FROM te ORDER BY id LIMIT 4)");
		$sql->('VACUUM te');
		my $left = $sql->("SELECT count(*) FROM bitbm25.test_manifest('$idx'::regclass)");
		$most = $left if $left > $most;
		if ($cycle == 10)
		{
			cmp_ok($r->query_safe("SELECT slots FROM bitbm25.measure_mappings('$idx'::regclass)"), '>=', $reader0, "(e) the reader's mappings are still there after ten cycles of merges: a cursor keeps its own");
			is($r->query_safe("SELECT count(*) FROM (SELECT id FROM te WHERE body ==> '$word') x"), $n0, "(e) and the reader's query still answers for its snapshot ($n0 rows)");
			$r->query_safe('CLOSE c; COMMIT');
			$r->quit;    # now: its timer runs on while it idles and quit checks it, and the cycles left can outlast it
		}
	}
	is($worst, 0, "(e) after each of the writer's $cycles attempts its slots are within the index's live segments and exclusions (the most it held: $maxslots)");
	is($unlinked, 0, '(e) and none of its mappings was of an unlinked file');
	cmp_ok($most, '<=', 10, "(e) VACUUM merged the runs away: at most $most segments after any VACUUM");
	cmp_ok($examined, '>=', int($cycles / 4), "(e) on the odd cycles the attempt mostly examined its run and left it over budget ($examined of " . int($cycles / 2) . ' times)');
	is(merges($w)->{attempts}, $cycles, '(e) one attempt per cycle');
	cmp_ok(merges($w)->{merges}, '>', 0, '(e) the even ones merged');
	$sql->("SELECT bitbm25.verify('$idx'::regclass)");
	$w->quit;
}

# ---- (f) a refused VACUUM merge (Task 9's case, tightened; RC-I18)
# VACUUM's merge parks before its swap; another session that bypasses the merge lock merges the same
# segments first. VACUUM's swap is refused: one LOG line, which names the output it wrote
# (`output=`), no cache file for that chain id (its draft goes with the refusal), and the winner's
# one new file, named for the surviving segment. The winner's inputs' slots are dropped by its
# publication, and a query maps the output (the control that the check can see a slot).
if (want('f'))
{
	two_segments('tf');
	my %before = map { chain_of($_) => 1 } files('tf');
	my @inputs = split /\n/, $sql->("SELECT chain_id FROM bitbm25.test_manifest('tf_idx'::regclass) ORDER BY chain_id");
	my ($win) = session();
	$win->query_safe('SET bitbm25.test_skip_merge_lock = on');
	map { is((split /,/, mapping($win, 'tf', $_))[0], 'absent', "(f) the winner has no slot for input $_ yet") } @inputs;
	my $log = -s $node->logfile;
	my $vac = parked_vacuum('tf', 'bitbm25-vacuum-merge-before-swap');
	my $out = $win->query_safe("SELECT outcome FROM bitbm25.test_merge_run('tf_idx'::regclass, ARRAY[" . join(',', @inputs) . "]::int8[], false, 1::int8 << 40, 1::int8 << 32)");
	is($out, 'merged', '(f) the competing session merged first');
	map { is((split /,/, mapping($win, 'tf', $_))[0], 'absent', "(f) the winner's slot for input $_ is absent after its publication") } @inputs;
	$resume->('bitbm25-vacuum-merge-before-swap');
	finish($vac);
	my $text = slurp_file($node->logfile, $log);
	ok($text =~ /a merge's swap was refused/, '(f) VACUUM logs its refused swap');
	my ($refused) = $text =~ /a merge's swap was refused[^\n]*output=(\d+)/;
	ok(defined $refused, '(f) the line names the output VACUUM wrote' . (defined $refused ? " (chain $refused)" : ''));
	is($sql->("SELECT bitbm25.test_segments('tf_idx'::regclass)"), '1', '(f) the competing merge\'s output alone is in the manifest');
	my ($survivor) = split /\n/, $sql->("SELECT chain_id FROM bitbm25.test_manifest('tf_idx'::regclass)");
	my @new = grep { !$before{chain_of($_)} } files('tf');
	is(scalar(@new), 1, '(f) exactly one new cache file') or diag("@new");
	is(chain_of($new[0] // ''), $survivor, "(f) its chain id is the surviving segment's ($survivor)");
	is(scalar(grep { defined $refused && chain_of($_) == $refused } files('tf')), 0, '(f) and no file stays for the refused output');
	is($sql->("SELECT unaccounted FROM bitbm25.test_page_accounting('tf_idx'::regclass)"), '0', '(f) every page accounted for: the refused claims are free');
	is(mapping($win, 'tf', $survivor) =~ /^absent/ ? 'absent' : 'mapped', 'absent', '(f) the winner has not mapped the output yet');
	is($win->query_safe("SELECT count(*) FROM tf WHERE body ==> 'w5'"), $heap->('tf', 'w5'), '(f) a query in the winner answers as the heap does');
	isnt((split /,/, mapping($win, 'tf', $survivor))[0], 'absent', '(f) and maps the output (the remapping control)');
	is($count->('tf', 'w5'), $heap->('tf', 'w5'), '(f) the index answers as the heap does');
	$sql->("SELECT bitbm25.verify('tf_idx'::regclass)");
	$sql->('VACUUM tf');
	is($count->('tf', 'x2500'), '1', '(f) a later VACUUM leaves it exact');
	$win->quit;
}

# ---- (g) retention (Task 10 fix 7, review finding 3)
# Each cycle inserts a batch of rows, deletes as many of the oldest and VACUUMs, at a budget between
# what the rewrite of one batch's segment needs and what a merge of two needs. The deletes cut a
# segment in half, so at each VACUUM one segment has no live row left and the next is half dead:
# the first is dropped and the second rewritten, though the index's whole run never fits. The index
# holds the live rows' segments and nothing of the deleted ones, whatever was ever inserted.
if (want('g'))
{
	my ($rows, $keep, $cycles) = (4000, 6, 40);
	my $idx = 'tg_idx';
	$sql->("CREATE TABLE tg (id int, body text) WITH (autovacuum_enabled = off, vacuum_index_cleanup = on); CREATE INDEX $idx ON tg USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864)");
	my $batch = sub { my ($n) = @_; $sql->("INSERT INTO tg SELECT i, 'x' || i || ' y' || i * 7 || ' z' || i * 13 || ' common' FROM generate_series($n * $rows + 1, ($n + 1) * $rows) i") };
	my $segments = sub { $sql->("SELECT count(*) FROM bitbm25.test_manifest('$idx'::regclass)") };
	for my $n (0 .. $keep - 1)
	{
		$batch->($n);
		$sql->("SET maintenance_work_mem = '64kB'; VACUUM tg");    # flushed, nothing merged
	}
	is($segments->(), $keep, "(g) $keep segments of $rows rows each");
	my ($one, $two) = map { $sql->("SELECT bitbm25.test_prepare_run('$idx'::regclass, (SELECT array_agg(chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('$idx'::regclass) ORDER BY chain_id LIMIT $_) x))") } (1, 2);
	my $kb = 4096 + int((3 * $one + $two) / 4 / 1024);
	my ($most, @size) = (0);
	for my $cycle (1 .. $cycles)
	{
		$batch->($keep - 1 + $cycle);
		$sql->("DELETE FROM tg WHERE id <= $cycle * $rows - $rows / 2");
		$sql->("SET maintenance_work_mem = '${kb}kB'; VACUUM tg");
		my $left = $segments->();
		$most = $left if $left > $most;
		push @size, $sql->("SELECT pg_relation_size('$idx')");
	}
	cmp_ok($most, '<=', $keep + 1, "(g) at most $most segments after any of $cycles VACUUMs at $kb kB, for $keep batches of live rows (a merge of one estimated at $one bytes, of two at $two)");
	cmp_ok($size[-1], '<=', 1.25 * $size[9], "(g) the index is $size[-1] bytes after $cycles VACUUMs, $size[9] after 10");
	is($count->('tg', 'common'), $heap->('tg', 'common'), '(g) and answers as the heap does');
	$sql->("SELECT bitbm25.verify('$idx'::regclass)");
}

done_testing();
