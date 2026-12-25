# A crash at every point where pages are claimed, written or published (spec "WAL": allocation is
# claimed before it is written). After recovery the index answers exactly for the committed rows
# and passes verify; one VACUUM later, every page is accounted for: in the index's structures,
# free, retired, or still claimed — none lost.
# Write-path Task 10 adds the inserter's merge and a private claim to what is crashed (the cases
# after the loop below): at the merge's claim, between its holds, with the manifest written and the
# metapage not, and after the swap, each with the claim's record made durable first or not, and by
# stop('immediate') or by killing the writer's backend; the recovered pages are compared with the WAL
# records the trace logged (test_page_map, review finding 10). T10_CASES=<regex on a case's label>
# runs the matching cases only (a development aid: a full run has no setting).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('crash');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nbitbm25.trace_swaps = on\nrestart_after_crash = on");
$node->start;
my $sql = sub { $node->safe_psql('postgres', $_[0]) };
# The queries an equality check reads (M9): one that matches every row of `$t`, any of each row's
# first word, and the table's five commonest words, which rank the most rows. Read with scores, a
# row the index lost, or holds under another id, is a hit one side lacks. Run by `$run` (a
# session's, for its snapshot) or on a new connection.
sub checked
{
	my ($t, $run) = @_;
	$run //= $sql;
	return split /\n/, $run->("SELECT (SELECT '[' || string_agg(DISTINCT split_part(body, ' ', 1), ' ') || ']' FROM $t) UNION ALL (SELECT w FROM $t, regexp_split_to_table(body, ' ') w WHERE w <> '' GROUP BY w ORDER BY count(DISTINCT id) DESC, w LIMIT 5)");
}
sub tin_array { 'ARRAY[' . join(',', map { "'$_'" } @_) . ']' }
# '' when index `$idx` answers each query as the heap does (test_check: its rows, and the top ten's
# scores), else what differs
sub exact_all { my ($idx, $run, @queries) = @_; $run //= $sql; return join('; ', grep { $_ ne 'ok' } map { $run->("SELECT bitbm25.test_check('$idx'::regclass, '$_')") } @queries) }
$sql->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points; CREATE TABLE wal_flush (x int);});
my $rows = q{g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300)};
my @queries = ('a1', 'a2 b3', 'a0 OR c7', 'big', 'c250 OR c251');

# name of the point => [what is true before, the operation that reaches the point]
my $long = q{repeat('big ', 40000)};    # 160 kB: over the flush limit, and longer than a page
my @cases = (
	['bitbm25-flush-after-claim', "INSERT INTO t SELECT $rows FROM generate_series(1001, 1200) g", "INSERT INTO t VALUES (0, $long)"],
	['bitbm25-flush-after-write', "INSERT INTO t SELECT $rows FROM generate_series(1001, 1200) g", "INSERT INTO t VALUES (0, $long)"],
	['bitbm25-overflow-after-write', "INSERT INTO t VALUES (-1, $long)", "INSERT INTO t VALUES (0, $long)"],
	['bitbm25-merge-after-write', "INSERT INTO t SELECT $rows FROM generate_series(1001, 2500) g", 'VACUUM t'],
	['bitbm25-merge-before-swap', "INSERT INTO t SELECT $rows FROM generate_series(1001, 2500) g", 'VACUUM t'],
	['bitbm25-schema-after-write', '', "SELECT bitbm25.test_republish('t_idx'::regclass)"],
	['bitbm25-schema-after-swap', '', "SELECT bitbm25.test_republish('t_idx'::regclass)"],
	['bitbm25-bulkdelete-before-swap', "INSERT INTO t SELECT $rows FROM generate_series(1001, 1200) g; DELETE FROM t WHERE id % 3 = 0", 'VACUUM t'],
);
sub check {
	my ($label) = @_;
	my $bad = join('; ', grep { $_ ne 'ok' } map { $sql->("SELECT bitbm25.test_check('t_idx'::regclass, '$_')") } @queries);
	is($bad, '', "$label: results are exact");
	$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
}
# Each crash twice: with the writer's claim made durable first (another transaction's commit
# flushes the WAL that holds it), and at once, when the claim's own WAL record may be lost too.
for my $case (map { [@$_, 1], [@$_, 0] } @cases) {
	my ($name, $before, $operation, $durable) = @$case;
	my $point = $name;
	$name .= $durable ? ', claim durable' : ', at once';
	$sql->(qq{
		DROP TABLE IF EXISTS t;
		CREATE TABLE t (id int, body text);
		INSERT INTO t SELECT $rows FROM generate_series(1, 1000) g;
		CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
		@{[ $before ? "$before;" : '' ]}
	});
	my $committed = $sql->(q{SELECT count(*) FROM t});
	my $session = $node->background_psql('postgres');
	$session->query_safe("SELECT injection_points_attach('$point', 'wait')");
	$session->query_until(qr/go/, "\\echo go\n$operation;\n");
	$node->wait_for_event('client backend', $point);
	$sql->('INSERT INTO wal_flush VALUES (1)') if $durable;
	$node->stop('immediate');
	eval { $session->quit };
	$node->start;

	is($sql->(q{SELECT count(*) FROM t}), $committed, "$name: the table holds its committed rows");
	check("$name, after recovery");
	# (after a swap the claim is published: nothing is in flight)
	cmp_ok($sql->(q{SELECT in_flight FROM bitbm25.test_page_accounting('t_idx'::regclass)}), '>', 0, "$name: the crashed writer's claim is on record") if $durable && $point !~ /after-swap/;
	$sql->(q{VACUUM t;});
	my ($reachable, $free, $retired, $flying, $lost) = split /\|/, $sql->(q{SELECT * FROM bitbm25.test_page_accounting('t_idx'::regclass)});
	is($lost, '0', "$name: after one VACUUM no page is unaccounted ($reachable in use, $free free, $retired retired, $flying claimed)");
	is($flying, '0', "$name: and the crashed writer's claim is freed");
	$sql->(qq{INSERT INTO t SELECT $rows FROM generate_series(5001, 5300) g; DELETE FROM t WHERE id % 7 = 0; VACUUM t;});
	check("$name, after more work");
	is($sql->(q{SELECT unaccounted FROM bitbm25.test_page_accounting('t_idx'::regclass)}), '0', "$name: and still none");
}


# ---------------------------------------------------------------------------------------------
# Write-path Task 10 (spec §4.3 and §7; plan I7, I12, I15; review finding 10): the inserter's merge
# and a private claim, crashed at each point where pages are claimed, extended or published. A case
# is a crash point; whether the claim's record was made durable before the crash (another
# transaction's commit flushes the WAL that holds it) or the crash came at once; and how the server
# died: stop('immediate'), or the writer's backend killed with SIGKILL and the postmaster's own
# restart.
#
# What is compared with what (finding 10). LOGICAL OWNERSHIP, block by block, is compared with the
# WAL records the trace logged after a barrier at which the statement's flush was made durable: a
# record ending at or before F, the WAL flush position read at the crash point, must be present; one
# ending after it is present whole or absent; the records present are a prefix of the WAL; a present
# swap shows the inputs retired under their chain ids and the old manifest under chain id 0
# (against the barrier's post-flush snapshot, so the flush's own retirements are not the swap's); a
# recorded unpublished claim is in flight until the first VACUUM frees it; and no block changes state
# unless a record judged present explains it. PHYSICAL LENGTH is judged by a rule of its own:
# [meta.blocks, file length), blocks a crash left extended and unrecorded, are spare, referenced by
# nothing, and the next claim takes them before it extends the file again. test_page_map is read
# with every writer parked or dead (a snapshot of one moment).
my $UNIT_OF = { 128 => [131072, 32, 76_000], 256 => [262144, 64, 152_000] };    # limit, rows of 2,000 bytes, the last row's bytes: a unit flushes once, at its end
my %next_seed;
sub unit_sql
{
	my ($t, $k) = @_;
	my (undef, $n, $big) = @{ $UNIT_OF->{$k} };
	my ($from, $to) = ($next_seed{$t}, $next_seed{$t} + $n);
	$next_seed{$t} = $to + 1;
	return "INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN $big ELSE 2000 END) FROM generate_series($from, $to) i";
}
sub expand { map { /^(\d+)-(\d+)$/ ? ($1 .. $2) : length($_) ? $_ : () } split /,/, $_[0] }
sub kv { my ($line, $key) = @_; return $line =~ /(?:^|\s)\Q$key\E=(\S+)/ ? $1 : undef }
sub lsn_le { my ($a, $b) = @_; return $sql->("SELECT '$a'::pg_lsn <= '$b'::pg_lsn") eq 't' }

# table t with three segments of one size and nothing pending; with `free`, its two oldest merged by
# hand and their pages recycled (free runs for the next claims), and, with `leave`, all but about
# that many free pages claimed away by a transaction that has ended
sub fixture
{
	my ($k, %o) = @_;
	$sql->('DROP TABLE IF EXISTS t');
	$sql->("CREATE TABLE t (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off); CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (max_mutable_segment_size = $UNIT_OF->{$k}[0], pending_analyzed = false)");
	$next_seed{t} = 1;
	$sql->(unit_sql('t', $k)) for 1 .. 3;
	return unless $o{free};
	my $ids = $sql->("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM (SELECT chain_id FROM bitbm25.test_manifest('t_idx'::regclass) ORDER BY chain_id LIMIT 2) s");
	die 'fixture: the hand merge did not merge' unless $sql->("SELECT outcome FROM bitbm25.test_merge_run('t_idx'::regclass, ARRAY[$ids]::int8[], false, 1::int8 << 30, 1::int8 << 32)") eq 'merged';
	$sql->(q{SELECT bitbm25.test_recycle('t_idx'::regclass)});
	if (defined $o{leave})
	{
		my $free = $sql->(q{SELECT count(*) FROM bitbm25.test_page_map('t_idx'::regclass) WHERE state = 'free'});
		$sql->("SELECT bitbm25.test_claim_private('t_idx'::regclass, " . ($free - $o{leave}) . ')') if $free > $o{leave};
	}
}
# a background psql with injection_points_set_local in force, and its backend's pid
sub session
{
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->query_safe('SELECT injection_points_set_local()');
	return ($s, $s->query_safe('SELECT pg_backend_pid()'));
}
sub parked
{
	my ($pid, $point, $what) = @_;
	my $ok = $node->poll_query_until('postgres', "SELECT count(*) = 1 FROM pg_stat_activity WHERE pid = $pid AND wait_event = '$point'");
	ok($ok, "$what: parked at $point (pg_stat_activity.wait_event)") or BAIL_OUT("$what: never parked at $point");
}
sub wake { my ($point) = @_; $sql->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')") }
# test_page_map as one snapshot: block => 'state|chain'
sub page_map
{
	return { map { split /\|/, $_, 2 } split /\n/, $sql->(q{SELECT block || '|' || state || '|' || chain_id FROM bitbm25.test_page_map('t_idx'::regclass) ORDER BY block}) };
}
sub blocks_in { my ($m, $re) = @_; return sort { $a <=> $b } grep { $m->{$_} =~ $re } keys %$m }
sub count_in { my @b = blocks_in(@_); return scalar(@b) }
sub file_blocks { $sql->(q{SELECT pg_relation_size('t_idx') / 8192}) }
sub meta_blocks { $sql->(q{SELECT bitbm25.test_blocks('t_idx'::regclass)}) }
sub chain_ids { split /,/, $sql->(q{SELECT coalesce(string_agg(chain_id::text, ',' ORDER BY chain_id), '') FROM bitbm25.test_manifest('t_idx'::regclass)}) }
sub manifest_pages { return { map { split /\|/ } split /\n/, $sql->(q{SELECT chain_id || '|' || pages FROM bitbm25.test_manifest('t_idx'::regclass)}) } }
# the records of a case, in WAL order: [name, end LSN, pages] (the trace's lines of this index since byte `$from`; the flush's own swap, kind=flush, is no record of the case)
sub records
{
	my ($oid, $from, $from_merge) = @_;
	my @r;
	my $started = 0;
	for my $line (split /\n/, slurp_file($node->logfile, $from))
	{
		next unless $line =~ /bitbm25 (?:swap|claim|manifest claim|insert merge): index=$oid\b/;
		# a merge's records follow its selected line (what came before is the statement's flush)
		if ($line =~ /phase=selected/) { $started = 1; @r = (); next }
		next if !$started && $from_merge;
		if ($line =~ /bitbm25 claim: index=$oid hold=(\d+) pages=(\S*) lsn=(\S+)/) { push @r, ["hold $1", $3, [expand($2)]] }
		elsif ($line =~ /bitbm25 claim: index=$oid owner=(\d+) pages=(\S*) lsn=(\S+)/) { push @r, ['private claim', $3, [expand($2)]] }
		elsif ($line =~ /phase=claim pages=(\S*) .*claim_lsn=(\S+)/) { push @r, ['merge claim', $2, [expand($1)]] }
		elsif ($line =~ /bitbm25 manifest claim: index=$oid .* pages=(\S*) .*lsn=(\S+)/) { push @r, ['manifest claim', $2, [expand($1)]] }
		elsif ($line =~ /bitbm25 swap: .* kind=merge /) { push @r, ['merge swap', kv($line, 'lsn'), []] }
	}
	return @r;
}
# how many of `@pages` are in use in the map `$m`: in a state a free or spare block, or one beyond the map, is not in
sub taken { my ($m, @pages) = @_; return scalar(grep { !/^(free|spare|none)\|/ } map { $m->{$_} // 'none|0' } @pages) }

sub crash_case
{
	my ($c) = @_;
	my $label = "$c->{name}, " . ($c->{durable} ? 'claim durable' : 'at once') . ", $c->{how}";
	# T10_CASES=<regex on the label> runs the matching cases only (a development aid)
	return if defined $ENV{T10_CASES} && $label !~ /$ENV{T10_CASES}/;
	fixture($c->{k}, free => $c->{free}, leave => $c->{leave});
	my $oid = $sql->(q{SELECT 't_idx'::regclass::oid});
	my $committed = $sql->('SELECT count(*) FROM t');
	my $filepath = $sql->(q{SELECT pg_relation_filepath('t_idx')});
	$sql->('ALTER INDEX t_idx SET (merge_on_insert = true)') unless $c->{private};
	my ($s, $pid) = session();
	$s->query_safe("SELECT injection_points_attach('$_', 'wait')") for grep { defined } ($c->{barrier}, $c->{point});
	my $log0 = -s $node->logfile;
	if ($c->{private}) { $s->query_safe('BEGIN') }
	else { $s->query_until(qr/started/, "\\echo started\n" . unit_sql('t', $c->{k}) . ";\n") }
	parked($pid, $c->{barrier}, $label) if $c->{barrier};

	# ---- captured before the case's records: the statement's flush made durable (a commit of
	# another transaction), then every block's state, the free runs, the claims in flight and the manifest ----
	$sql->('INSERT INTO wal_flush VALUES (0)');
	my %cap = (map => page_map(), free_pages => $sql->(q{SELECT bitbm25.test_free_pages('t_idx'::regclass)}), ids => [chain_ids()], file => file_blocks(), meta => meta_blocks(),
		bytes => $sql->(q{SELECT pg_relation_size('t_idx')}), manifest => manifest_pages());
	my @inputs;
	if ($c->{barrier})
	{
		my ($sel) = slurp_file($node->logfile, $log0) =~ /bitbm25 insert merge: index=$oid phase=selected inputs=([\d,]+)/;
		die "$label: no selected line in the trace" unless $sel;
		@inputs = split /,/, $sel;
	}
	my %input_pages = map { $_ => [expand($cap{manifest}{$_} // '')] } @inputs;
	my @old_manifest = blocks_in($cap{map}, qr/^live:manifest\|/);
	my @free_s0 = blocks_in($cap{map}, qr/^free\|/);
	if ($c->{private})
	{
		my $pages = $s->query_safe("SELECT bitbm25.test_claim_private('t_idx'::regclass, 40)");
		is(scalar(split /,/, $pages), 40, "$label: a claim of 40 pages, none of them ever written");
	}
	else
	{
		wake($c->{barrier});
		parked($pid, $c->{point}, $label);
	}
	my @records = records($oid, $log0, !$c->{private});
	# the swap's own trace line follows -after-swap: the park's WAL insert position bounds the end of its record from above, so
	# a record that ends at or before F is certain to be present when that position is (and no other case writes WAL here)
	push @records, ['merge swap', $sql->('SELECT pg_current_wal_insert_lsn()'), []] if $c->{point} && $c->{point} =~ /after-swap/;
	ok(scalar(@records), "$label: the trace has the case's records: " . join(', ', map { "$_->[0] ends $_->[1]" . (@{ $_->[2] } ? ' (' . scalar(@{ $_->[2] }) . ' pages)' : '') } @records));
	$sql->('INSERT INTO wal_flush VALUES (1)') if $c->{durable};
	my $F = $sql->('SELECT pg_current_wal_flush_lsn()');
	ok((grep { lsn_le($_->[1], $F) } @records) == @records, "$label: every record ends at or before F ($F) once a commit flushed the WAL") if $c->{durable};

	# ---- the crash ----
	if ($c->{how} =~ /^immediate/)
	{
		$node->stop('immediate');
		eval { $s->quit };
		if ($c->{how} eq 'immediate, extension lost')
		{
			# the file as an OS crash leaves it when the extension was never synced: the claim's pages were never written
			truncate($node->data_dir . "/$filepath", $cap{bytes}) or die "$label: truncate: $!";
		}
		$node->start;
	}
	else
	{
		# (a connection can succeed before the postmaster has noticed the kill: wait until it starts over)
		my $at = -s $node->logfile;
		kill 'KILL', $pid;
		$node->wait_for_log(qr/all server processes terminated; reinitializing/, $at);
		eval { $s->quit };
		ok($node->poll_query_until('postgres', 'SELECT true'), "$label: the postmaster restarted the server after the kill");
	}

	# ---- recovered, before VACUUM: logical ownership against the records ----
	is($sql->('SELECT count(*) FROM t'), $committed, "$label: the table holds its committed rows");
	my $S1 = page_map();
	is(count_in($S1, qr/^unaccounted\|/), 0, "$label: no block of the recovered map is unaccounted");
	my @ids = chain_ids();
	my $swapped = join(',', @ids) ne join(',', @{ $cap{ids} });
	is($swapped ? 1 : 0, 0, "$label: the swap was never written, the old manifest is the recovered one") if $c->{point} && $c->{point} =~ /in-publish/;
	my (@judged, @present);
	for my $r (@records)
	{
		my ($name, $lsn, $pages) = @$r;
		my $n = @$pages ? taken($S1, @$pages) : undef;
		my $here = $name eq 'merge swap' ? ($swapped ? 1 : 0) : defined $n ? ($n ? 1 : 0) : undef;
		ok(!defined $n || $n == 0 || $n == @$pages, "$label: $name is whole or absent ($n of " . scalar(@$pages) . " pages in use)") if defined $n;
		next unless defined $here;
		my $must = lsn_le($lsn, $F);
		ok(!$must || $here, "$label: $name ends $lsn, " . ($must ? "at or before F $F: present" : "after F $F: present or absent") . ($here ? ' (present)' : ' (absent)'));
		push @judged, $name;
		push @present, $here;
	}
	my $gap = 0;
	for my $i (1 .. $#present) { $gap = 1 if !$present[$i - 1] && $present[$i] }
	is($gap, 0, "$label: the records present are a prefix of the WAL's (" . join(' ', map { "$judged[$_]=" . ($present[$_] ? 'present' : 'absent') } 0 .. $#judged) . ')');
	# the manifest: the captured one, or it without the inputs and with one output, never a mix
	my %was = map { $_ => 1 } @{ $cap{ids} };
	my %is = map { $_ => 1 } @ids;
	my %in = map { $_ => 1 } @inputs;
	my @gone = grep { !$is{$_} } @{ $cap{ids} };
	my @added = grep { !$was{$_} } @ids;
	if ($swapped) { is(join(',', sort @gone) . ' +' . scalar(@added), join(',', sort @inputs) . ' +1', "$label: the manifest lost exactly the inputs and gained one output (@added)") }
	else { is(join(',', @ids), join(',', @{ $cap{ids} }), "$label: the manifest is the captured one") }
	# retired against the barrier's snapshot: a present swap adds the inputs' pages under their chain ids and the old manifest's under chain id 0; nothing else
	my %want = ();
	if ($swapped)
	{
		%want = map { my $id = $_; map { $_ => "retired|$id" } @{ $input_pages{$id} } } @inputs;
		$want{$_} = 'retired|0' for @old_manifest;
	}
	my %newly = map { $_ => $S1->{$_} } grep { ($cap{map}{$_} // '') !~ /^retired\|/ } blocks_in($S1, qr/^retired\|/);
	is(join(' ', map { "$_=$newly{$_}" } sort { $a <=> $b } keys %newly), join(' ', map { "$_=$want{$_}" } sort { $a <=> $b } keys %want), "$label: test_retired gains " . ($swapped ? "exactly the inputs' pages under their chain ids and the old manifest's under chain id 0" : 'nothing: no swap'));
	# every block whose state changed is explained by a record judged present
	my %claimed = map { my $r = $_; map { $_ => 1 } @{ $r->[2] } } @records;
	my @unexplained;
	for my $b (sort { $a <=> $b } keys %$S1)
	{
		my $before = $cap{map}{$b};
		next if defined $before && $before eq $S1->{$b};
		next if $claimed{$b} && taken($S1, $b);
		next if $swapped && exists $want{$b};
		next if !defined $before && $S1->{$b} =~ /^spare\|/;
		push @unexplained, "$b: " . ($before // 'beyond the file') . " -> $S1->{$b}";
	}
	is(join('; ', @unexplained), '', "$label: every block whose state changed is explained by a record judged present, and no other block changed");

	# ---- the file's physical length, by its own rule ----
	my ($file, $meta) = (file_blocks(), meta_blocks());
	my @spare = blocks_in($S1, qr/^spare\|/);
	is(join(',', @spare), join(',', $meta < $file ? ($meta .. $file - 1) : ()), "$label: the spare tail is " . ($meta < $file ? "exactly [meta.blocks $meta, file $file), referenced by nothing" : "empty (meta.blocks $meta, file $file)"));
	my $outside = $sql->(q{SELECT count(*) FROM bitbm25.test_page_map('t_idx'::regclass) WHERE NOT in_file});
	if ($c->{how} eq 'immediate, extension lost') { cmp_ok($outside, '>', 0, "$label: the recovered file is shorter than meta.blocks ($file < $meta): $outside blocks of the map are not in the file") }
	else { is($outside, '0', "$label: every block of the map is in the file") }
	if ($c->{point} && $c->{point} =~ /pre-extending/)
	{
		cmp_ok(scalar(@spare), '>', 0, "$label: the crash left a tail of " . scalar(@spare) . ' spare blocks') if $c->{durable} || @spare;
		cmp_ok(scalar(@free_s0), '>', 0, "$label: the claim had free pages to start with (" . scalar(@free_s0) . ')');
	}
	if ($c->{point} && $c->{point} =~ /after-claim/)
	{
		# the claim takes the captured free list's first pages and extends for the rest, and the free list shrinks by exactly the claim
		my ($claim) = grep { $_->[0] eq 'merge claim' } @records;
		my %f0 = map { $_ => 1 } @free_s0;
		my $k = @{ $claim->[2] } < @free_s0 ? scalar(@{ $claim->[2] }) : scalar(@free_s0);
		my %taken_from = map { $_ => 1 } grep { $f0{$_} } @{ $claim->[2] };
		is(join(',', sort { $a <=> $b } keys %taken_from), join(',', @free_s0[0 .. $k - 1]), "$label: the claim of " . scalar(@{ $claim->[2] }) . " pages takes the captured free list's first $k pages (of " . scalar(@free_s0) . ') and extends for the rest');
		my @free_s1 = blocks_in($S1, qr/^free\|/);
		my %gone = map { $_ => 1 } @{ $claim->[2] };
		is(join(',', @free_s1), join(',', grep { !($gone{$_} && $present[-1]) } @free_s0), "$label: the free list " . ($present[-1] ? 'shrank by exactly the claim' : 'is the captured one: the claim is absent'));
	}

	# ---- a short file is extended to meta.blocks by the first claim, before it hands a block out: the new claim's pages
	# are not the dead claim's (a claim extending from the file's end would give blocks two owners) ----
	if ($c->{how} eq 'immediate, extension lost')
	{
		my %dead = map { $_ => 1 } blocks_in($S1, qr/^in_flight\|/);
		my @new = split /,/, $sql->(q{SELECT bitbm25.test_claim_private('t_idx'::regclass, 10)});
		is(scalar(grep { $dead{$_} } @new), 0, "$label: a claim of 10 pages after recovery takes none of the dead claim's " . scalar(keys %dead) . ' pages: ' . join(',', @new[0, -1]));
		cmp_ok(file_blocks(), '>=', meta_blocks(), "$label: the first claim extended the file to meta.blocks (" . meta_blocks() . ') before it recorded');
		my $S4 = page_map();
		is(count_in($S4, qr/^unaccounted\|/), 0, "$label: and no block of the map is unaccounted");
		is($sql->(q{SELECT count(*) FROM bitbm25.test_page_map('t_idx'::regclass) WHERE NOT in_file}), '0', "$label: and every block of the map is in the file");
	}

	# ---- the results are exact ----
	my @checked = checked('t');
	is(exact_all('t_idx', undef, @checked), '', "$label: results are exact on every row");
	is(join('; ', grep { $_ !~ /^ok/ } map { $sql->("SELECT bitbm25.test_reference_check('t_idx'::regclass, '$_')") } @checked), '', "$label: the pending representation agrees with the exactness reference");
	$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
	pass("$label: verify is clean");

	# ---- the next claim takes the spare tail before it extends the file again ----
	if (@spare)
	{
		my $want = count_in($S1, qr/^free\|/) + @spare;
		$sql->("SELECT bitbm25.test_claim_private('t_idx'::regclass, $want)");
		my $S3 = page_map();
		is(join(',', map { $S3->{$_} } @spare), join(',', map { 'in_flight|0' } @spare), "$label: a claim of every free page and the tail takes the tail's blocks");
		is(file_blocks(), $file, "$label: and the file is not extended: it is still $file blocks");
		is(count_in($S3, qr/^unaccounted\|/), 0, "$label: no block is left unaccounted below the new meta.blocks " . meta_blocks());
	}

	# ---- one VACUUM later (it merges nothing: the sets are the crash's) ----
	$sql->('ALTER INDEX t_idx SET (target_segment_count = 4096)');
	$sql->('VACUUM t');
	my $S2 = page_map();
	is(count_in($S2, qr/^(in_flight|released|unaccounted)\|/), 0, "$label: after one VACUUM no block is in flight, released or unaccounted: the crashed writer's claims are freed");
	is(scalar(grep { exists $want{$_} } blocks_in($S2, qr/^retired\|/)), 0, "$label: and none of the swap's retired pages (the inputs', the old manifest's) is still retired") if $swapped;
	$sql->(q{SELECT bitbm25.verify('t_idx'::regclass)});
	$sql->("CREATE INDEX t_off ON t USING bitbm25 (body) WITH (max_mutable_segment_size = $UNIT_OF->{$c->{k}}[0], pending_analyzed = false)");
	@checked = checked('t');
	is($sql->("SELECT bitbm25.test_twin_rows('t_idx'::regclass, 't_off'::regclass, " . tin_array(@checked) . ", false)"), 'ok', "$label: it answers as a merge-off index built on the committed rows does, every row (I5)");
	$sql->('DROP INDEX t_off');
	$sql->(q{INSERT INTO t (body) SELECT bitbm25.test_entropy_text(i, 500) FROM generate_series(900000, 900300) i; DELETE FROM t WHERE id % 7 = 0; VACUUM t});
	is($sql->(q{SELECT unaccounted FROM bitbm25.test_page_accounting('t_idx'::regclass)}), '0', "$label: after more work still no block is unaccounted");
	is(exact_all('t_idx', undef, checked('t')), '', "$label: and results are exact on every row");
}

my @crashes = (
	{ name => 'a merge claim over free runs', k => 128, free => 1, barrier => 'bitbm25-insert-merge-assembly', point => 'bitbm25-insert-merge-after-claim' },
	{ name => 'a claim extending before its second hold', k => 256, free => 1, leave => 126, barrier => 'bitbm25-insert-merge-assembly', point => 'bitbm25-merge-claim-pre-extending' },
	{ name => 'a manifest written, the metapage not', k => 128, free => 0, barrier => 'bitbm25-insert-merge-before-lock', point => 'bitbm25-insert-merge-in-publish' },
	{ name => 'a swap published', k => 128, free => 0, barrier => 'bitbm25-insert-merge-before-lock', point => 'bitbm25-insert-merge-after-swap' },
	{ name => 'an oversized claim never written', k => 128, free => 0, private => 1 },
);
for my $c (@crashes)
{
	for my $durable (1, 0)
	{
		for my $how ('immediate', 'kill')
		{
			crash_case({ %$c, durable => $durable, how => $how });
		}
	}
}
crash_case({ %{ $crashes[4] }, durable => 1, how => 'immediate, extension lost' });


# wal_level = minimal (this cluster's): an index built in its own transaction skips WAL and is
# synced at commit. Nothing of it may be in the WAL then, or a crash replays a stale page over
# the synced file: a fresh metapage, and an index that answers as if it were empty.
$node->append_conf('postgresql.conf', 'wal_skip_threshold = 0');
$node->reload;
is($sql->('SHOW wal_level'), 'minimal', 'the cluster runs at wal_level = minimal');
$sql->(qq{
	DROP TABLE IF EXISTS t;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT $rows FROM generate_series(1, 3000) g;
	CHECKPOINT;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
$node->stop('immediate');
$node->start;
check('an index built at wal_level = minimal, after a crash');
$sql->(qq{REINDEX INDEX t_idx; INSERT INTO wal_flush VALUES (2);});
$node->stop('immediate');
$node->start;
check('and rebuilt, after a crash');
$node->stop;
done_testing();
