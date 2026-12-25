# An index build past maintenance_work_mem writes sorted runs, and merges them, in Postgres's
# temporary files (pg/src/scratch.rs). What becomes of the files, and of the index, when the build
# ends early: (a) a cancel, (b) a terminated backend, (c) temp_file_limit, (d) a savepoint rolled
# back, (e) a parallel worker terminated, (f) temp_tablespaces, (g) a crash of the server and of a
# backend; and (h) the options that say how many segments a build ends with, (i) one table's index, of
# one segment whatever the memory, the workers and the command, (j) a file damaged on disk, (k) a second
# cancel while the files of the first error go.
# T62_CASES=<regex on a case's letter> runs the matching cases only (a development aid).
#
# The servers Postgres's tests run on have assertions: a file closed twice, or by another than its
# resource owner, ends the backend there. A file that a statement leaves to its resource owner on
# success is a WARNING in the log, which the last test reads.
use strict;
use warnings FATAL => 'all';
use File::Find;
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $cases = $ENV{T62_CASES};
sub wanted { return !defined $cases || $_[0] =~ /$cases/ }

my $node = PostgreSQL::Test::Cluster->new('build_spill');
$node->init;
$node->append_conf('postgresql.conf', qq{autovacuum = off
shared_preload_libraries = 'injection_points'
max_worker_processes = 16
max_parallel_workers = 8
log_temp_files = 0
});
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
$q->(q{
	CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points;
	CREATE TABLE t (id int, title text, body text, tag text) WITH (parallel_workers = 2);
	INSERT INTO t SELECT g, 'w' || g % 50 || ' w' || g % 13,
		(SELECT string_agg('t' || ((g::bigint * k * 7919 + k * k) % 3000), ' ') FROM generate_series(1, 3 + g % 20) k),
		'tag' || g * 7919 % 20011
	FROM generate_series(1, 40000) g;
	ANALYZE t;
});
my $on = q{ON t USING bitbm25 (title, body, tag bitbm25_keyword_ops, id)};
my $with = q{tokenizer = 'whitespace', positions = true};
my $create = "CREATE INDEX t_idx $on WITH ($with)";
my $digest = q{SELECT string_agg(md5(b), ' ') FROM bitbm25.test_segment_bytes('t_idx'::regclass) b};
# enough memory for the whole table, and enough for a run of a few thousand rows
sub memory { my ($mem, $workers) = @_; return "SET maintenance_work_mem = '$mem'; SET max_parallel_maintenance_workers = $workers;" }
my $want = $q->(memory('256MB', 0) . "$create; $digest; DROP INDEX t_idx");
like($want, qr/^[0-9a-f]{32}$/, 'one segment');

# what is in the pgsql_tmp of the default tablespace, or in that of the tablespace at `$dir`: files, and
# the directories of parallel builds
sub files
{
	my ($dir) = @_;
	my @tmp = $dir ? glob("$dir/PG_*/pgsql_tmp") : $node->data_dir . '/base/pgsql_tmp';
	my @found;
	find({ no_chdir => 1, wanted => sub { push @found, $_ if !/pgsql_tmp$/ } }, $_) for grep { -d } @tmp;
	return @found;
}
sub no_file { my ($what) = @_; is(join(' ', files()), '', $what) }
sub no_index { my ($what) = @_; is($q->(q{SELECT count(*) FROM pg_class WHERE relname = 't_idx'}), '0', $what) or $q->('DROP INDEX t_idx') }
# the index `$create` makes past its memory is the one with enough
sub builds
{
	my ($what, $workers) = @_;
	is($q->(memory('1MB', $workers // 0) . "$create; $digest; DROP INDEX t_idx"), $want, "$what: the next build gives the index");
	no_file("$what: and leaves no file");
}

# a session with 1 MB for a build and `$workers` workers, errors shown with their SQLSTATE
sub session
{
	my ($workers) = @_;
	my $s = $node->background_psql('postgres', on_error_stop => 0);
	$s->set_query_timer_restart();
	$s->query_safe('\set VERBOSITY verbose');
	$s->query_safe(memory('1MB', $workers) . ' SELECT injection_points_set_local()');
	return $s;
}
# what `$sql` printed on `$s`'s stderr
sub try
{
	my ($s, $sql) = @_;
	$s->{stderr} = '';
	$s->query($sql);
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}
# starts `$sql` in `$s` and waits until it is parked at `$point`
sub park
{
	my ($s, $point, $sql) = @_;
	$s->query_safe("SELECT injection_points_attach('$point', 'wait')");
	$s->query_until(qr/started/, "\\echo started\n$sql;\n\\echo finished\n");
	$node->wait_for_event('client backend', $point);
}
# what a parked statement of `$s` printed on stderr once it ended
sub finished
{
	my ($s) = @_;
	$s->query_until(qr/finished/, '');
	my $err = $s->{stderr};
	$s->{stderr} = '';
	return $err;
}
# where a build stands: in the middle of a run, a part of which is in a file of its own; a run was written; its
# merge began; a working file of its merge was made
my @places = map { my $w = $_; map { [ $_, $w ] } ('bitbm25-build-run-file', 'bitbm25-build-run', 'bitbm25-build-merge', 'bitbm25-build-merge-file') } (0, 2);

# (a) a cancel
if (wanted('a'))
{
	for (@places)
	{
		my ($point, $workers) = @$_;
		my $what = "(a) $point, $workers workers";
		my $s = session($workers);
		my $pid = $s->query_safe('SELECT pg_backend_pid()');
		park($s, $point, $create);
		cmp_ok(scalar files(), '>', 0, "$what: files");
		$q->("SELECT pg_cancel_backend($pid)");
		like(finished($s), qr/ERROR:  57014: canceling statement due to user request/, "$what: canceled");
		no_file("$what: its files are gone");
		no_index("$what: no index is left");
		$q->("SELECT injection_points_detach('$point')");
		is(try($s, "$create; DROP INDEX t_idx"), '', "$what: the session builds the index");
		$s->quit;
		builds($what, $workers);
	}
}

# (b) the backend terminated
if (wanted('b'))
{
	for (@places)
	{
		my ($point, $workers) = @$_;
		my $what = "(b) $point, $workers workers";
		my $s = session($workers);
		my $pid = $s->query_safe('SELECT pg_backend_pid()');
		park($s, $point, $create);
		cmp_ok(scalar files(), '>', 0, "$what: files");
		$q->("SELECT pg_terminate_backend($pid, 60000)");
		no_file("$what: its files are gone");
		no_index("$what: no index is left");
		eval { $s->quit };
		builds($what, $workers);
	}
}

# (c) Postgres's limit on each process's temporary files, in its own words (17 writes the setting's
# name without quotes): the first run passes it, or all of them, or, with room for them, what they are
# merged into
sub limit_error { my ($kb) = @_; return qr/ERROR:  53400: temporary file size exceeds "?temp_file_limit"? \(${kb}kB\)/ }
my $runs = 0;    # the runs' size, kB
if (wanted('[cd]'))
{
	my $s = session(0);
	park($s, 'bitbm25-build-merge', $create);
	$runs += (-s $_) / 1024 for files();
	$q->(q{SELECT injection_points_detach('bitbm25-build-merge'); SELECT injection_points_wakeup('bitbm25-build-merge')});
	is(finished($s), '', "(c) a build of $runs kB of runs");
	$s->query_safe('DROP INDEX t_idx');
	$s->quit;
	cmp_ok($runs, '>', 3000, '(c) more than its memory');
}
if (wanted('c'))
{
	# (the last says nothing of where: with workers that start late, the leader's own runs pass that limit)
	for ([ 0, 0.02, 0 ], [ 0, 0.5, 0 ], [ 0, 1.3, 1 ], [ 2, 0.02, 0 ], [ 2, 0.1, 0 ], [ 2, 0.7 ])
	{
		my ($workers, $share, $merging) = @$_;
		my $kb = int($runs * $share);
		my $what = "(c) $workers workers, temp_file_limit $kb kB";
		my $s = session($workers);
		$s->query_safe("SET temp_file_limit = '${kb}kB'; SELECT injection_points_attach('bitbm25-build-merge', 'notice')");
		my $err = try($s, $create);
		like($err, limit_error($kb), "$what: the build fails");
		is($err =~ /notice triggered for injection point bitbm25-build-merge/ ? 1 : 0, $merging, "$what: " . ($merging ? 'in its merge' : 'in its scan')) if defined $merging;
		no_file("$what: no file is left");
		no_index("$what: no index is left");
		$s->query_safe(q{RESET temp_file_limit; SELECT injection_points_detach('bitbm25-build-merge')});
		$s->quit;
		builds($what, $workers);
	}
}

# (d) an error inside a savepoint: the files go with it, not with the transaction
if (wanted('d'))
{
	for ([ 0, 0.02 ], [ 0, 0.5 ], [ 0, 1.3 ], [ 2, 0.1 ], [ 2, 0.7 ])
	{
		my ($workers, $share) = @$_;
		my $kb = int($runs * $share);
		my $what = "(d) $workers workers, temp_file_limit $kb kB";
		my $s = session($workers);
		$s->query_safe("BEGIN; SAVEPOINT a; SET LOCAL temp_file_limit = '${kb}kB'");
		like(try($s, $create), limit_error($kb), "$what: the build fails inside a savepoint");
		$s->query_safe('ROLLBACK TO a');
		no_file("$what: its files are gone while the transaction is open");
		is($s->query_safe("$create; $digest"), $want, "$what: a second build in it is right");
		no_file("$what: and leaves no file to the transaction");
		$s->query_safe('ROLLBACK');
		$s->quit;
	}
}

# (e) a parallel worker terminated in its scan, with runs of every participant on disk
if (wanted('e'))
{
	my $point = 'bitbm25-build-run';
	my $s = session(2);
	$q->("SELECT injection_points_attach('$point', 'wait')");
	$s->query_until(qr/started/, "\\echo started\n$create;\n\\echo finished\n");
	$node->wait_for_event('parallel worker', $point);
	cmp_ok(scalar files(), '>', 0, '(e) files');
	is($q->(qq{SELECT pg_terminate_backend(pid, 60000) FROM pg_stat_activity WHERE backend_type = 'parallel worker' AND wait_event = '$point' LIMIT 1}), 't', '(e) a worker is terminated');
	$q->("SELECT injection_points_detach('$point')");
	# (each call wakes one process)
	$q->(qq{DO \$\$ BEGIN LOOP PERFORM injection_points_wakeup('$point'); PERFORM pg_sleep(0.05); END LOOP; EXCEPTION WHEN internal_error THEN NULL; END \$\$});
	like(finished($s), qr/ERROR:  57P01: terminating background worker "parallel worker" due to administrator command/, '(e) the build fails');
	no_file('(e) its files are gone');
	no_index('(e) no index is left');
	$s->quit;
	builds('(e) after it', 2);
}

# (f) the tablespaces of temp_tablespaces, or the index's where that is empty
if (wanted('f'))
{
	my %dir = map { $_ => PostgreSQL::Test::Utils::tempdir } ('ts1', 'ts2');
	$q->("CREATE TABLESPACE $_ LOCATION '$dir{$_}'") for sort keys %dir;
	for (@places)
	{
		my ($point, $workers) = @$_;
		# (unset, the setting lists nothing; set to '', the database's own tablespace, as when that is named)
		for ([ 'RESET temp_tablespaces', '', '' ], [ 'RESET temp_tablespaces', 'ts2', 'ts2' ], [ "SET temp_tablespaces = ''", 'ts2', 'ts2' ],
			[ 'SET temp_tablespaces = pg_default', 'ts2', '' ], [ "SET temp_tablespaces = '', ts1", 'ts2', 'ts1|default' ],
			[ 'SET temp_tablespaces = ts1', 'ts2', 'ts1' ], [ 'SET temp_tablespaces = ts1', '', 'ts1' ])
		{
			my ($setting, $index, $there) = @$_;
			my $s = session($workers);
			$s->query_safe($setting);
			park($s, $point, $create . ($index ? " TABLESPACE $index" : ''));
			my $found = join(' ', map { $_ ? $_ : 'default' } grep { files($_ ? $dir{$_} : undef) } ('', 'ts1', 'ts2'));
			$there ||= 'default';
			like($found, qr/^(?:$there)(?: (?:$there))?$/, "(f) $point, $workers workers, $setting, the index in '$index': where the files are");
			$q->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')");
			is(finished($s), '', '(f) and the build ends');
			is($s->query_safe($digest), $want, '(f) with the index');
			$s->query_safe('DROP INDEX t_idx');
			$s->quit;
			is(join(' ', map { files($_) } (undef, values %dir)), '', '(f) and no file');
		}
	}
	# a build in ts2, or one that failed, leaves its transaction's other files where they were going
	for my $kb (-1, int($runs || 3000) / 2)
	{
		my $s = session(0);
		$s->query_safe("SET temp_tablespaces = ''; SET work_mem = '64kB'; BEGIN; SAVEPOINT a; SET LOCAL temp_file_limit = " . int($kb));
		my $err = try($s, "$create TABLESPACE ts2");
		is($err =~ /53400/ ? 1 : 0, $kb < 0 ? 0 : 1, "(f) a build under temp_file_limit = " . int($kb));
		$s->query_safe('ROLLBACK TO a') if $kb >= 0;
		$s->query_safe('DECLARE c CURSOR FOR SELECT body FROM t ORDER BY body; FETCH 1 FROM c');
		is((files() > 0) . '|' . (files($dir{ts2}) > 0), '1|', '(f) then a sort: its files are in the default tablespace');
		$s->query_safe('ROLLBACK');
		$s->quit;
	}
	$q->("DROP TABLESPACE $_") for sort keys %dir;
}

# (g) a crash: of the server, whose files its next start deletes, and of the backend that builds, whose
# files the postmaster deletes as it starts over
if (wanted('g'))
{
	for my $workers (0, 2)
	{
		my $what = "(g) $workers workers";
		my $s = session($workers);
		park($s, 'bitbm25-build-merge', $create);
		$node->stop('immediate');
		eval { $s->quit };
		cmp_ok(scalar files(), '>', 0, "$what: a crash leaves files");
		$node->start;
		no_file("$what: which the next start deletes");
		no_index("$what: no index is left");
		builds($what, $workers);

		$node->append_conf('postgresql.conf', 'restart_after_crash = on');
		$node->reload;
		$s = session($workers);
		my $pid = $s->query_safe('SELECT pg_backend_pid()');
		park($s, 'bitbm25-build-merge', $create);
		# (a connection can succeed after the kill and before the postmaster has noticed it)
		my $at = -s $node->logfile;
		kill 'KILL', $pid;
		$node->wait_for_log(qr/all server processes terminated; reinitializing/, $at);
		eval { $s->quit };
		ok($node->poll_query_until('postgres', 'SELECT true'), "$what: the server started over after its backend was killed");
		no_file("$what: with no file");
		no_index("$what: and no index");
		builds("$what, killed", $workers);
	}
}

# (h) the options that say how many segments a build ends with, past its memory
if (wanted('h'))
{
	for my $workers (0, 2)
	{
		$q->(memory('1MB', $workers) . "CREATE INDEX t_idx $on WITH ($with, target_segment_count = 4)");
		is($q->(q{SELECT bitbm25.test_segments('t_idx'::regclass)}), '4', "(h) $workers workers: target_segment_count = 4");
		$q->(q{SELECT bitbm25.verify('t_idx')});
		$q->('DROP INDEX t_idx');
		my $ranges = "CREATE INDEX t_idx $on WITH ($with, partition_by = 'id', target_segment_count = 4)";
		my ($small, $large) = map { $q->(memory($_, $workers) . "$ranges; $digest; DROP INDEX t_idx") } ('1MB', '256MB');
		is(scalar split(/ /, $small), 4, "(h) $workers workers: partition_by, a segment for each of 4 ranges");
		is($small, $large, "(h) $workers workers: the ones a build with memory gives");
		no_file("(h) $workers workers: no file is left");
	}
}

# (i) one table's index, whatever the memory, the workers and the command
if (wanted('i'))
{
	my @wrong;
	for my $workers (0, 2)
	{
		for my $mem ('64kB', '1MB', '256MB')
		{
			my $set = memory($mem, $workers);
			for ([ 'CREATE INDEX', $create ], [ 'REINDEX', 'REINDEX INDEX t_idx' ], [ 'REINDEX CONCURRENTLY', 'REINDEX INDEX CONCURRENTLY t_idx' ],
				[ 'CREATE INDEX CONCURRENTLY', "DROP INDEX t_idx; " . $create =~ s/INDEX/INDEX CONCURRENTLY/r ])
			{
				my ($command, $sql) = @$_;
				$q->("$set $sql");
				push @wrong, "$command, $mem, $workers workers" if $q->($digest) ne $want;
			}
			$q->('DROP INDEX t_idx');
			no_file("(i) $mem, $workers workers: no file is left");
		}
	}
	is(join('; ', @wrong), '', '(i) every build gives the same one segment');
	ok($node->log_contains(qr/temporary file: path "base\/pgsql_tmp\/pgsql_tmp\d+\.\d+", size \d+/), "(i) log_temp_files shows a build's files");
	ok($node->log_contains(qr/temporary file: path "base\/pgsql_tmp\/pgsql_tmp\d+\.\d+\.fileset\/p\d+-\d+", size \d+/), "(i) and a parallel one's");
}

# changes a bit of byte `$at` of `$file`, and says how the build's session names that
sub flip
{
	my ($file, $at) = @_;
	open my $f, '+<:raw', $file or die "$file: $!";
	seek $f, $at, 0;
	read $f, my $byte, 1;
	seek $f, $at, 0;
	print $f chr(ord($byte) ^ 4);
	close $f;
	return $file =~ s/^.*(?=base\/pgsql_tmp)//r;
}

# `flip` of the largest temporary file, at `$where` of its length
sub damage
{
	my ($where) = @_;
	my ($file) = sort { -s $b <=> -s $a } files();
	return flip($file, int((-s $file) * $where) + 40);
}
# the error of such a file: what failed, which file, and that the disk is to be looked at
sub damaged
{
	my ($err, $did, $file, $what) = @_;
	like($err, qr/ERROR:  58030: could not $did\n/, "$what: the build fails");
	like($err, qr/\Q$file\E/, "$what: naming the file");
	like($err, qr/HINT:  The file's bytes changed after they were written, .*check that disk.*See bitbm25 error io-error\./, "$what: and what to do");
}

# (j) a byte of a build's file that changed on disk, in its header or anywhere else, is a file's error:
# nothing of it reaches the index
if (wanted('j'))
{
	for ([ 0, 0 ], [ 0, 0.5 ], [ 2, 0.5 ], [ 2, 0.9 ])
	{
		my ($workers, $where) = @$_;
		my $what = "(j) $workers workers, a run damaged at $where of its length";
		my $s = session($workers);
		park($s, 'bitbm25-build-merge', $create);
		my $file = damage($where);
		$q->(q{SELECT injection_points_detach('bitbm25-build-merge'); SELECT injection_points_wakeup('bitbm25-build-merge')});
		damaged(finished($s), 'merge the temporary files of a bitbm25 build', $file, $what);
		no_file("$what: no file is left");
		$s->quit;
		builds($what, $workers);
	}
	# the file that is copied into the index, which no merge reads: what the runs were merged into, and the
	# only run of a build with enough memory. And once more when it has been read for the cache file.
	for ([ 2, '1MB', 'bitbm25-parallel-build-before-publish' ], [ 0, '256MB', 'bitbm25-build-run' ], [ 2, '1MB', 'bitbm25-build-publish' ], [ 0, '256MB', 'bitbm25-build-publish' ])
	{
		my ($workers, $mem, $point) = @$_;
		my $what = "(j) $workers workers, $mem, the index's own file damaged at $point";
		my $s = session($workers);
		$s->query_safe(memory($mem, $workers));
		park($s, $point, $create);
		my $file = damage(0.5);
		$q->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')");
		damaged(finished($s), 'copy \S*pgsql_tmp\S* into the index', $file, $what);
		no_file("$what: no file is left");
		no_index("$what: no index is left");
		$s->quit;
		builds($what, $workers);
	}
	# the list of a participant's runs: the key range of the first
	{
		my $point = 'bitbm25-parallel-build-scanned';
		my $s = session(2);
		park($s, $point, "CREATE INDEX t_idx $on WITH ($with, partition_by = 'id', target_segment_count = 8)");
		my ($list) = sort grep { m{/p\d+$} } files();
		my $file = flip($list, 0);
		$q->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')");
		damaged(finished($s), "read \\S*pgsql_tmp\\S*, the list of a parallel build's runs", $file, '(j) a list of runs');
		no_file('(j) a list of runs: no file is left');
		no_index('(j) a list of runs: no index is left');
		$s->quit;
	}
}

# (k) a second cancel while the error that ended the build, a cancel or another, deletes its files. fd.c logs
# each one's size, and ends that report in CHECK_FOR_INTERRUPTS: raised there, the cancel would abort the
# backend, and the server would start over.
if (wanted('k'))
{
	$node->append_conf('postgresql.conf', 'restart_after_crash = on');
	$node->reload;
	# (a run's working files are closed as it is written, so the limit is one that its first file passes)
	my $point = 'bitbm25-build-file-closing';
	for ([ 0, 'a cancel in the merge' ], [ 2, 'a cancel in the merge' ], [ 0, 'temp_file_limit in the first run' ])
	{
		my ($workers, $first) = @$_;
		my $what = "(k) $workers workers, $first, then a cancel";
		my $s = session($workers);
		my $pid = $s->query_safe('SELECT pg_backend_pid()');
		my $at = -s $node->logfile;
		if ($first =~ /limit/)
		{
			$s->query_safe('SET temp_file_limit = 64');
			park($s, $point, $create);
		}
		else
		{
			park($s, 'bitbm25-build-merge', $create);
			$q->("SELECT injection_points_attach('$point', 'wait'); SELECT pg_cancel_backend($pid)");
			$node->wait_for_event('client backend', $point);
		}
		cmp_ok(scalar files(), '>', 1, "$what: files");
		$q->("SELECT pg_cancel_backend($pid)");
		eval { $q->("SELECT injection_points_detach('$point'); SELECT injection_points_wakeup('$point')") };
		my $err = eval { finished($s) } // 'the session was lost';
		like($err, $first =~ /limit/ ? limit_error(64) : qr/ERROR:  57014: canceling statement due to user request/, "$what: the build fails by the first");
		is(eval { $s->query_safe('SELECT 1') } // 'lost', '1', "$what: the session goes on");
		unlike(slurp_file($node->logfile, $at), qr/was terminated by signal|all server processes terminated/, "$what: and so does the server");
		eval { $s->quit };
		ok($node->poll_query_until('postgres', 'SELECT true'), "$what: which takes connections");
		no_file("$what: its files are gone");
		no_index("$what: no index is left");
		builds($what, $workers);
	}
}

unlike(slurp_file($node->logfile), qr/WARNING:  (?!terminating connection because of crash)|TRAP|PANIC/, 'no statement left a file to its resource owner, and no backend failed an assertion');
$node->stop;
done_testing();
