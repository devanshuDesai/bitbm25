# Replicas (spec "Replicas and crash recovery"): a standby replays the index's pages and builds its
# own cache files. Its answers are exact, or the query is cancelled as a serialization failure
# (SQLSTATE 40001) for the client to retry: never wrong.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $primary = PostgreSQL::Test::Cluster->new('primary');
$primary->init(allows_streaming => 1);
$primary->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'");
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
$standby->append_conf('postgresql.conf', "hot_standby_feedback = off\nwal_receiver_status_interval = 1s\nmax_standby_streaming_delay = 600s");
$standby->start;
my $s = sub { $standby->safe_psql('postgres', $_[0]) };
my @queries = ('a1', 'a2 b3', 'a0 OR c7', '[b1, b2] AND NOT a3', 'c250 OR c251');
sub exact {
	my ($label, $index) = @_;
	# to the insert position: VACUUM's flush writes WAL with no xid, which commit doesn't flush
	$primary->wait_for_catchup($standby, 'replay', $primary->lsn('insert'));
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

# A query on the standby, started in the background and paused at an injection point of its own.
sub paused {
	my ($point, $query) = @_;
	my $session = $standby->background_psql('postgres', on_error_stop => 0);
	$session->query_safe("SELECT injection_points_set_local(); SELECT injection_points_attach('$point', 'wait');");
	$session->query_until(qr/started/, "\\echo started\n$query;\n");
	$standby->wait_for_event('client backend', $point);
	return $session;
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
# The primary replaces u's segment, lets its pages be recycled, and writes over them. Nothing here
# conflicts with the paused query's snapshot in Postgres's own eyes: VACUUM only sees rows that
# snapshot sees too, and the rows inserted afterwards are flushed by their inserts, not vacuumed.
sub reuse_pages {
	$p->('VACUUM u');                       # flushes, and merges every segment: the old chains are retired
	$p->('SELECT pg_current_xact_id()');
	$p->('VACUUM u');                       # recycles them, if no snapshot it knows of may read them
	$p->("INSERT INTO u SELECT $rows FROM generate_series(90001, 130000) g");    # flushes take the free pages
	$primary->wait_for_replay_catchup($standby);
}
my $search = q{SELECT count(*) FROM (SELECT id FROM u WHERE body ==> 'a1' OFFSET 0) x};
for my $feedback ('off', 'on') {
	$p->(qq{
		DROP TABLE IF EXISTS u;
		CREATE TABLE u (id int, body text);
		INSERT INTO u SELECT $rows FROM generate_series(1, 30000) g;
		CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace');
		INSERT INTO u SELECT $rows FROM generate_series(50001, 80000) g;
	});
	$standby->append_conf('postgresql.conf', "hot_standby_feedback = $feedback");
	$standby->reload;
	$primary->wait_for_replay_catchup($standby);
	# the standby's first read of a segment copies its chain to a cache file: paused after one page
	# (a generic plan: its ==> has a parameter, so planning reads no segment statistics and the
	# first read is the execution's, under its snapshot)
	my $session = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\nSET plan_cache_mode = force_generic_plan;\nPREPARE s(text) AS SELECT count(*) FROM (SELECT id FROM u WHERE body ==> \$1 OFFSET 0) x;\nEXECUTE s('a1')");
	my $wanted = $feedback eq 'on' ? 'IS NOT NULL' : 'IS NULL';
	$primary->poll_query_until('postgres', "SELECT backend_xmin $wanted FROM pg_stat_replication") or die "feedback is not $feedback";
	reuse_pages();
	my ($out, $err) = resumed($session, 'bitbm25-chain-after-first-page');
	if ($feedback eq 'off') {
		like($err, qr/ERROR:\s+40001: replay reused pages this query was reading; retry/, 'reuse cancels: the standby query fails with SQLSTATE 40001');
		is($s->($search), '20000', 'and its retry answers for the new state');
	} else {
		is("$out|$err", '12000|', 'feedback prevents cancel: the paused query answers for the state it began with');
	}
	exact("with hot_standby_feedback = $feedback, afterwards", 'u_idx');
}
$standby->append_conf('postgresql.conf', "hot_standby_feedback = off");
$standby->reload;

# verify on the standby while replay reuses a segment's pages (B1): a retry, 40001, as every
# reader's; never index-corrupted, whose hint sends the operator to REINDEX a sound index
$p->(qq{
	DROP TABLE u;
	CREATE TABLE u (id int, body text);
	INSERT INTO u SELECT $rows FROM generate_series(1, 30000) g;
	CREATE INDEX u_idx ON u USING bitbm25 (body) WITH (tokenizer = 'whitespace');
	INSERT INTO u SELECT $rows FROM generate_series(50001, 80000) g;
});
$primary->wait_for_replay_catchup($standby);
my $verify = paused('bitbm25-chain-after-first-page', "\\set VERBOSITY verbose\nSELECT bitbm25.verify('u_idx'::regclass)");
$primary->poll_query_until('postgres', "SELECT backend_xmin IS NULL FROM pg_stat_replication") or die "feedback is not off";
reuse_pages();
my ($vout, $verr) = resumed($verify, 'bitbm25-chain-after-first-page');
like($verr, qr/ERROR:\s+40001: replay reused pages this query was reading; retry/, 'verify on a standby during reuse: SQLSTATE 40001');
unlike($verr, qr/XX001|REINDEX/, 'and no report of corruption');
$s->(q{SELECT bitbm25.verify('u_idx'::regclass)});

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
	my $session = paused('bitbm25-count-before-vm', "\\set VERBOSITY sqlstate\nSELECT count(*) FROM $table WHERE body ==> 'apple'");
	$p->($during);
	$primary->wait_for_replay_catchup($standby);
	return resumed($session, 'bitbm25-count-before-vm');
}
my ($out, $err) = stale_count('k', 'DELETE FROM k WHERE id % 4 = 0', 'VACUUM k');
is("$out|$err", '1500|', 'count on standby, exclusions only: exact');
($out, $err) = stale_count('j', 'DELETE FROM j WHERE id % 4 = 0', 'VACUUM j');
like($err, qr/ERROR:\s+40001/, 'count on standby, a merge: cancelled with 40001');
is($s->(q{SELECT count(*) FROM j WHERE body ==> 'apple'}), '1500', 'and the retry is exact');
($out, $err) = stale_count('k', q{INSERT INTO k SELECT g, 'apple ' || g FROM generate_series(3001, 3100) g; DELETE FROM k WHERE id > 3000}, 'VACUUM k');
like($err, qr/ERROR:\s+40001/, 'count on standby, a flush: cancelled with 40001');
is($s->(q{SELECT count(*) FROM k WHERE body ==> 'apple'}), '1500', 'and the retry is exact');

# an aggregate on the standby during replayed VACUUM: exact, or 40001
$p->(qq{
	CREATE TABLE ka (id int, body text, v int) WITH (vacuum_truncate = off);
	INSERT INTO ka SELECT g, 'apple ' || g, g FROM generate_series(1, 2000) g;
	CREATE INDEX ka_idx ON ka USING bitbm25 (body, v) WITH (tokenizer = 'whitespace', dead_percent_threshold = 1);
});
$p->('VACUUM ka');
$p->('DELETE FROM ka WHERE id % 4 = 0');
$primary->wait_for_replay_catchup($standby);
my $agg = paused('bitbm25-count-before-vm', "\\set VERBOSITY sqlstate\nSELECT sum(v), count(*) FROM ka WHERE body ==> 'apple'");
$p->('VACUUM ka');
$primary->wait_for_replay_catchup($standby);
($out, $err) = resumed($agg, 'bitbm25-count-before-vm');
my $want = $s->(q{SELECT sum(v) || '|' || count(*) FROM (SELECT v FROM ka WHERE body ==> 'apple' OFFSET 0) x});
ok($err =~ /ERROR:\s+40001/ || "$out" eq $want, "aggregate on standby during VACUUM: exact or 40001 ($out$err vs $want)");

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
