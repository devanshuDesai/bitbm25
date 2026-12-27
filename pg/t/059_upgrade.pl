# The upgrade rule (docs/upgrading.md): one build of pg_bitbm25 writes a server's indexes at a time.
# A backend whose build differs from that of a live backend already allowed to write refuses every
# index write with restart-required (SQLSTATE 55006), and serial reads go on; the refusal ends when those
# backends are gone, by turnover or a restart. A second build is simulated in one library by
# bitbm25.test_build_id (test builds), set before the session's first write: (a) turnover, (b) a
# restart, (c) a crashed backend and the crash restart, (e) a record whose backend exited without
# removing it, (f) the first check's cost, (g) two builds in one backend, (h) a parallel worker that
# loaded another build than its leader (bitbm25.test_worker_build_id), (i) the way back to 0.1.0 that
# docs/upgrading.md gives (skipped unless BITBM25_PREV_INSTALL is an install of 0.1.0), (j) an earlier
# build writing this build's index in between (BITBM25_PREV_INSTALL's: 0.1.0, or any later one, so run it
# with each that matters), (k) ALTER EXTENSION UPDATE, which leaves the catalog as CREATE EXTENSION
# makes it (from 0.1.0's own files too, with BITBM25_PREV_INSTALL an install of them). (d) swaps two real
# libraries that differ only in their build ID in a private install; it is skipped without
# BITBM25_TWO_BUILDS, a directory holding that install (install/, a copy of pgrx's PG 18 install with
# this tree installed into it) and the two libraries (a.<dylib|so>, b.<dylib|so>: install twice,
# touching pg/build.rs between, and copy the installed library each time). T59_CASES=<regex on a
# case's letter> runs the matching cases only (a development aid: a full run has no setting).
use strict;
use warnings FATAL => 'all';
use File::Basename;
use File::Copy;
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $cases = $ENV{T59_CASES};
sub wanted { return !defined $cases || $_[0] =~ /$cases/ }

my $b_id = 'b' x 32;    # the simulated build B
my $refused = qr/ERROR:  55006: bitbm25 index "\w+" can't be written while backends run another build of pg_bitbm25\n.*HINT:  Restart Postgres to finish the upgrade\..*See bitbm25 error restart-required\./s;
my $setup = q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text);
	INSERT INTO t SELECT g, 'word' || g FROM generate_series(1, 100) g;
	CREATE INDEX t_idx ON t USING bitbm25 (body);
	CREATE TABLE u (id int, body text);
	INSERT INTO u SELECT g, 'word' || g FROM generate_series(1, 100) g;
	CREATE INDEX u_idx ON u USING bitbm25 (body);
	CREATE TABLE p (id int, body text) WITH (parallel_workers = 2);
	INSERT INTO p SELECT g, 'word' || g % 10 FROM generate_series(1, 20000) g;
	CREATE INDEX p_idx ON p USING bitbm25 (body) WITH (target_segment_count = 4);
	ANALYZE p;
};
# A worker's refusal, for `$what` (scan or index build).
sub worker_refused { my ($what) = @_; return qr/ERROR:  55006: a parallel worker of a bitbm25 $what runs another build of pg_bitbm25 than its leader\n.*See bitbm25 error restart-required\./s }
# Parallel plans, with no leader to answer for a worker that returns nothing; the answer of a query
# whose rows only a parallel scan's workers then produce.
my $parallel = q{SET max_parallel_workers_per_gather = 2; SET parallel_setup_cost = 0; SET parallel_tuple_cost = 0;
SET min_parallel_table_scan_size = 0; SET bitbm25.max_parallel_workers = 2; SET bitbm25.parallel_min_matches = 0;
SET parallel_leader_participation = off; SET maintenance_work_mem = '96MB'; SET max_parallel_maintenance_workers = 2;};
my $digest = q{SELECT count(*) || ':' || md5(string_agg(id::text, ',' ORDER BY id)) FROM (SELECT id FROM p WHERE body ==> 'word3') x};

# A session of `$node` (a new backend, so the build its library has, or `$id`'s), with errors shown
# with their SQLSTATE.
sub session
{
	my ($node, $id) = @_;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->query_safe('\set VERBOSITY verbose');
	$s->query_safe("SET bitbm25.test_build_id = '$id'") if defined $id;
	return $s;
}
# What `$sql` printed on `$s`'s stderr: '' when it succeeded.
sub try
{
	my ($s, $sql) = @_;
	$s->{stderr} = '';
	$s->query($sql);
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}
sub pid { return $_[0]->query_safe('SELECT pg_backend_pid()') }
# Ends `$s`'s backend and waits until the server no longer lists it.
sub quit
{
	my ($node, $s) = @_;
	my $pid = pid($s);
	$s->quit;
	$node->poll_query_until('postgres', "SELECT count(*) = 0 FROM pg_stat_activity WHERE pid = $pid") or die "backend $pid did not exit";
}
# The build registry's records, `pid:build` each, sorted (test builds).
sub records { return $_[0]->safe_psql('postgres', q{SELECT string_agg(pid || ':' || build, ' ' ORDER BY pid) FROM bitbm25.test_build_registry()}) }

my $node = PostgreSQL::Test::Cluster->new('builds');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nrestart_after_crash = on");
$node->start;
$node->safe_psql('postgres', $setup);
my $n = 100;
sub row { $n++; return "INSERT INTO t VALUES ($n, 'word$n')" }

# (a) turnover: build B refuses every write while a session of A that wrote is open, and reads; A
# writes on; once that session has ended B writes, and then a new session of A refuses.
if (wanted('a'))
{
	my $a = session($node);
	is(try($a, row()), '', '(a) build A writes');
	my $apid = pid($a);
	my $b = session($node, $b_id);
	like(try($b, row()), $refused, "(a) build B's insert is refused while A's session is open");
	like(try($b, q{CREATE INDEX t_b ON t USING bitbm25 (body)}), $refused, "(a) and its CREATE INDEX");
	# t has the dead rows of B's refused inserts, so VACUUM deletes from the index first; u has none,
	# so it goes straight to the cleanup, which flushes and merges
	my $deleting = try($b, q{VACUUM t});
	like($deleting, $refused, "(a) and its VACUUM of a table with dead rows");
	like($deleting, qr/CONTEXT:  while vacuuming index "t_idx" of relation "public\.t"/, '(a) refused at the bulk delete');
	my $cleaning = try($b, q{VACUUM u});
	like($cleaning, $refused, "(a) and its VACUUM of a table with none");
	like($cleaning, qr/CONTEXT:  while cleaning up index "u_idx" of relation "public\.u"/, '(a) refused at the cleanup');
	like(try($b, row()), qr/DETAIL:  This backend runs pg_bitbm25 \S+ \(build $b_id\); backend $apid runs pg_bitbm25 \S+ \(build [0-9a-f]{32}\) and may write\./, "(a) the refusal names both builds and A's backend");
	is($b->query_safe(q{SELECT count(*) FROM t WHERE body ==> 'word7'}), '1', '(a) B reads');
	is(try($a, row()), '', "(a) A's insert still works");
	quit($node, $a);
	is(try($b, row()), '', "(a) once A's session has ended, B's insert works");
	is(try($b, q{VACUUM t}), '', '(a) and its VACUUM');
	my $a2 = session($node);
	like(try($a2, row()), $refused, '(a) now B writes, a new session of A is refused');
	is($a2->query_safe(q{SELECT count(*) FROM t WHERE body ==> 'word7'}), '1', '(a) and reads');
	quit($node, $a2);
	quit($node, $b);
}

# (b) a restart: what the procedure does after installing the new files.
if (wanted('b'))
{
	my $a = session($node);
	is(try($a, row()), '', '(b) build A writes');
	my $b = session($node, $b_id);
	like(try($b, row()), $refused, "(b) build B is refused while A's session is open");
	$node->restart;
	eval { $a->quit };
	eval { $b->quit };
	my $b2 = session($node, $b_id);
	is(try($b2, row()), '', '(b) after a restart, B writes');
	quit($node, $b2);
}

# (c) A's backend killed: the postmaster's crash restart ends every backend, and B writes after it.
if (wanted('c'))
{
	my $a = session($node);
	is(try($a, row()), '', '(c) build A writes');
	my $apid = pid($a);
	my $b = session($node, $b_id);
	like(try($b, row()), $refused, "(c) build B is refused while A's session is open");
	# a connection can succeed after the kill and before the postmaster has noticed it: wait until
	# it says it starts over, from where no session of the old shared memory is left
	my $at = -s $node->logfile;
	kill 'KILL', $apid;
	$node->wait_for_log(qr/all server processes terminated; reinitializing/, $at);
	eval { $a->quit };
	eval { $b->quit };
	ok($node->poll_query_until('postgres', undef, ''), '(c) the postmaster restarted the server after the kill');
	my $b2 = session($node, $b_id);
	is(try($b2, row()), '', "(c) after the crash restart, B writes");
	quit($node, $b2);
}

# (e) a record whose backend exited without removing it (bitbm25.test_skip_build_unregister) is no
# live backend's, so it refuses nothing.
if (wanted('e'))
{
	my $a = session($node);
	$a->query_safe('SET bitbm25.test_skip_build_unregister = on');
	is(try($a, row()), '', '(e) build A writes');
	my $apid = pid($a);
	quit($node, $a);
	like(records($node), qr/(^| )$apid:/, "(e) A's record stays after its backend exited");
	my $b = session($node, $b_id);
	is(try($b, row()), '', "(e) B writes: the record's backend is gone");
	quit($node, $b);
}

# (f) the first check's cost, once per backend: the registry's attach (the DSM registry itself is
# attached already in test builds, by the measure builds' scratch meter at load), its lock and a
# scan of its slots, one per PGPROC; then the same check again, attached. Noted, not judged.
if (wanted('f'))
{
	my (@first, @again, $slots);
	for (1 .. 20)
	{
		my ($f, $g, $s) = split /\|/, $node->safe_psql('postgres', q{SELECT first_us, again_us, slots FROM bitbm25.test_build_check_cost()});
		push @first, $f;
		push @again, $g;
		$slots = $s;
	}
	my $median = sub { my @v = sort { $a <=> $b } @_; return $v[$#v / 2] };
	note sprintf('(f) the first check in a new backend: median %.1f us (min %.1f, max %.1f) over 20 backends; the check again in the same backend: median %.1f us; %d slots',
		$median->(@first), (sort { $a <=> $b } @first)[0], (sort { $a <=> $b } @first)[-1], $median->(@again), $slots);
	is(scalar(grep { defined && /^[0-9.e-]+$/ } @first, @again), 40, '(f) the check ran twice in each of 20 new backends, unrefused (its times are noted, not judged)');
}

# (g) two builds in one backend (a library loaded again from another path keeps flags of its own):
# the second is refused by the record of the first, its own backend's.
if (wanted('g'))
{
	my $a = session($node);
	is(try($a, row()), '', '(g) build A writes');
	my $apid = pid($a);
	is(try($a, q{DO $$ BEGIN PERFORM bitbm25.test_second_build_write('t_idx'::regclass); END $$}), '', '(g) the same build checks again and may write');
	$a->query_safe("SET bitbm25.test_build_id = '$b_id'");
	my $err = try($a, q{SELECT bitbm25.test_second_build_write('t_idx'::regclass)});
	like($err, $refused, '(g) build B in the same backend is refused');
	like($err, qr/backend $apid runs pg_bitbm25 /, "(g) by its own backend's record of A");
	quit($node, $a);
}

# (h) a parallel worker loads the library when it starts, so after new files are installed an older
# leader's workers run the new build. A worker of another build refuses the scan or the index build
# rather than read the state its leader shares, and never leaves its rows out.
if (wanted('h'))
{
	my $want = $node->safe_psql('postgres', "SET max_parallel_workers_per_gather = 0; $digest");
	like($want, qr/^2000:/, '(h) the serial answer has 2,000 rows');
	my $a = session($node);
	$a->query_safe($parallel);
	my $plan = $a->query_safe("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) $digest");
	like($plan, qr/Workers Launched: 2\b.*Parallel Custom Scan \(bitbm25\)/s, '(h) the query runs in two workers');
	is($a->query_safe($digest), $want, '(h) workers of the leader\'s build answer as the serial plan does');
	$a->query_safe('SET bitbm25.build_summary_min_duration = 0');
	like(try($a, q{CREATE INDEX p_same ON p USING bitbm25 (body)}), qr/^(?!.*ERROR).*, 2 workers, /s, "(h) and build an index");
	# p_same may have too few segments for a parallel scan, and the planner may choose it
	$a->query_safe('DROP INDEX p_same');
	$a->query_safe("SET bitbm25.test_worker_build_id = '$b_id'");
	like($a->query_safe("EXPLAIN (COSTS OFF) $digest"), qr/Workers Planned: 2\b.*Parallel Custom Scan \(bitbm25\)/s, '(h) the query is still planned for two workers');
	like(try($a, $digest), worker_refused('scan'), "(h) another build's workers refuse the scan");
	like(try($a, q{CREATE INDEX p_other ON p USING bitbm25 (body)}), worker_refused('index build'), '(h) and the index build');
	is($node->safe_psql('postgres', q{SELECT to_regclass('p_other') IS NULL}), 't', '(h) which leaves no index');
	quit($node, $a);
}
$node->stop;

# (d) two real libraries that differ only in their build ID: the installed library replaced (a new
# file renamed over it, as an installer does) while a session that loaded A stays open.
SKIP:
{
	my $dir = $ENV{BITBM25_TWO_BUILDS};
	skip 'BITBM25_TWO_BUILDS is not set (a private install and two libraries that differ only in their build ID)', 11 unless $dir && wanted('d');
	my $install = "$dir/install";
	my $libdir = `$install/bin/pg_config --pkglibdir`;
	chomp $libdir;
	my ($ext) = grep { -e "$dir/a.$_" } qw(dylib so);
	die "no a.dylib or a.so in $dir" unless $ext;
	my $put = sub {
		my ($which) = @_;
		copy("$dir/$which.$ext", "$libdir/pg_bitbm25.$ext.new") or die "copy: $!";
		rename("$libdir/pg_bitbm25.$ext.new", "$libdir/pg_bitbm25.$ext") or die "rename: $!";
	};
	$put->('a');
	my $two = PostgreSQL::Test::Cluster->new('two_builds', install_path => $install);
	$two->init;
	$two->append_conf('postgresql.conf', 'autovacuum = off');
	$two->start;
	$two->safe_psql('postgres', $setup);
	my $a = session($two);
	is(try($a, row()), '', '(d) library A writes');
	my $apid = pid($a);
	$put->('b');
	my $b = session($two);
	my $err = try($b, row());
	like($err, $refused, "(d) a new session loads library B, and its insert is refused while A's session is open");
	my ($mine, $theirs) = $err =~ /This backend runs pg_bitbm25 \S+ \(build ([0-9a-f]{32})\); backend $apid runs pg_bitbm25 \S+ \(build ([0-9a-f]{32})\)/;
	ok(defined $theirs && $mine ne $theirs, "(d) the refusal names two build IDs: B's $mine, A's " . ($theirs // 'none'));
	like(try($b, q{CREATE INDEX t_b ON t USING bitbm25 (body)}), $refused, "(d) and B's CREATE INDEX");
	like(try($b, q{VACUUM t}), $refused, "(d) and B's VACUUM");
	is(try($a, row()), '', "(d) A's insert still works");
	$a->query_safe($parallel);
	like(try($a, $digest), worker_refused('scan'), "(d) A's parallel query starts workers that load library B, and they refuse it");
	like(try($a, q{CREATE INDEX p_a ON p USING bitbm25 (body)}), worker_refused('index build'), "(d) and A's parallel index build");
	quit($two, $a);
	is(try($b, row()), '', "(d) once A's session has ended, B's insert works");
	$two->restart;
	eval { $b->quit };
	my $b2 = session($two);
	is(try($b2, row()), '', '(d) after a restart, B writes');
	is($b2->query_safe(q{SELECT count(*) FROM t WHERE body ==> 'word7'}), '1', '(d) and reads what A wrote');
	quit($two, $b2);
	$two->stop;
}

# (i) the way back to 0.1.0 (docs/upgrading.md): drop the extension with its indexes under this build,
# put the old files back (here, start the old install on the same data), create both again. The indexes
# are created by what the page's own query returned, run as it is.
SKIP:
{
	my $prev = $ENV{BITBM25_PREV_INSTALL};
	my ($version) = $prev ? slurp_file(`$prev/bin/pg_config --sharedir` =~ s/\n//r . '/extension/pg_bitbm25.control') =~ /default_version = '(.*?)'/ : ();
	skip 'BITBM25_PREV_INSTALL is not set to an install of 0.1.0', 10 unless ($version // '') eq '0.1.0' && wanted('i');
	my $new = PostgreSQL::Test::Cluster->new('back_new');
	$new->init(allows_streaming => 1);
	$new->append_conf('postgresql.conf', 'autovacuum = off');
	$new->start;
	$new->safe_psql('postgres', $setup);
	$new->safe_psql('postgres', q{
		CREATE TABLE q (id int, body text) PARTITION BY RANGE (id);
		CREATE TABLE q_low PARTITION OF q FOR VALUES FROM (1) TO (51);
		CREATE TABLE q_high PARTITION OF q FOR VALUES FROM (51) TO (101);
		INSERT INTO q SELECT g, 'word' || g % 10 FROM generate_series(1, 100) g;
		CREATE INDEX q_idx ON q USING bitbm25 (body);
	});
	my ($query) = slurp_file(dirname(__FILE__) . '/../docs/upgrading.md') =~ /^## Going back to 0\.1\.0\n.*?```sql\n(.*?)```/ms or die 'no query in docs/upgrading.md';
	my $definitions = $new->safe_psql('postgres', $query);
	$new->safe_psql('postgres', 'DROP EXTENSION pg_bitbm25 CASCADE');
	is($new->safe_psql('postgres', q{SELECT count(*) FROM t}), '100', '(i) the drop leaves the table');
	is($new->safe_psql('postgres', q{SELECT to_regclass('t_idx') IS NULL}), 't', '(i) and takes its index');
	$new->backup('back');
	$new->stop;
	my $old = PostgreSQL::Test::Cluster->new('back_old', install_path => $prev);
	$old->init_from_backup($new, 'back');
	$old->start;
	$old->safe_psql('postgres', 'CREATE EXTENSION pg_bitbm25');
	$old->safe_psql('postgres', $definitions);
	is($old->safe_psql('postgres', q{SELECT extversion FROM pg_extension WHERE extname = 'pg_bitbm25'}), '0.1.0', '(i) the old files give 0.1.0');
	for my $option (qw(merge_on_insert pending_analyzed))
	{
		my ($ret, $out, $err) = $old->psql('postgres', "CREATE INDEX ON t USING bitbm25 (body) WITH ($option = true)");
		like($err, qr/unrecognized parameter "$option"/, "(i) which has no $option");
	}
	is($old->safe_psql('postgres', q{SELECT indisvalid FROM pg_index WHERE indexrelid = 'q_idx'::regclass}), 't', "(i) the partitioned table's index is valid");
	is($old->safe_psql('postgres', q{SELECT string_agg(x.indrelid::regclass::text, ' ' ORDER BY x.indrelid::regclass::text) FROM pg_inherits i JOIN pg_index x ON x.indexrelid = i.inhrelid WHERE i.inhparent = 'q_idx'::regclass}), 'q_high q_low', "(i) with each partition's index attached");
	is($old->safe_psql('postgres', q{SELECT string_agg(id::text, ' ' ORDER BY id) FROM q WHERE body ==> 'word7'}), '7 17 27 37 47 57 67 77 87 97', '(i) and finds the rows of both');
	$old->safe_psql('postgres', q{INSERT INTO t VALUES (101, 'word101')});
	$old->safe_psql('postgres', 'VACUUM t');
	is($old->safe_psql('postgres', q{SELECT id FROM t WHERE body ==> 'word7'}), '7', '(i) which finds a row from before');
	is($old->safe_psql('postgres', q{SELECT id FROM t WHERE body ==> 'word101'}), '101', '(i) and one it wrote');
	$old->stop;
}

# (j) an earlier build writes this build's index, and then this build does again. The manifest leaves the
# horizon of the chains the last swap retired to the metapage, in a field that the earlier build neither
# reads nor writes back. It must leave those chains' pages alone, and this build must free them after its
# next swap and VACUUM. (An upgrade is one way: docs/upgrading.md. This shows what the format allows.)
SKIP:
{
	my $prev = $ENV{BITBM25_PREV_INSTALL};
	skip 'BITBM25_PREV_INSTALL is not set (an earlier build install)', 17 unless $prev && wanted('j');
	my $rows = sub { "INSERT INTO v SELECT g, 'w' || g % 10 || ' x' || g FROM generate_series($_[0], $_[0] + 1999) g; INSERT INTO v VALUES (0, 'flushed ' || repeat('pad ', 35000))" };
	# `$node`'s index answers as its heap does, and verify finds nothing
	my $sound = sub {
		my ($node, $what) = @_;
		my $n = sub { $node->safe_psql('postgres', $_[0]) };
		is($n->(q{SELECT string_agg((SELECT count(*) FROM v WHERE body ==> w)::text, ' ') FROM unnest(ARRAY['w3', 'x17', 'x2017', 'x4017', 'x6017', 'flushed']) w}),
			$n->(q{SET enable_indexscan = off; SELECT string_agg((SELECT count(*) FROM v WHERE body ~ ('\m' || w || '\M'))::text, ' ') FROM unnest(ARRAY['w3', 'x17', 'x2017', 'x4017', 'x6017', 'flushed']) w}), "(j) $what: the index answers as the heap does");
		is($node->psql('postgres', q{SELECT bitbm25.verify('v_idx'::regclass)}), 0, "(j) $what: verify is clean");
	};
	# the pages of the chains `@ids` that are still retired
	my $kept = sub { my ($node, @ids) = @_; $node->safe_psql('postgres', "SELECT string_agg(chain_id || ':' || pages, ' ' ORDER BY chain_id) FROM bitbm25.test_retired('v_idx'::regclass) WHERE chain_id IN (" . join(',', @ids) . ')') };
	my $lost = sub { $_[0]->safe_psql('postgres', q{SELECT unaccounted FROM bitbm25.test_page_accounting('v_idx'::regclass)}) };
	# a new server of `$install` (undef: this build's) on `$from`'s data
	my $move = sub {
		my ($from, $name, $install) = @_;
		$from->backup($name);
		$from->stop;
		my $to = PostgreSQL::Test::Cluster->new($name, $install ? (install_path => $install) : ());
		$to->init_from_backup($from, $name);
		$to->start;
		return $to;
	};

	my $one = PostgreSQL::Test::Cluster->new('there_new');
	$one->init(allows_streaming => 1);
	$one->append_conf('postgresql.conf', 'autovacuum = off');
	$one->start;
	$one->safe_psql('postgres', q{CREATE EXTENSION pg_bitbm25; CREATE TABLE v (id int, body text)});
	# a snapshot older than every swap: VACUUM recycles nothing, so that its merge is its last swap
	my $holds = $one->background_psql('postgres');
	$holds->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1');
	$one->safe_psql('postgres', $rows->(1));
	$one->safe_psql('postgres', q{CREATE INDEX v_idx ON v USING bitbm25 (body) WITH (tokenizer = 'whitespace', max_mutable_segment_size = 131072)});
	$one->safe_psql('postgres', $rows->(2001));
	my @merged = split /\n/, $one->safe_psql('postgres', q{SELECT chain_id FROM bitbm25.test_manifest('v_idx'::regclass)});
	$one->safe_psql('postgres', 'VACUUM v');
	$holds->quit;
	my $pages = $kept->($one, @merged);
	is(scalar(split / /, $pages), scalar(@merged), "(j) this build's VACUUM merged the segments and retired their chains ($pages)");
	$sound->($one, 'this build');

	my $two = $move->($one, 'there_old', $prev);
	my $o = sub { $two->safe_psql('postgres', $_[0]) };
	# (0.1.0's library lacks the support function that this build's catalog gives ==>, and says so, t/050; without
	# it, as in a database that wasn't updated, it reads and writes the index)
	$o->(q{UPDATE pg_proc SET prosupport = 0 WHERE prosupport = 'bitbm25.match_support'::regproc});
	$sound->($two, "the earlier build, as it finds the index");
	$o->(q{INSERT INTO v VALUES (4017, 'x4017 pending')});
	is($o->(q{SELECT id FROM v WHERE body ==> 'pending'}), '4017', '(j) the earlier build inserts a row and finds it');
	$o->($rows->(4001));
	$o->('DELETE FROM v WHERE id % 7 = 0');
	for (1 .. 2)
	{
		$o->('SELECT pg_current_xact_id()');
		$o->('VACUUM v');
	}
	$sound->($two, 'the earlier build, after a flush, a bulk delete and VACUUMs');

	my $three = $move->($two, 'back_again');
	my $t = sub { $three->safe_psql('postgres', $_[0]) };
	is($kept->($three, @merged), $pages, "(j) this build again: the earlier build's VACUUMs freed none of those pages");
	$sound->($three, 'this build again, as it finds the index');
	is($lost->($three), '0', '(j) and every page is accounted for');
	$t->($rows->(6001));
	is($kept->($three, @merged), $pages, "(j) this build's next swap keeps them retired");
	$t->('SELECT pg_current_xact_id()');
	$t->('VACUUM v');
	is($kept->($three, @merged), '', '(j) and the next VACUUM frees them');
	$sound->($three, 'this build again, after a flush and a VACUUM');
	is($lost->($three), '0', '(j) with every page accounted for');
	$three->stop;
}

# (k) ALTER EXTENSION UPDATE leaves every function and operator as CREATE EXTENSION makes it, and a
# session's first statement answers what only they make answerable
{
	my $catalog = q{
		SELECT string_agg(line, E'\n' ORDER BY line) FROM (
			SELECT concat_ws(' ', p.oid::regprocedure, pg_get_function_arguments(p.oid), pg_get_function_result(p.oid), p.provolatile, p.proisstrict, p.proparallel, p.procost, p.prosrc, p.prosupport::regproc, p.proacl) AS line
			FROM pg_proc p JOIN pg_depend d ON d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e' JOIN pg_extension e ON e.oid = d.refobjid AND e.extname = 'pg_bitbm25'
			WHERE p.proname !~ '^(test|measure)_'
			UNION ALL
			SELECT concat_ws(' ', o.oid::regoperator, o.oprcode, o.oprrest, o.oprjoin) FROM pg_operator o JOIN pg_depend d ON d.classid = 'pg_operator'::regclass AND d.objid = o.oid AND d.deptype = 'e'
		) x};
	my $rows = q{
		CREATE TABLE k (id int, body text);
		INSERT INTO k SELECT g, 'word' || g % 10 FROM generate_series(1, 100) g;
		CREATE INDEX k_idx ON k USING bitbm25 (body);
	};
	my $check = sub {
		my ($node, $db, $from) = @_;
		# a session that planned before the update answers by its functions after it
		my $before = $node->background_psql($db, on_error_stop => 0);
		my $any = q{SELECT count(*) FILTER (WHERE body ==> ANY (ARRAY['word7', 'word8'])) FROM k};
		$before->query($any);
		like($before->{stderr}, qr/ERROR:  ==> has no bitbm25 index to read its left side with/, "(k) from $from: a ==> ANY outside WHERE waits for the update");
		$before->{stderr} = '';
		is($before->query(q{SELECT count(*) FILTER (WHERE body ==> 'word7') FROM k}), 10, '(k) and a ==> does not');
		my ($ret, $out, $err) = $node->psql($db, 'ALTER EXTENSION pg_bitbm25 UPDATE');
		is($before->query($any), 20, "(k) from $from: the same session after the update");
		$before->quit;
		is($ret, 0, "(k) the update from $from") or diag($err);
		$node->safe_psql('postgres', 'CREATE DATABASE fresh');
		$node->safe_psql('fresh', 'CREATE EXTENSION pg_bitbm25');
		my ($updated, $fresh) = map { $node->safe_psql($_, $catalog) } $db, 'fresh';
		cmp_ok(scalar(split /\n/, $fresh), '>', 50, '(k) the catalog lists the functions');
		is($updated, $fresh, "(k) which leaves the catalog of a new installation, from $from");
		is($node->safe_psql($db, $_->[0]), $_->[1], "(k) from $from: $_->[0]") for (
			[q{SELECT count(*) FROM k WHERE (SELECT k.body ==> 'word7')}, 10],
			[q{SELECT count(*) FROM (SELECT body FROM k OFFSET 0) x WHERE body ==> 'word7'}, 10],
			[q{INSERT INTO k VALUES (0, 'word7') RETURNING body ==> 'word7'}, 't'],
			[q{SELECT count(*) FROM (SELECT body ==> ANY (ARRAY['word7', 'word8']) AS m FROM k OFFSET 0) x WHERE m}, 21],
		);
	};
	if (wanted('k'))
	{
		my $node = PostgreSQL::Test::Cluster->new('updated');
		$node->init;
		$node->start;
		# 0.1.0's catalog: this one without what the script adds
		$node->safe_psql('postgres', 'CREATE DATABASE k');
		$node->safe_psql('k', "CREATE EXTENSION pg_bitbm25; $rows" . q{
			UPDATE pg_proc SET prosupport = 0 WHERE prosupport = 'bitbm25.match_support'::regproc;
			DELETE FROM pg_depend WHERE refobjid = 'bitbm25.match_support'::regproc AND deptype = 'n';
			UPDATE pg_proc SET prosupport = 0 WHERE prosupport = 'bitbm25_highlight_support'::regproc AND proname LIKE '%\\_bound';
			DO $$ DECLARE f regprocedure; BEGIN
				FOREACH f IN ARRAY ARRAY['bitbm25.match_support(internal)', 'bitbm25.match_bound(text, text[], oid, int2)', 'bitbm25.match_bound(text[], text[], oid, int2)',
					'bitbm25.match_bound_part(text, text[], oid, oid, int2)', 'bitbm25.match_bound_part(text[], text[], oid, oid, int2)', 'bitbm25.backend_merges()', 'bitbm25.backend_flushes()', 'bitbm25.segment_count(regclass)']::regprocedure[] LOOP
					EXECUTE format('ALTER EXTENSION pg_bitbm25 DROP FUNCTION %s', f);
					EXECUTE format('DROP FUNCTION %s', f);
				END LOOP;
			END $$;
			UPDATE pg_extension SET extversion = '0.1.0' WHERE extname = 'pg_bitbm25';
		});
		$check->($node, 'k', "this version's functions less the script's");
		$node->stop;
	}
	SKIP:
	{
		my $prev = $ENV{BITBM25_PREV_INSTALL};
		my ($version) = $prev ? slurp_file(`$prev/bin/pg_config --sharedir` =~ s/\n//r . '/extension/pg_bitbm25.control') =~ /default_version = '(.*?)'/ : ();
		skip 'BITBM25_PREV_INSTALL is not set to an install of 0.1.0', 10 unless ($version // '') eq '0.1.0' && wanted('k');
		my $old = PostgreSQL::Test::Cluster->new('update_old', install_path => $prev);
		$old->init(allows_streaming => 1);
		$old->append_conf('postgresql.conf', 'autovacuum = off');
		$old->start;
		$old->safe_psql('postgres', "CREATE EXTENSION pg_bitbm25; $rows");
		$old->backup('update');
		$old->stop;
		my $new = PostgreSQL::Test::Cluster->new('update_new');
		$new->init_from_backup($old, 'update');
		$new->start;
		$check->($new, 'postgres', "0.1.0's own files");
		$new->stop;
	}
}
done_testing();
