# Replicas (spec "Replicas and crash recovery"): a standby replays the index's pages and builds its
# own cache files. A query that meets a page replay has reused opens its view again, at most three times,
# and answers exactly for its own snapshot. A process of a parallel query whose leader has shared its view,
# verify and a query that loses three times end in a serialization failure (SQLSTATE 40001) for the client to
# retry. No answer is ever wrong.
# Write-path Task 10 adds the inserter's merge replacing a segment a standby reader is walking (serial,
# parallel worker, kind-2 overflow claimant; hot_standby_feedback on and off), core's own conflict, counts
# and aggregates overtaken by a merge, and a short recovered file after promotion (the cases before
# "count on standby"). T20_CASES=reuse,verify,unseen,seen,visible,repeatable,bound,inspect,promoted,leader,serial_on,
# serial_off,worker,kind2_on,kind2_off,conflict,count,aggregate,short1,short2 leaves out those of these blocks it doesn't name (a
# development aid: a full run has no setting).
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use JSON::PP;

my $primary = PostgreSQL::Test::Cluster->new('primary');
$primary->init(allows_streaming => 1);
# (the standbys have no slot: without wal_keep_size a slow one asks for ever for WAL that a checkpoint removed)
$primary->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nwal_keep_size = 2GB");
$primary->start;
my $p = sub { $primary->safe_psql('postgres', $_[0]) };
my $rows = q{g, 'a' || (g % 5) || ' b' || (g % 11) || ' c' || (g % 300)};
$p->(qq{
	CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT $rows FROM generate_series(1, 20000) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
$primary->backup('base');
my $standby = PostgreSQL::Test::Cluster->new('standby');
$standby->init_from_backup($primary, 'base', has_streaming => 1);
$standby->append_conf('postgresql.conf', "hot_standby_feedback = off\nwal_receiver_status_interval = 1s\nmax_standby_streaming_delay = 600s\nlog_recovery_conflict_waits = on");
$standby->start;
my $s = sub { $standby->safe_psql('postgres', $_[0]) };
sub want { my $only = $ENV{T20_CASES} // ''; return $only eq '' || grep { $_ eq $_[0] } split /,/, $only }
my @queries = ('a1', 'a2 b3', 'a0 OR c7', '[b1, b2] AND NOT a3', 'c250 OR c251');
sub exact {
	my ($label, $index) = @_;
	# to the insert position: VACUUM's flush writes WAL with no xid, which commit doesn't flush
	$primary->wait_for_catchup($standby, 'replay', $primary->lsn('insert'));
	exact_here($label, $index);
}
sub exact_here {
	my ($label, $index) = @_;
	my $bad = join('; ', grep { $_ ne 'ok' } map { $s->("SELECT bitbm25.test_check('$index'::regclass, '$_')") } @queries);
	is($bad, '', "$label: the standby's results are exact");
}

# standby exact
exact('after the base backup', 't_idx');
for my $round (1 .. 6) {
	my $from = 100000 * $round;
	$p->("INSERT INTO t SELECT $rows FROM generate_series($from + 1, $from + 3000) g; DELETE FROM t WHERE id % 9 = $round;");
	exact("round $round, before VACUUM", 't_idx') if $round % 2;
	$p->('VACUUM t');
	exact("round $round, after VACUUM", 't_idx');
}
$s->(q{SELECT bitbm25.verify('t_idx'::regclass)});

# Where the primary's WAL and the standby's log stood when a standby query parked: catchup_parked
# reports from there.
sub park_mark { return { lsn => $primary->lsn('insert'), log => -s $standby->logfile } }
# What replay may be waiting on since the park `$mark`: the standby's conflict lines, its conflict
# counts and the xmin of each of its backends that has one, and the primary's WAL to `$to` in the
# Heap, Heap2, Standby and Btree resource managers: counted by record type, then the records that
# carry a conflict horizon or take a standby lock, counted by type, relation and horizon (a horizon
# at or past a parked backend's xmin is a recovery conflict with it).
sub park_report
{
	my ($mark, $to) = @_;
	my @log = grep { /recovery|conflict|still waiting|terminat|cancel|WAL redo/i } split /\n/, slurp_file($standby->logfile, $mark->{log});
	my $conflicts = $s->("SELECT row_to_json(c)::text FROM pg_stat_database_conflicts c WHERE datname = 'postgres'");
	my $xmins = $s->("SELECT string_agg(pid || ' ' || backend_type || ' xmin ' || backend_xmin, '; ') FROM pg_stat_activity WHERE backend_xmin IS NOT NULL");
	my @dump = ($primary->installed_command('pg_waldump'), '-p', $primary->data_dir . '/pg_wal', '-s', $mark->{lsn}, '-e', $to, map { ('-r', $_) } qw(Heap Heap2 Standby Btree));
	my ($stats, $stats_err) = run_command([ @dump, '--stats=record' ]);
	my ($records, $records_err) = run_command(\@dump);
	my (%n, %first);
	for (grep { /snapshotConflictHorizon|desc: LOCK/ } split /\n/, $records)
	{
		my ($rmgr, $lsn, $type) = /rmgr: (\S+) .*?lsn: ([^,]+), .*?desc: (\S+)/;
		my ($horizon) = /snapshotConflictHorizon: (\d+)/;
		my ($catalog) = /isCatalogRel: (\S)/;
		my ($node) = /blkref #0: rel \d+\/\d+\/(\d+)/;
		my ($xid, $oid) = /desc: LOCK xid (\d+) db \d+ rel (\d+)/;
		my $rel = defined $node ? $p->("SELECT coalesce(pg_filenode_relation(0, $node)::text, 'filenode $node')")
		  : defined $oid ? $p->("SELECT coalesce((SELECT relname FROM pg_class WHERE oid = $oid), 'oid $oid')") : '?';
		my $key = "$rmgr/$type on $rel" . (defined $horizon ? " horizon $horizon" : '') . (defined $catalog ? " catalog $catalog" : '') . (defined $xid ? " xid $xid" : '');
		$first{$key} //= $lsn;
		$n{$key}++;
	}
	return join("\n", "replay waits from the park at $mark->{lsn} to $to", 'standby log since the park:', @log,
		"pg_stat_database_conflicts: $conflicts", "standby backends with an xmin: $xmins",
		"pg_waldump --stats=record $mark->{lsn}..$to:", $stats, $stats_err,
		'records with a conflict horizon or a standby lock:', (map { "$n{$_} x $_, first at $first{$_}" } sort { $first{$a} cmp $first{$b} } keys %n), $records_err);
}
# Waits for the standby to replay what the primary has flushed while a standby query is parked
# since `$mark`; on a timeout, prints park_report before dying (CI keeps the job's text log).
# No case writes the catalogs while a standby query is parked: an ALTER INDEX leaves a dead pg_class
# row newer than the parked snapshot, and with hot_standby_feedback off replaying its removal waits
# for the query (max_standby_streaming_delay = 600s, past the poll). Each case sets its options and
# lets the standby catch up before it parks, so they commit before the parked snapshot. Whether the
# primary removes such a row on access depends on how full its page is, so a write here stalled
# replay on Linux and not on macOS. VACUUM of pg_class removes it every time, so such a write fails
# here on every platform; the wait runs to the insert LSN, as VACUUM commits without an xid and
# leaves its WAL to the WAL writer, so the flush LSN can still be short of it.
sub catchup_parked
{
	my ($mark) = @_;
	$p->('VACUUM (INDEX_CLEANUP off, TRUNCATE off) pg_class');
	my $to = $primary->lsn('insert');
	return if eval { $primary->wait_for_catchup($standby, 'replay', $to); 1 };
	my $err = $@;
	diag(park_report($mark, $to));
	die $err;
}
# A query on the standby, started in the background and paused at an injection point of its own:
# its session and park_mark. The session logs each time it reads an index again (`rereads`).
sub paused {
	my ($point, $query) = @_;
	my $session = $standby->background_psql('postgres', on_error_stop => 0);
	$session->query_safe("SET log_min_messages = debug1; SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait');");
	$session->query_until(qr/started/, "\\echo started\n$query;\n");
	$standby->wait_for_event('client backend', $point);
	return ($session, park_mark());
}
# Wakes it and returns (its output, its errors).
sub resumed {
	my ($session, $point) = @_;
	$s->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')");    # (it would pause at its next chain)
	my $out = $session->query_until(qr/finished/, "\\echo finished\n");
	my $err = $session->{stderr};
	$session->quit;
	$out =~ s/\s*finished\s*//;
	return ($out, $err);
}
sub standby_feedback
{
	my ($feedback) = @_;
	$standby->append_conf('postgresql.conf', "hot_standby_feedback = $feedback");
	$standby->reload;
	$primary->wait_for_replay_catchup($standby);
}
# The times a standby session of `paused` has read an index again since the park `$mark`.
sub rereads {
	my ($mark) = @_;
	my $n = () = slurp_file($standby->logfile, $mark->{log}) =~ /DEBUG:  bitbm25: reading index \S+ again/g;
	return $n;
}
# The primary replaces u's segment, lets its pages be recycled, and writes over them. Nothing here
# conflicts with the paused query's snapshot in Postgres's own eyes: VACUUM only sees rows that
# snapshot sees too, and the rows inserted afterwards are flushed by their inserts, not vacuumed.
sub reuse_pages {
	my ($mark, $new) = @_;
	$p->('VACUUM u');                       # flushes, and merges every segment: the old chains are retired
	$p->('SELECT pg_current_xact_id()');
	$p->('VACUUM u');                       # recycles them, if no snapshot it knows of may read them
	$p->($new // "INSERT INTO u SELECT $rows FROM generate_series(90001, 130000) g");    # flushes take the free pages
	catchup_parked($mark);
}
sub new_u {
	$p->(qq{
		DROP TABLE IF EXISTS u;
		CREATE TABLE u (id int, body text);
		INSERT INTO u SELECT $rows FROM generate_series(1, 30000) g;
		CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace');
		INSERT INTO u SELECT $rows FROM generate_series(50001, 80000) g;
	});
}
my $search = q{SELECT count(*) FROM (SELECT id FROM u WHERE body ==> 'a1' OFFSET 0) x};
for my $feedback (want('reuse') ? ('off', 'on') : ()) {
	new_u();
	$standby->append_conf('postgresql.conf', "hot_standby_feedback = $feedback");
	$standby->reload;
	$primary->wait_for_replay_catchup($standby);
	# the standby's first read of a segment copies its chain to a cache file: paused after one page
	# (a generic plan: its ==> has a parameter, so planning reads no segment statistics and the
	# first read is the execution's, under its snapshot)
	my ($session, $mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\nSET plan_cache_mode = force_generic_plan;\nPREPARE s(text) AS SELECT count(*) FROM (SELECT id FROM u WHERE body ==> \$1 OFFSET 0) x;\nEXECUTE s('a1')");
	my $wanted = $feedback eq 'on' ? 'IS NOT NULL' : 'IS NULL';
	$primary->poll_query_until('postgres', "SELECT backend_xmin $wanted FROM pg_stat_replication") or die "feedback is not $feedback";
	reuse_pages($mark);
	my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
	is("$out|$err", '12000|', "reuse with feedback $feedback: the paused query answers for the snapshot it began with");
	if ($feedback eq 'off') {
		is(rereads($mark), 1, 'after it met a reused page, and read the index again once');
		is($s->($search), '20000', 'and a query after it answers for the new state');
	} else {
		is(rereads($mark), 0, 'feedback keeps the pages: it read them as they were');
	}
	exact("with hot_standby_feedback = $feedback, afterwards", 'u_idx');
}
$standby->append_conf('postgresql.conf', "hot_standby_feedback = off");
$standby->reload;

# verify on the standby while replay reuses a segment's pages (B1): 40001 at once, as it checks the state it
# began with and never another; never index-corrupted, whose hint sends the operator to REINDEX a sound index
if (want('verify')) {
new_u();
$primary->wait_for_replay_catchup($standby);
my ($verify, $verify_mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\nSELECT bitbm25.verify('u_idx'::regclass)");
$primary->poll_query_until('postgres', "SELECT backend_xmin IS NULL FROM pg_stat_replication") or die "feedback is not off";
reuse_pages($verify_mark);
my ($vout, $verr) = resumed($verify, 'bitbm25-chain-after-first-page');
like($verr, qr/ERROR:\s+40001: replay reused pages this query was reading; retry/, 'verify on a standby during reuse: SQLSTATE 40001');
unlike($verr, qr/XX001|REINDEX/, 'and no report of corruption');
is(rereads($verify_mark), 0, 'and it read nothing again');
$s->(q{SELECT bitbm25.verify('u_idx'::regclass)});
}

# ---- the functions that read the index as a query does, paused in a chain that replay reuses: they read it again ----
if (want('inspect')) {
	# (each result is compared with the primary's for the index as replay left it: nothing kept from the first try)
	my $info = q{SELECT jsonb_build_array(i->'generation', i->'segments', i->'pending', i->'fields') FROM bitbm25.index_info('u_idx') i};
	for my $case (['prewarm', q{SELECT bitbm25.prewarm('u_idx')}, q{SELECT bitbm25.index_info('u_idx')->'segments'->>'bytes'}], ['index_info', $info, $info], ['planning', q{EXPLAIN (COSTS OFF) SELECT id FROM u WHERE body ==> 'a1'}]) {
		my ($what, $sql, $primarys) = @$case;
		new_u();
		$primary->wait_for_replay_catchup($standby);
		my ($session, $mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\n$sql");
		reuse_pages($mark);
		my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
		is($err, '', "$what on a standby during reuse: no error");
		is($out, $p->($primarys // $sql), "$what: and its result is the primary's");
		is(rereads($mark), 1, "$what: after reading the index again once");
	}
}

# ---- the kinds of query, each on a table of its own: rows of a build and rows inserted after it. A row's n is
# covered, so `index-only` reads it from the index where the map says its page is all-visible. ----
my %kinds = (
	'plain' => q{SELECT count(*) || '|' || sum(id) FROM (SELECT id FROM T WHERE body ==> $1 OFFSET 0) x},
	'ranked' => q{SELECT count(*) || '|' || sum(id) FROM (SELECT id FROM T WHERE body ==> $1 ORDER BY bitbm25.score(ctid) DESC LIMIT 100000) x},
	'index-only' => q{SELECT count(*) || '|' || sum(n) FROM (SELECT n FROM T WHERE body ==> $1 OFFSET 0) x},
	'count' => q{SELECT count(*) FROM T WHERE body ==> $1},
	'aggregate' => q{SELECT sum(n) || '|' || count(*) FROM T WHERE body ==> $1},
);
my %plans = ('plain' => qr/Custom Scan \(bitbm25\)/, 'ranked' => qr/bitbm25/, 'index-only' => qr/Output From Index: n/, 'count' => qr/bitbm25 count/, 'aggregate' => qr/bitbm25 count/);
sub kind_sql { my ($kind, $t) = @_; return $kinds{$kind} =~ s/\bT\b/$t/r }
# the query prepared, planned without its text, so no segment is read before it runs
sub prepared { my ($kind, $t) = @_; return "SET plan_cache_mode = force_generic_plan; SET max_parallel_workers_per_gather = 0; SET bitbm25.enable_index_only = on;\nPREPARE s(text) AS " . kind_sql($kind, $t) . ';' }
sub now_on { my ($node, $kind, $t) = @_; return $node->safe_psql('postgres', prepared($kind, $t) . "\nEXECUTE s('a1')") }
sub kind_table {
	my ($t) = @_;
	$p->(qq{
		CREATE TABLE $t (id int, body text, n int) WITH (vacuum_truncate = off, autovacuum_enabled = off);
		INSERT INTO $t SELECT $rows, g FROM generate_series(1, 6000) g;
		CREATE INDEX ${t}_idx ON $t USING bitbm25 (body, n) WITH (tokenizer = 'whitespace', dead_percent_threshold = 0);
		INSERT INTO $t SELECT $rows, g FROM generate_series(10001, 16000) g;
		VACUUM $t;
		INSERT INTO $t SELECT $rows, g FROM generate_series(20001, 22000) g;
	});
}
# VACUUM excludes what is dead, rewrites and merges, a second one recycles, and inserts take the pages
sub churn {
	my ($t, $from) = @_;
	$p->("VACUUM $t");
	$p->('SELECT pg_current_xact_id()');
	$p->("VACUUM $t");
	$p->("INSERT INTO $t SELECT $rows, g FROM generate_series($from, $from + 40000) g");
}
sub generation { my ($node, $t) = @_; return $node->safe_psql('postgres', "SELECT generation FROM bitbm25.measure_manifest_state('${t}_idx'::regclass)") }

# rows the snapshot can't see leave the index while a query is paused in a chain: deleted before its snapshot,
# then excluded, merged away and their pages reused. Each kind of query answers for its snapshot.
if (want('unseen')) {
	standby_feedback('off');
	for my $kind (sort keys %kinds) {
		(my $t = "un_$kind") =~ tr/-/_/;
		kind_table($t);
		$p->("DELETE FROM $t WHERE id % 3 = 0");
		$primary->wait_for_replay_catchup($standby);
		my $n0 = now_on($primary, $kind, $t);
		like($s->(prepared($kind, $t) . "\nEXPLAIN EXECUTE s('a1')"), $plans{$kind}, "($kind, unseen rows) the plan");
		my ($session, $mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\n" . prepared($kind, $t) . "\nEXECUTE s('a1')");
		my $g = generation($standby, $t);
		churn($t, 30001);
		catchup_parked($mark);
		cmp_ok(generation($standby, $t), '>', $g + 2, "($kind, unseen rows) replay went on: the index changed under the query");
		my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
		is("$out|$err", "$n0|", "($kind, unseen rows) exact for its snapshot");
		is(rereads($mark), 1, "($kind, unseen rows) after reading the index again once");
		is(now_on($standby, $kind, $t), now_on($primary, $kind, $t), "($kind, unseen rows) and a query after it answers as the primary does");
	}
}

# rows the snapshot can see (the premise of reading the index again): deleted and vacuumed on the primary while
# the query is paused, after its pages were reused. Replay stops at the heap's prune record, before the index's
# record of the exclusion, for as long as the query runs. So the newest state it can open holds every row it sees.
if (want('seen')) {
	standby_feedback('off');
	for my $kind (sort keys %kinds) {
		(my $t = "se_$kind") =~ tr/-/_/;
		kind_table($t);
		$primary->wait_for_replay_catchup($standby);
		my $n0 = now_on($primary, $kind, $t);
		# (a count and an aggregate pause with their view open, before they read the visibility map)
		my $point = $plans{$kind} =~ /count/ ? 'bitbm25-count-before-vm' : 'bitbm25-chain-after-first-page';
		my ($session, $mark) = paused($point, "\\set VERBOSITY verbose\n" . prepared($kind, $t) . "\nEXECUTE s('a1')");
		my $g0 = generation($standby, $t);
		churn($t, 30001);
		catchup_parked($mark);
		my $g = generation($standby, $t);
		cmp_ok($g, '>', $g0 + 2, "($kind, seen rows) the index changed under the query");
		$p->("DELETE FROM $t WHERE id <= 4000");
		churn($t, 80001);
		$standby->poll_query_until('postgres', "SELECT wait_event = 'RecoveryConflictSnapshot' FROM pg_stat_activity WHERE backend_type = 'startup'") or die 'replay met no conflict';
		is(generation($standby, $t), $g, "($kind, seen rows) replay waits at the heap's prune record, before any change to the index");
		cmp_ok(generation($primary, $t), '>', $g + 2, "($kind, seen rows) which the primary has made");
		my ($out, $err) = resumed($session, $point);
		is("$out|$err", "$n0|", "($kind, seen rows) exact for its snapshot, the deleted rows included");
		# (a count's first view was open already: it counts again on the next, whose pages nothing reuses)
		is(rereads($mark), $point =~ /chain/ ? 1 : 0, "($kind, seen rows) " . ($point =~ /chain/ ? 'after reading the index again once' : 'its views read whole'));
		$primary->wait_for_catchup($standby, 'replay', $primary->lsn('insert'));
		is(now_on($standby, $kind, $t), now_on($primary, $kind, $t), "($kind, seen rows) and replay goes on once it ends");
	}
}

# Replaces every segment of `$t` with one, by hand, lets their pages be recycled and inserts `$sql`'s rows over
# them. No VACUUM of the table, which would mark the pages of rows newer than the parked snapshot of `$mark`
# all-visible: replay would stop there for its query to end.
sub merge_and_reuse {
	my ($t, $mark, $sql) = @_;
	$p->("SELECT bitbm25.prewarm('${t}_idx')");    # (the merge maps its inputs' files, and an insert's later flushes write none)
	my $all = $p->("SELECT string_agg(chain_id::text, ',' ORDER BY chain_id) FROM bitbm25.test_manifest('${t}_idx'::regclass)");
	my $did = $p->("SELECT outcome FROM bitbm25.test_merge_run('${t}_idx'::regclass, ARRAY[$all]::int8[], false, 1::int8 << 30, 1::int8 << 32)");
	die "the merge of $t by hand: $did" unless $did eq 'merged';
	$p->('SELECT pg_current_xact_id()');
	$p->("SELECT bitbm25.test_recycle('${t}_idx'::regclass)");
	$p->($sql);
	catchup_parked($mark);
}

# a count reads the visibility map after it has opened the index, on every try. The table is all-visible with room
# in its pages. While a count is paused in a chain, new rows fill that room, and the index it opens next holds
# them. Replay has cleared those pages' bits by then. A map read before the pause would still have them set, and
# the new rows would count without a look at the heap.
if (want('visible')) {
	standby_feedback('off');
	for my $kind ('count', 'aggregate') {
		my $t = "vi_$kind";
		$p->(qq{
			CREATE TABLE $t (id int, body text, n int) WITH (vacuum_truncate = off, autovacuum_enabled = off);
			INSERT INTO $t SELECT $rows, g FROM generate_series(1, 12000) g;
			DELETE FROM $t WHERE id % 3 = 0;
			VACUUM $t;
			CREATE INDEX ${t}_idx ON $t USING bitbm25 (body, n) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
			INSERT INTO $t SELECT $rows, g FROM generate_series(20001, 20500) g;
			VACUUM $t;
		});
		$primary->wait_for_catchup($standby, 'replay', $primary->lsn('insert'));
		my ($pages, $visible) = split /\|/, $s->("SELECT relpages, relallvisible FROM pg_class WHERE relname = '$t'");
		is($visible, $pages, "($kind, visible) every one of the table's $pages pages is all-visible");
		my $n0 = now_on($primary, $kind, $t);
		my ($session, $mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\n" . prepared($kind, $t) . "\nEXECUTE s('a1')");
		merge_and_reuse($t, $mark, "INSERT INTO $t SELECT $rows, g FROM generate_series(100001, 140000) g");
		cmp_ok($p->("SELECT count(*) FROM $t WHERE id > 100000 AND body LIKE 'a1 %' AND (ctid::text::point)[0] < $pages"), '>', 100, "($kind, visible) new matching rows lie in those pages");
		my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
		is("$out|$err", "$n0|", "($kind, visible) exact for its snapshot, the new rows left out");
		is(rereads($mark), 1, "($kind, visible) after reading the index again once");
	}
}

# a REPEATABLE READ transaction reads each statement's view from the index as replay has it then
if (want('repeatable')) {
	standby_feedback('off');
	kind_table('rr');
	$p->('DELETE FROM rr WHERE id % 3 = 0');
	$primary->wait_for_replay_catchup($standby);
	my $r = $standby->background_psql('postgres', on_error_stop => 0);
	$r->query_safe('SET plan_cache_mode = force_generic_plan; SET max_parallel_workers_per_gather = 0; SET bitbm25.enable_index_only = on; BEGIN ISOLATION LEVEL REPEATABLE READ');
	my $all = sub { join(' ', map { (my $q = kind_sql($_, 'rr')) =~ s/\$1/'a1'/; "$_ " . $r->query_safe($q) } sort keys %kinds) };
	my $first = $all->();
	my $mark = park_mark();
	my $g = generation($standby, 'rr');
	churn('rr', 30001);
	catchup_parked($mark);
	cmp_ok(generation($standby, 'rr'), '>', $g + 2, '(repeatable read) replay went on between two statements');
	is($all->(), $first, "(repeatable read) the second statements answer as the first did: $first");
	$r->query_safe('COMMIT');
	$r->quit;
}

# the bound: replay reuses a page of every try's, and the third is the last
if (want('bound')) {
	my $point = 'bitbm25-chain-after-first-page';
	standby_feedback('off');
	$p->(qq{
		DROP TABLE IF EXISTS u;
		CREATE TABLE u (id int, body text);
		INSERT INTO u SELECT $rows FROM generate_series(1, 5000) g;
		CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
		INSERT INTO u SELECT $rows FROM generate_series(5001, 25000) g;
	});
	$primary->wait_for_replay_catchup($standby);
	my ($session, $mark) = paused($point, "\\set VERBOSITY verbose\nSET plan_cache_mode = force_generic_plan;\nPREPARE s(text) AS SELECT count(*) FROM (SELECT id FROM u WHERE body ==> \$1 OFFSET 0) x;\nEXECUTE s('a1')");
	for my $try (1 .. 3) {
		if ($try > 1) {
			$s->("SELECT injection_points_wakeup('$point')");
			my $deadline = time + 60;
			sleep 1 while rereads($mark) < $try - 1 && time < $deadline;
			is(rereads($mark), $try - 1, "(bound) try $try begins") or last;
			$standby->wait_for_event('client backend', $point);
		}
		merge_and_reuse('u', $mark, "INSERT INTO u SELECT $rows FROM generate_series($try * 100000, $try * 100000 + 40000) g");
	}
	my ($out, $err) = resumed($session, $point);
	like($err, qr/ERROR:\s+40001: replay reused pages this query was reading; retry/, '(bound) the third try is the last: SQLSTATE 40001');
	like($err, qr/HINT:  Run the statement again\..*replica-page-reused/s, '(bound) whose HINT says to run it again, and names replica-page-reused');
	is($out, '', '(bound) and no answer');
	is(rereads($mark), 2, '(bound) after two re-reads');
	is($s->($search), $p->($search), '(bound) and running it again is exact');
	exact('(bound) afterwards', 'u_idx');
}

# a standby promoted while a query is paused in a segment's chain whose pages were reused: the read began in
# recovery, so the page it meets is replay's, and it reads the index again on the primary its server now is
if (want('promoted')) {
	new_u();
	$primary->backup('promoted');
	my $first = $standby;
	$standby = PostgreSQL::Test::Cluster->new('promoted');    # (what the subs above drive)
	$standby->init_from_backup($primary, 'promoted', has_streaming => 1);
	$standby->append_conf('postgresql.conf', "hot_standby_feedback = off\nmax_standby_streaming_delay = 600s");
	$standby->start;
	$primary->wait_for_replay_catchup($standby);
	my ($session, $mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\nSET plan_cache_mode = force_generic_plan;\nPREPARE s(text) AS SELECT count(*) FROM (SELECT id FROM u WHERE body ==> \$1 OFFSET 0) x;\nEXECUTE s('a1')");
	reuse_pages($mark);
	$standby->promote;
	my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
	is("$out|$err", '12000|', '(promoted) the query answers for the snapshot it took in recovery');
	is(rereads($mark), 1, '(promoted) after reading the index again once');
	exact_here('(promoted) afterwards', 'u_idx');
	$standby->stop;
	$standby = $first;
}

# ---------------------------------------------------------------------------------------------
# Write-path Task 10 (spec §4.3 and §7; plan I6, I10, I12, R32): the inserter's merge seen from a
# standby. A reader is parked inside the walk of segment S1 (bitbm25.test_pause_chain and the point
# bitbm25-chain-after-first-page-of; the standby logs `bitbm25 chain pause: pid chain next` first),
# the primary's inserter merge replaces S1, and what replay does to the block the reader reads next
# decides what it does: with hot_standby_feedback on S1's pages stay retired and it reads them; off, two
# recycling swaps free them, inserts reuse exactly the logged block, and it opens its view again. Either way
# the answer is exact. A parallel worker and a kind-2 overflow claimant must read the leader's own parts, so
# they end in 40001 with a HINT naming replica-page-reused, and a retry is exact. Then core's own conflict,
# counts and aggregates, and a short recovered file after promotion.
$primary->append_conf('postgresql.conf', 'bitbm25.trace_swaps = on');
$primary->reload;
my $OF = 'bitbm25-chain-after-first-page-of';
my $LIMIT = 131072;
my ($UNIT_ROWS, $UNIT_BIG) = (32, 76_000);    # a statement that flushes once, at its end, at the least limit
my %next;
my %prefix;    # a word every row of a table starts with (merge_table's `common`)
sub unit_sql
{
	my ($t, $word) = @_;
	$word //= $prefix{$t};
	my ($from, $to) = ($next{$t}, $next{$t} + $UNIT_ROWS);
	$next{$t} = $to + 1;
	my $prefix = defined $word ? "'$word ' || " : '';
	return "INSERT INTO $t (body) SELECT ${prefix}bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN $UNIT_BIG ELSE 2000 END) FROM generate_series($from, $to) i";
}
# `$t` with its index on the primary: three segments of equal size, nothing pending, merging off
sub merge_table
{
	my ($t, %o) = @_;
	my $with = "max_mutable_segment_size = $LIMIT, pending_analyzed = " . ($o{analyzed} ? 'true' : 'false');
	$p->("CREATE TABLE $t (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off, parallel_workers = 2); CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH ($with)");
	$next{$t} = 1;
	$prefix{$t} = 'common' if $o{common};
	$p->(unit_sql($t)) for 1 .. 3;
}
sub chain_ids { my ($t) = @_; split /,/, $p->("SELECT coalesce(string_agg(chain_id::text, ',' ORDER BY chain_id), '') FROM bitbm25.test_manifest('${t}_idx'::regclass)") }
sub expand { map { /^(\d+)-(\d+)$/ ? ($1 .. $2) : length($_) ? $_ : () } split /,/, $_[0] }
# the oldest-first positions (the statement's own flush last) of the segments the next statement's merge takes, learned
# once on a table of its own: every table of merge_table is the same size, so every merge is
my @ranks;
sub merged_ranks
{
	return @ranks if @ranks;
	merge_table('cal');
	my @before = chain_ids('cal');
	$p->('ALTER INDEX cal_idx SET (merge_on_insert = true)');
	my $log0 = -s $primary->logfile;
	$p->(unit_sql('cal'));
	my ($inputs) = slurp_file($primary->logfile, $log0) =~ /bitbm25 insert merge: index=\d+ phase=selected inputs=([\d,]+)/;
	die 'the calibration statement merged nothing' unless $inputs;
	my %at = map { $before[$_] => $_ } 0 .. $#before;
	@ranks = map { $at{$_} // scalar(@before) } split /,/, $inputs;
	$p->('DROP TABLE cal');
	return @ranks;
}
# the segment of `$t` the next statement's merge replaces: the oldest it takes (merge_table's three, not the flush's)
sub merged_segment { my ($t) = @_; my ($rank) = grep { $_ < 3 } merged_ranks(); return (chain_ids($t))[$rank] }
sub retired_pages { my ($t, $chain) = @_; $p->("SELECT coalesce(string_agg(pages, ','), '') FROM bitbm25.test_retired('${t}_idx'::regclass) WHERE chain_id = $chain") }
sub page_row { my ($t, $block) = @_; split /\|/, $p->("SELECT state || '|' || chain_id FROM bitbm25.test_page_map('${t}_idx'::regclass) WHERE block = $block") }
# the pause line the standby logged since `$from`: pid, chain, the block the walk reads next
sub pause_line
{
	my ($from, $chain) = @_;
	my @all = slurp_file($standby->logfile, $from) =~ /bitbm25 chain pause: pid=(\d+) chain=$chain next=(\d+)/g;
	return @all;
}
# the primary's session of an inserter merge (merge_on_insert set before the park): the statement's
# trace says what it merged
sub merge_statement
{
	my ($t, $sql) = @_;
	my $log0 = -s $primary->logfile;
	$p->($sql);
	my $log = slurp_file($primary->logfile, $log0);
	my ($inputs) = $log =~ /bitbm25 insert merge: index=\d+ phase=selected inputs=([\d,]+)/;
	my $swaps = () = $log =~ /bitbm25 swap: index=\d+ .* kind=merge /g;
	return (split(/,/, $inputs // ''), $swaps);
}
# inserts until `$block` is in use again, the units' pending pages taking free pages first and their
# flush (and merge, if the index merges) then retiring them: its state and chain id then
sub reuse_block
{
	my ($t, $block) = @_;
	my @row = page_row($t, $block);
	for my $try (1 .. 10)
	{
		last unless $row[0] eq 'free';
		$p->(unit_sql($t));
		@row = page_row($t, $block);
	}
	return @row;
}
sub exact_on_standby { my ($idx, $word, $what) = @_; is($s->("SELECT bitbm25.test_check('$idx'::regclass, '$word')"), 'ok', "$what: the standby answers as its heap does") }

# a standby reader paused in S1's walk: its session, backend pid, S1's next block, and the primary's answers before and after
sub serial_case
{
	my ($feedback) = @_;
	my $t = "ms_$feedback";
	merge_table($t);
	my $S1 = merged_segment($t);
	my $word = $p->("SELECT split_part(body, ' ', 2) FROM $t WHERE id = 1");
	my $n0 = $p->("SELECT count(*) FROM $t WHERE body ==> '$word'");
	$p->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)");
	standby_feedback($feedback);
	$primary->poll_query_until('postgres', 'SELECT backend_xmin ' . ($feedback eq 'on' ? 'IS NOT NULL' : 'IS NULL') . ' FROM pg_stat_replication') or die "feedback is not $feedback";
	# (the standby has no cache file for S1: its first read copies S1's chain, parked after the first page)
	my $log0 = -s $standby->logfile;
	my $r = $standby->background_psql('postgres', on_error_stop => 0);
	my $rpid = $r->query_safe('SELECT pg_backend_pid()');
	$r->query_safe("\\set VERBOSITY verbose\nSET log_min_messages = debug1; SELECT injection_points_set_local(); SELECT injection_points_attach('$OF', 'wait'); SET plan_cache_mode = force_generic_plan; SET bitbm25.test_pause_chain = $S1;");
	$r->query_safe("PREPARE s(text) AS SELECT count(*) FROM (SELECT id FROM $t WHERE body ==> \$1 OFFSET 0) x");
	$r->query_until(qr/started/, "\\echo started\nEXECUTE s('$word');\n");
	$standby->wait_for_event('client backend', $OF);
	my $mark = park_mark();
	my ($ppid, $nextblock) = pause_line($log0, $S1);
	is($ppid, $rpid, "(serial, feedback $feedback) the pause line is the reader's, in S1's chain: next block $nextblock");
	my ($map_state, $map_chain) = page_row($t, $nextblock);
	is("$map_state|$map_chain", "live:segment|$S1", "(serial, feedback $feedback) the logged block is S1's second page in the primary's page map");

	my @merged = merge_statement($t, unit_sql($t));
	my $swaps = pop @merged;
	ok((grep { $_ == $S1 } @merged), "(serial, feedback $feedback) the primary's inserter merge replaced S1 (inputs @merged, the trace's swap line)");
	is($swaps, 1, "(serial, feedback $feedback) and published once");
	ok(!(grep { $_ == $S1 } chain_ids($t)), "(serial, feedback $feedback) S1 is out of the manifest");
	my $pages = retired_pages($t, $S1);
	isnt($pages, '', "(serial, feedback $feedback) S1's pages are retired");
	is(join('|', page_row($t, $nextblock)), "retired|$S1", "(serial, feedback $feedback) the logged block is retired under S1's chain id");
	my ($out, $err);
	if ($feedback eq 'on')
	{
		$p->("VACUUM $t") for 1 .. 2;
		is(retired_pages($t, $S1), $pages, "(serial, feedback on) two VACUUMs leave S1's pages retired: the standby's xmin holds the horizon");
		catchup_parked($mark);
		($out, $err) = resumed($r, $OF);
		is("$out|$err", "$n0|", "(serial, feedback on) the reader resumes exactly: the count its snapshot had ($n0)");
		# (the standby reports an xmin of its own while idle: it passes S1's horizon once the reader has ended)
		$primary->poll_query_until('postgres', "SELECT backend_xmin::text::bigint >= (SELECT max(horizon) FROM bitbm25.test_retired('${t}_idx'::regclass) WHERE chain_id = $S1) FROM pg_stat_replication") or die 'the standby kept its xmin';
		$p->("VACUUM $t");
		is(retired_pages($t, $S1), '', '(serial, feedback on) VACUUM recycles S1\'s pages afterwards');
	}
	else
	{
		my $calls = 0;
		while (retired_pages($t, $S1) ne '' && $calls < 3) { $p->("SELECT bitbm25.test_recycle('${t}_idx'::regclass)"); $calls++ }
		cmp_ok($calls, '<=', 2, "(serial, feedback off) at most two recycling swaps free S1's pages, with no heap VACUUM ($calls)");
		is(retired_pages($t, $S1), '', '(serial, feedback off) S1 has no retired pages left');
		is(join('|', page_row($t, $nextblock)), 'free|0', '(serial, feedback off) the logged block is free');
		my @row = reuse_block($t, $nextblock);
		isnt($row[0], 'free', "(serial, feedback off) inserts reused exactly the logged block $nextblock: it is " . join('|', @row) . ', no longer free');
		isnt($row[1], $S1, '(serial, feedback off) and not in S1\'s chain');
		catchup_parked($mark);
		($out, $err) = resumed($r, $OF);
		is("$out|$err", "$n0|", "(serial, feedback off) the reader answers exactly for its snapshot ($n0)");
		is(rereads($mark), 1, '(serial, feedback off) after it met the reused block, and read the index again once');
		my $n1 = $p->("SELECT count(*) FROM $t WHERE body ==> '$word'");
		is($s->("SELECT count(*) FROM (SELECT id FROM $t WHERE body ==> '$word' OFFSET 0) x"), $n1, '(serial, feedback off) and a query after it is exact');
	}
	exact_on_standby("${t}_idx", $word, "(serial, feedback $feedback) afterwards");
}
serial_case($_) for grep { want("serial_$_") } ('on', 'off');

# ---- a parallel query's leader opens the one view its workers read: paused in a chain that replay reuses, it opens
# it again, and shares the new one ----
my $PARALLEL = join(' ', map { "SET $_;" } 'max_parallel_workers_per_gather = 2', 'max_parallel_workers = 1', 'parallel_setup_cost = 0', 'parallel_tuple_cost = 0',
	'min_parallel_table_scan_size = 0', 'bitbm25.max_parallel_workers = 2', 'bitbm25.parallel_min_matches = 0', 'parallel_leader_participation = off');
if (want('leader')) {
	standby_feedback('off');
	new_u();
	$primary->wait_for_replay_catchup($standby);
	my $sql = q{SELECT count(*) FROM (SELECT id FROM u WHERE body ==> $1 OFFSET 0) x};
	my $setup = "$PARALLEL SET plan_cache_mode = force_generic_plan;\nPREPARE s(text) AS $sql;";
	like($s->("$setup\nEXPLAIN (COSTS OFF) EXECUTE s('a1')"), qr/Gather.*Parallel Custom Scan \(bitbm25\)/s, '(leader) the standby plans a parallel scan');
	my ($session, $mark) = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\n$setup\nEXECUTE s('a1')");
	reuse_pages($mark);
	my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
	is("$out|$err", '12000|', '(leader) the query answers for its snapshot');
	is(rereads($mark), 1, '(leader) after the leader read the index again once');
}

# ---- a parallel worker, the only claimant (I6): the leader's view is warm, S1's cache file is
# removed while the leader is parked after its DSM set-up, and the worker that opens S1 is the one
# parked in its walk. Planned for two workers, launched with one (max_parallel_workers = 1), the
# leader not participating. Feedback off: replay's reuse of the block the worker reads next ends the
# query in 40001, and its retry is exact. ----
sub leader_session
{
	my $l = $standby->background_psql('postgres', on_error_stop => 0);
	my $lpid = $l->query_safe('SELECT pg_backend_pid()');
	$l->query_safe("\\set VERBOSITY verbose\n$PARALLEL");
	return ($l, $lpid);
}
sub worker_case
{
	my $t = 'mw';
	merge_table($t, common => 1);
	my $S1 = merged_segment($t);
	my $count = "SELECT count(*) FROM (SELECT id FROM $t WHERE body ==> 'common' OFFSET 0) x";
	my $n0 = $p->("SELECT count(*) FROM $t WHERE body ==> 'common'");
	$p->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)");
	standby_feedback('off');
	my ($l, $lpid) = leader_session();
	like($l->query_safe("EXPLAIN (COSTS OFF) $count"), qr/Gather.*Parallel Custom Scan \(bitbm25\)/s, '(worker) the standby plans a parallel scan');
	is($l->query_safe($count), $n0, "(worker) the warm-up run answers $n0: the leader's view of every segment is mapped");
	# the point is attached for every process, and a process pauses only if its setting names S1 (and, for a worker, itself)
	$s->("SELECT injection_points_attach('$OF', 'wait')");
	$l->query_safe("SET bitbm25.test_pause_chain = $S1; SET bitbm25.test_pause_worker = 1; SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-parallel-after-dsm', 'wait');");
	my $log0 = -s $standby->logfile;
	$l->query_until(qr/started/, "\\echo started\n$count;\n");
	$standby->wait_for_event('client backend', 'bitbm25-parallel-after-dsm');
	$s->("SELECT bitbm25.test_remove_cache_file('${t}_idx'::regclass, $S1)");
	$s->("SELECT injection_points_detach('bitbm25-parallel-after-dsm'); SELECT injection_points_wakeup('bitbm25-parallel-after-dsm')");
	$standby->wait_for_event('parallel worker', $OF);
	my $mark = park_mark();
	my ($wpid, $nextblock) = pause_line($log0, $S1);
	is($s->("SELECT backend_type || '|' || leader_pid FROM pg_stat_activity WHERE pid = $wpid"), "parallel worker|$lpid", "(worker) the pause line is the parallel worker's, its leader the session that started the query: S1's next block is $nextblock");
	is(join('|', page_row($t, $nextblock)), "live:segment|$S1", '(worker) the logged block is S1\'s second page in the primary\'s page map');
	my @merged = merge_statement($t, unit_sql($t));
	pop @merged;
	ok((grep { $_ == $S1 } @merged), "(worker) the primary's inserter merge replaced S1 (inputs @merged)");
	my $calls = 0;
	while (retired_pages($t, $S1) ne '' && $calls < 3) { $p->("SELECT bitbm25.test_recycle('${t}_idx'::regclass)"); $calls++ }
	cmp_ok($calls, '<=', 2, "(worker) at most two recycling swaps free S1's pages, with no heap VACUUM ($calls)");
	my @row = reuse_block($t, $nextblock);
	isnt($row[0], 'free', "(worker) inserts reused exactly the logged block $nextblock: it is " . join('|', @row) . ', no longer free');
	isnt($row[1], $S1, '(worker) and not in S1\'s chain');
	catchup_parked($mark);
	$s->("SELECT injection_points_detach('$OF'); SELECT injection_points_wakeup('$OF')");
	$l->query_until(qr/finished/, "\\echo finished\n");
	my $err = $l->{stderr};
	like($err, qr/ERROR:\s+40001: replay reused pages this query was reading; retry/, '(worker) the query fails with SQLSTATE 40001');
	like($err, qr/HINT:.*replica-page-reused/s, '(worker) whose HINT names replica-page-reused');
	$l->{stderr} = '';
	my $n1 = $p->("SELECT count(*) FROM $t WHERE body ==> 'common'");
	is($l->query_safe($count), $n1, '(worker) and the retry is exact');
	$l->quit;
	exact_on_standby("${t}_idx", 'common', '(worker) afterwards');
}
worker_case() if want('worker');

# ---- kind 2 (I6, I9, R32): an analyzed overflow record is pending, the parts' cap is 0, the leader
# does not participate. The leader's view is warm; the worker's claimant read walks the overflow
# chain, and that walk is the one parked. Feedback on: exact, and the run is the worker's by R32's
# rule: EXPLAIN ANALYZE shows built parts and none prepared, the leader session built none, and the
# paused process is the worker of that leader. Feedback off: the pending list is flushed, which
# retires the overflow chain (chain id 0 in the page map), replay's reuse of the logged block
# ends the query in 40001, and the retry is exact. ----
sub overflow_case
{
	my ($feedback) = @_;
	my $t = "mk_$feedback";
	merge_table($t, analyzed => 1, common => 1);
	$p->("INSERT INTO $t (body) VALUES ('common ' || bitbm25.test_entropy_text(555555, 30000))");
	my ($overflow) = $p->("SELECT chain_id FROM bitbm25.test_chains('${t}_idx'::regclass) WHERE kind = 'overflow'");
	ok($overflow, "(kind 2, feedback $feedback) the pending list holds an overflow record: chain $overflow");
	my $count = "SELECT count(*) FROM (SELECT id FROM $t WHERE body ==> 'common' OFFSET 0) x";
	my $n0 = $p->("SELECT count(*) FROM $t WHERE body ==> 'common'");
	$p->("ALTER INDEX ${t}_idx SET (merge_on_insert = false, target_segment_count = 4096)");    # the flush below merges nothing, nor do VACUUMs
	standby_feedback($feedback);
	my ($l, $lpid) = leader_session();
	$l->query_safe('SET bitbm25.parallel_pending_bytes = 0');
	is($l->query_safe($count), $n0, "(kind 2, feedback $feedback) the warm-up run answers $n0: the leader's view reads the overflow row");
	$s->("SELECT injection_points_attach('$OF', 'wait')");
	$l->query_safe("SET bitbm25.test_pause_chain = $overflow; SET bitbm25.test_pause_worker = 1;");
	my $builds0 = $l->query_safe('SELECT bitbm25.test_pending_builds()');
	my $log0 = -s $standby->logfile;
	$l->query_until(qr/started/, "\\echo started\nEXPLAIN (ANALYZE, VERBOSE, FORMAT JSON) $count;\n");
	$standby->wait_for_event('parallel worker', $OF);
	my $mark = park_mark();
	my ($wpid, $nextblock) = pause_line($log0, $overflow);
	is($s->("SELECT backend_type || '|' || leader_pid FROM pg_stat_activity WHERE pid = $wpid"), "parallel worker|$lpid", "(kind 2, feedback $feedback) the paused process is the parallel worker of the leader session; its overflow walk reads block $nextblock next");
	is(join('|', page_row($t, $nextblock)), 'pending|0', "(kind 2, feedback $feedback) the logged block is a page of the pending overflow record's chain before the flush");
	# the primary flushes the pending list: the overflow chain is retired (chain id 0)
	$p->(unit_sql($t));
	is(join('|', page_row($t, $nextblock)), 'retired|0', "(kind 2, feedback $feedback) the flush retired the overflow chain: the logged block is retired under chain id 0");
	if ($feedback eq 'on')
	{
		$p->("VACUUM $t") for 1 .. 2;
		is(join('|', page_row($t, $nextblock)), 'retired|0', '(kind 2, feedback on) two VACUUMs leave it retired: the standby\'s xmin holds the horizon');
		catchup_parked($mark);
		$s->("SELECT injection_points_detach('$OF'); SELECT injection_points_wakeup('$OF')");
		my $out = $l->query_until(qr/finished/, "\\echo finished\n");
		my $err = $l->{stderr};
		$l->{stderr} = '';
		is($err, '', '(kind 2, feedback on) the query ends without an error');
		my $plan = eval { decode_json($out =~ s/^\s*QUERY PLAN\s*-*\s*//r =~ s/\s*finished\s*$//r =~ s/\+\n/\n/gr) };
		ok($plan, '(kind 2, feedback on) EXPLAIN ANALYZE answered: ' . ($@ || 'a plan'));
		my $find; $find = sub { my ($n) = @_; return $n if ($n->{'Custom Plan Provider'} // '') =~ /^bitbm25/; for my $c (@{ $n->{Plans} // [] }) { my $r = $find->($c); return $r if $r } return };
		my $scan = $plan ? $find->($plan->[0]{Plan}) : undef;
		ok($scan, '(kind 2, feedback on) the plan has the parallel bitbm25 scan');
		is($scan->{'Pending Prepared'}, 0, '(kind 2, feedback on) no pending part was prepared (the summed counter over the leader and its workers)') if $scan;
		cmp_ok($scan->{'Pending Built'}, '>', 0, '(kind 2, feedback on) and the worker built the pending part from the range') if $scan;
		is($l->query_safe('SELECT bitbm25.test_pending_builds()') - $builds0, 0, '(kind 2, feedback on) the leader session built none itself');
	}
	else
	{
		my $calls = 0;
		while (join('|', page_row($t, $nextblock)) ne 'free|0' && $calls < 3) { $p->("SELECT bitbm25.test_recycle('${t}_idx'::regclass)"); $calls++ }
		cmp_ok($calls, '<=', 2, "(kind 2, feedback off) at most two recycling swaps free the overflow chain's pages ($calls)");
		my @row = reuse_block($t, $nextblock);
		isnt($row[0], 'free', "(kind 2, feedback off) inserts reused exactly the logged block $nextblock: it is " . join('|', @row) . ', no longer free');
		catchup_parked($mark);
		$s->("SELECT injection_points_detach('$OF'); SELECT injection_points_wakeup('$OF')");
		$l->query_until(qr/finished/, "\\echo finished\n");
		my $err = $l->{stderr};
		$l->{stderr} = '';
		like($err, qr/ERROR:\s+40001: replay reused pages this query was reading; retry/, '(kind 2, feedback off) the query fails with SQLSTATE 40001');
		like($err, qr/HINT:.*replica-page-reused/s, '(kind 2, feedback off) whose HINT names replica-page-reused');
		my $n1 = $p->("SELECT count(*) FROM $t WHERE body ==> 'common'");
		is($l->query_safe($count), $n1, '(kind 2, feedback off) and the retry is exact');
	}
	$l->quit;
	exact_on_standby("${t}_idx", 'common', "(kind 2, feedback $feedback) afterwards");
}
overflow_case($_) for grep { want("kind2_$_") } ('on', 'off');

# ---- core's own conflict, apart (R32): a heap VACUUM on the primary prunes rows the paused reader's
# snapshot needs; with feedback off and max_standby_streaming_delay = 0 the standby cancels the query
# with core's recovery-conflict message, not replica-page-reused, and the retry is exact. ----
sub conflict_case
{
	my $t = 'mx';
	merge_table($t);
	my $S1 = (chain_ids($t))[0];
	my $word = $p->("SELECT split_part(body, ' ', 2) FROM $t WHERE id = 50");
	$p->("ALTER INDEX ${t}_idx SET (target_segment_count = 4096)");    # VACUUM merges nothing: the conflict is the heap's alone
	standby_feedback('off');
	$standby->append_conf('postgresql.conf', 'max_standby_streaming_delay = 0');
	$standby->reload;
	my $log0 = -s $standby->logfile;
	my $r = $standby->background_psql('postgres', on_error_stop => 0);
	$r->query_safe("\\set VERBOSITY verbose\nSELECT injection_points_set_local(); SELECT injection_points_attach('$OF', 'wait'); SET plan_cache_mode = force_generic_plan; SET bitbm25.test_pause_chain = $S1;");
	$r->query_safe("PREPARE s(text) AS SELECT count(*) FROM (SELECT id FROM $t WHERE body ==> \$1 OFFSET 0) x");
	$r->query_until(qr/started/, "\\echo started\nEXECUTE s('$word');\n");
	$standby->wait_for_event('client backend', $OF);
	my $mark = park_mark();
	$p->("DELETE FROM $t WHERE id <= 20");
	$p->("VACUUM $t");
	catchup_parked($mark);
	# (the conflict cancels the reader inside its wait, so there may be no waiter left to wake)
	$standby->psql('postgres', "SELECT injection_points_detach('$OF')");
	$r->query_until(qr/finished/, "\\echo finished\n");
	my $err = $r->{stderr};
	$r->quit;
	like($err, qr/canceling statement due to conflict with recovery/, "(conflict) core's recovery conflict cancels the paused reader");
	unlike($err, qr/replica-page-reused/, '(conflict) and it is not replica-page-reused');
	my $n1 = $p->("SELECT count(*) FROM $t WHERE body ==> '$word'");
	is($s->("SELECT count(*) FROM (SELECT id FROM $t WHERE body ==> '$word' OFFSET 0) x"), $n1, '(conflict) the retry is exact');
	$standby->append_conf('postgresql.conf', 'max_standby_streaming_delay = 600s');
	$standby->reload;
}
conflict_case() if want('conflict');

# ---- counts and aggregates overtaken by an inserter merge: exact for the snapshot ----
sub overtaken
{
	my ($t, $select, $what) = @_;
	my $word = $p->("SELECT split_part(body, ' ', 2) FROM $t WHERE id = 1");
	(my $sql = $select) =~ s/WORD/$word/;
	my $old = $p->($sql);
	$p->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)");
	standby_feedback('off');
	my ($session, $mark) = paused('bitbm25-count-before-vm', "\\set VERBOSITY sqlstate\n$sql");
	$p->(unit_sql($t, $word));
	catchup_parked($mark);
	my ($out, $err) = resumed($session, 'bitbm25-count-before-vm');
	my $new = $p->($sql);
	isnt($new, $old, "($what) the primary's statement changed the answer: $old, then $new");
	is("$out|$err", "$old|", "($what) on the standby, overtaken by the inserter's flush and merge: exact for its snapshot");
	is($s->($sql), $new, "($what) and the same statement after it is exact");
}
if (want('count')) { merge_table('mj'); overtaken('mj', q{SELECT count(*) FROM mj WHERE body ==> 'WORD'}, 'count') }
if (want('aggregate'))
{
$p->(qq{CREATE TABLE mg (id serial, body text, v int DEFAULT 7) WITH (vacuum_truncate = off, autovacuum_enabled = off);
	CREATE INDEX mg_idx ON mg USING bitbm25 (body, v) WITH (max_mutable_segment_size = $LIMIT, pending_analyzed = false)});
$next{mg} = 1;
$p->(unit_sql('mg')) for 1 .. 3;
overtaken('mg', q{SELECT sum(v) || '|' || count(*) FROM mg WHERE body ==> 'WORD'}, 'aggregate');;
}

# ---- a short recovered file (I10, C13): the primary's test_claim_private(idx, 300) commits a claim
# whose 300 extended pages are never written, so a standby made from a backup taken before it
# replays meta.blocks but its file lacks them. Each run is on a fresh standby, so that its
# allocation is the first after promotion: the file is repaired to meta.blocks outside every hold
# before the first hold that records, no hold repairs or extends more than 64 blocks, and a reader
# is never blocked by the session that repairs. ----
sub short_file_case
{
	my ($k) = @_;
	my $t = "sf$k";
	my $limit = $k == 1 ? $LIMIT : 1048576;
	$p->("CREATE TABLE $t (id serial, body text) WITH (vacuum_truncate = off, autovacuum_enabled = off); CREATE INDEX ${t}_idx ON $t USING bitbm25 (body) WITH (max_mutable_segment_size = $limit, pending_analyzed = false)");
	$next{$t} = 1;
	# (at 1 MiB a unit of about 1.4 MB of text makes a segment of about 1.8 MB: two fit the 4 MiB cap, three do not)
	my ($rows, $big) = $k == 1 ? ($UNIT_ROWS, $UNIT_BIG) : (100, 1_220_000);
	my $unit = sub { my ($from, $to) = ($next{$t}, $next{$t} + $rows); $next{$t} = $to + 1; "INSERT INTO $t (body) SELECT bitbm25.test_entropy_text(i, CASE WHEN i = $to THEN $big ELSE 2000 END) FROM generate_series($from, $to) i" };
	$p->($unit->()) for 1 .. 3;
	$p->("ALTER INDEX ${t}_idx SET (merge_on_insert = true)") if $k == 2;
	my $word = $p->("SELECT split_part(body, ' ', 2) FROM $t WHERE id = 1");
	$primary->backup("sf$k");
	my $cap = $p->("SELECT bitbm25.index_info('${t}_idx'::regclass)->'metapage'->>'capacity'");
	$p->("SELECT bitbm25.test_claim_private('${t}_idx'::regclass, 300)");
	my $sb = PostgreSQL::Test::Cluster->new("shortfile$k");
	$sb->init_from_backup($primary, "sf$k", has_streaming => 1);
	$sb->start;
	$primary->wait_for_replay_catchup($sb);
	my $sq = sub { $sb->safe_psql('postgres', $_[0]) };
	my $blocks = sub { split /\|/, $sq->("SELECT pg_relation_size('${t}_idx') / 8192 || '|' || bitbm25.test_blocks('${t}_idx'::regclass)") };
	my ($file, $meta) = $blocks->();
	cmp_ok($file, '<', $meta, "(short file $k) the standby's file has $file blocks, its replayed metapage $meta: the 300 pages were never written");
	$sb->promote;
	$sq->("SELECT 1");
	my $w = $sb->background_psql('postgres', on_error_stop => 0);
	$w->query_safe("\\set VERBOSITY verbose\nSELECT injection_points_set_local()");
	my $wake = sub { my ($point) = @_; $sq->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')") };
	my $reader = sub { $sq->("SET statement_timeout = '30s'; SELECT count(*) FROM $t WHERE body ==> '$word'") };
	my $claims = sub { my ($row) = split /\n/, $w->query_safe('SELECT * FROM bitbm25.measure_claims()'); my @c = split /\|/, $row; return { pre => $c[0], hold => $c[1], maxhold => $c[2], repaired => $c[3], step => $c[4], reads => $c[5] } };
	if ($k == 1)
	{
		$w->query_safe("SELECT injection_points_attach('bitbm25-claim-repaired', 'wait')");
		$w->query_until(qr/started/, "\\echo started\nSELECT claim, holds, total, extended, readback_ok FROM bitbm25.test_write_claimed('${t}_idx'::regclass, 65 * $cap);\n");
		$sb->wait_for_event('client backend', 'bitbm25-claim-repaired');
		my ($f, $m) = $blocks->();
		cmp_ok($f, '>=', $m, "(short file 1) at bitbm25-claim-repaired, before the first hold that records, the file ($f blocks) has reached meta.blocks ($m)");
		cmp_ok($reader->(), '>=', 1, '(short file 1) and a reader\'s query completes while the repairing session is parked');
		$wake->('bitbm25-claim-repaired');
		my $out = $w->query_until(qr/finished/, "\\echo finished\n");
		is($w->{stderr}, '', '(short file 1) the claim completes');
		$w->{stderr} = '';
		like($out, qr/\|t\s/, '(short file 1) and what it wrote reads back');
		my $c = $claims->();
		is($c->{repaired}, 0, '(short file 1) no hold repaired a block');
		cmp_ok($c->{step}, '<=', 64, "(short file 1) no repair step was above 64 ($c->{step})");
		cmp_ok($c->{step}, '>', 0, '(short file 1) and the repair happened here');
		cmp_ok($c->{maxhold}, '<=', 64, "(short file 1) no hold extended more than 64 blocks ($c->{maxhold})");
	}
	else
	{
		$w->query_safe("SELECT injection_points_attach('bitbm25-append-repaired', 'wait'); SELECT injection_points_attach('bitbm25-merge-claim-repaired', 'wait');");
		$w->query_until(qr/started/, "\\echo started\n" . $unit->() . ";\n");
		$sb->wait_for_event('client backend', 'bitbm25-append-repaired');
		my ($f, $m) = $blocks->();
		cmp_ok($f, '>=', $m, "(short file 2) at the append's own point, after its repair and before pending::link locks the metapage again, the file ($f blocks) has reached meta.blocks ($m)");
		cmp_ok($reader->(), '>=', 1, '(short file 2) and a reader\'s query completes while the appending session is parked');
		$wake->('bitbm25-append-repaired');
		$sb->wait_for_event('client backend', 'bitbm25-merge-claim-repaired');
		my ($f2, $m2) = $blocks->();
		cmp_ok($f2, '>=', $m2, "(short file 2) at the merge claim's own point the file ($f2 blocks) is still at or past meta.blocks ($m2): the claim has nothing to repair");
		$wake->('bitbm25-merge-claim-repaired');
		$w->query_until(qr/finished/, "\\echo finished\n");
		is($w->{stderr}, '', '(short file 2) the statement completes');
		$w->{stderr} = '';
		my $c = $claims->();
		my $last = decode_json($w->query_safe('SELECT row_to_json(r)::text FROM (SELECT outcome, output_bytes FROM bitbm25.test_last_merge()) r'));
		is($last->{outcome}, 'merged', '(short file 2) its inserter merge published');
		cmp_ok($last->{output_bytes}, '>', 64 * $cap, "(short file 2) over 64 pages: $last->{output_bytes} bytes at $cap a page");
		is($c->{repaired}, 0, '(short file 2) no hold repaired a block');
		cmp_ok($c->{step}, '<=', 64, "(short file 2) no repair step was above 64 ($c->{step})");
		cmp_ok($c->{step}, '>', 0, '(short file 2) and the append repaired the file');
		cmp_ok($c->{maxhold}, '<=', 64, "(short file 2) no hold extended more than 64 blocks ($c->{maxhold})");
		cmp_ok($c->{reads}, '>=', 1, '(short file 2) the append read the file\'s length for its new page');
	}
	is($sq->("SELECT bitbm25.test_check('${t}_idx'::regclass, '$word')"), 'ok', "(short file $k) the promoted server answers as its heap does");
	$sq->("SELECT bitbm25.verify('${t}_idx'::regclass)");
	$w->quit;
	$sb->stop;
}
short_file_case($_) for grep { want("short$_") } (1, 2);


# count on standby: Task 25's three cases
$p->(qq{
	CREATE TABLE k (id int, body text) WITH (vacuum_truncate = off);
	INSERT INTO k SELECT g, 'apple ' || g FROM generate_series(1, 2000) g;
	CREATE INDEX k_idx ON k USING bitbm25 (body) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
	CREATE TABLE j (id int, body text) WITH (vacuum_truncate = off);
	INSERT INTO j SELECT g, 'apple ' || g FROM generate_series(1, 2000) g;
	CREATE INDEX j_idx ON j USING bitbm25 (body) WITH (tokenizer = 'whitespace');
});
$p->('VACUUM k'); $p->('VACUUM j');
sub stale_count {
	my ($table, $before, $during) = @_;
	$p->($before);
	$primary->wait_for_replay_catchup($standby);
	my ($session, $mark) = paused('bitbm25-count-before-vm', "\\set VERBOSITY sqlstate\nSELECT count(*) FROM $table WHERE body ==> 'apple'");
	$p->($during);
	catchup_parked($mark);
	return resumed($session, 'bitbm25-count-before-vm');
}
my ($out, $err) = stale_count('k', 'DELETE FROM k WHERE id % 4 = 0', 'VACUUM k');
is("$out|$err", '1500|', 'count on standby, exclusions only: exact');
($out, $err) = stale_count('j', 'DELETE FROM j WHERE id % 4 = 0', 'VACUUM j');
is("$out|$err", '1500|', 'count on standby, a merge: exact');
($out, $err) = stale_count('k', q{INSERT INTO k SELECT g, 'apple ' || g FROM generate_series(3001, 3100) g; DELETE FROM k WHERE id > 3000}, 'VACUUM k');
is("$out|$err", '1500|', 'count on standby, a flush: exact');

# an aggregate on the standby during replayed VACUUM: exact
$p->(qq{
	CREATE TABLE ka (id int, body text, v int) WITH (vacuum_truncate = off);
	INSERT INTO ka SELECT g, 'apple ' || g, g FROM generate_series(1, 2000) g;
	CREATE INDEX ka_idx ON ka USING bitbm25 (body, v) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
});
$p->('VACUUM ka');
$p->('DELETE FROM ka WHERE id % 4 = 0');
$primary->wait_for_replay_catchup($standby);
my ($agg, $agg_mark) = paused('bitbm25-count-before-vm', "\\set VERBOSITY sqlstate\nSELECT sum(v), count(*) FROM ka WHERE body ==> 'apple'");
$p->('VACUUM ka');
catchup_parked($agg_mark);
($out, $err) = resumed($agg, 'bitbm25-count-before-vm');
my $want = $s->(q{SELECT sum(v) || '|' || count(*) FROM (SELECT v FROM ka WHERE body ==> 'apple' OFFSET 0) x});
is("$out|$err", "$want|", 'aggregate on standby during VACUUM: exact');

# percentile_cont in the index on the standby, in a new backend: the server's rounding is asked
# read-only (recovery assigns no transaction id)
my $pct = q{SELECT percentile_cont(0.3) WITHIN GROUP (ORDER BY v) FROM ka WHERE body ==> 'apple'};
like($s->("EXPLAIN (COSTS OFF) $pct"), qr/bitbm25 count/, 'percentile_cont on the standby is computed in the index');
is($s->($pct), $s->("SET bitbm25.enable_aggregate_scan = off; $pct"), 'percentile_cont on the standby equals Postgres\'s');

# A claim in flight on the primary when the standby takes over. Extending a file is not in the
# WAL: the claimed blocks, never written, are past the end of the standby's file, though its
# metapage has them handed out.
$p->(qq{
	CREATE TABLE w (id int, body text);
	CREATE INDEX w_idx ON w USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072);
	INSERT INTO w SELECT $rows FROM generate_series(1, 500) g;
});
my $writer = $primary->background_psql('postgres', on_error_stop => 0);
$writer->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-flush-after-claim', 'wait');");
$writer->query_until(qr/started/, "\\echo started\nINSERT INTO w VALUES (0, repeat('big ', 40000));\n");
$primary->wait_for_event('client backend', 'bitbm25-flush-after-claim');
$p->('CREATE TABLE wal_flush (x int)');    # a commit, which flushes the WAL that holds the claim

# promotion wipes cache
my $stamp = $standby->data_dir . '/bitbm25_cache/STAMP';
my $before = slurp_file($stamp);
open(my $fh, '>', $standby->data_dir . '/bitbm25_cache/old-marker') or die; close($fh);
$primary->wait_for_replay_catchup($standby);
$standby->promote;
is($s->(q{SELECT bitbm25.test_check('t_idx'::regclass, 'a1')}), 'ok', 'promotion wipes cache: results are exact on the new timeline');
isnt(slurp_file($stamp), $before, 'the cache is stamped with the new timeline');
ok(!-e $standby->data_dir . '/bitbm25_cache/old-marker', 'and what the old timeline cached is gone');
$s->("INSERT INTO t SELECT $rows FROM generate_series(900001, 900100) g; VACUUM t;");
is($s->(q{SELECT bitbm25.test_check('t_idx'::regclass, 'a1 OR b2')}), 'ok', 'and the promoted server writes and vacuums');

# the promoted server writes on: no block gets two owners, none is lost
my ($size, $handed_out) = split /\|/, $s->(q{SELECT pg_relation_size('w_idx') / 8192, bitbm25.test_blocks('w_idx'::regclass)});
cmp_ok($size, '<', $handed_out, "after promotion w_idx's file has $size blocks and its metapage has handed out $handed_out");
# (a snapshot from before the writes: what they retire stays retired)
my $reader = $standby->background_psql('postgres');
$reader->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM w;');
$s->("INSERT INTO w SELECT $rows FROM generate_series(1001, 1600) g");
$s->("INSERT INTO w VALUES (-1, repeat('big ', 40000))");
$s->('VACUUM w');
is($s->(q{SELECT unaccounted || ' ' || in_flight FROM bitbm25.test_page_accounting('w_idx'::regclass)}), '0 0', 'the pending pages it took were not the dead claim\'s: none is both retired and free');
$reader->query_safe('COMMIT');
$reader->quit;
$s->("INSERT INTO w SELECT $rows FROM generate_series(2001, 2600) g");
is($s->(q{SELECT unaccounted || ' ' || in_flight FROM bitbm25.test_page_accounting('w_idx'::regclass)}), '0 0', 'every block of it is accounted for, once');
is($s->(q{SELECT bitbm25.test_check('w_idx'::regclass, 'a1 OR big')}), 'ok', 'and its results are exact');
$s->(q{SELECT bitbm25.verify('w_idx'::regclass)});
$standby->stop;
$primary->stop('immediate');
eval { $writer->quit };
done_testing();
