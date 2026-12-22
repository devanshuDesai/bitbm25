# The upgrade rule (docs/upgrading.md): one build of pg_bitbm25 writes a server's indexes at a time.
# A backend whose build differs from that of a live backend already allowed to write refuses every
# index write with restart-required (SQLSTATE 55006), and reads go on; the refusal ends when those
# backends are gone, by turnover or a restart. A second build is simulated in one library by
# bitbm25.test_build_id (test builds), set before the session's first write: (a) turnover, (b) a
# restart, (c) a crashed backend and the crash restart, (e) a record whose backend exited without
# removing it, (f) the first check's cost. (d) swaps two real libraries that differ only in their
# build ID in a private install; it is skipped without BITBM25_TWO_BUILDS, a directory holding that
# install (install/, a copy of pgrx's PG 18 install with this tree installed into it) and the two
# libraries (a.<dylib|so>, b.<dylib|so>: install twice, touching pg/build.rs between, and copy the
# installed library each time). T59_CASES=<regex on a case's letter> runs the matching cases only (a
# development aid: a full run has no setting).
use strict;
use warnings FATAL => 'all';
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
};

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
	like(records($node), qr/(^| )$apid:/, '(a) and is recorded');
	my $b = session($node, $b_id);
	like(try($b, row()), $refused, "(a) build B's insert is refused while A's session is open");
	like(try($b, q{CREATE INDEX t_b ON t USING bitbm25 (body)}), $refused, "(a) and its CREATE INDEX");
	like(try($b, q{VACUUM t}), $refused, "(a) and its VACUUM");
	like(try($b, row()), qr/DETAIL:  This backend runs pg_bitbm25 \S+ \(build $b_id\); backend $apid runs pg_bitbm25 \S+ \(build [0-9a-f]{32}\) and may write\./, "(a) the refusal names both builds and A's backend");
	is($b->query_safe(q{SELECT count(*) FROM t WHERE body ==> 'word7'}), '1', '(a) B reads');
	is(try($a, row()), '', "(a) A's insert still works");
	quit($node, $a);
	unlike(records($node), qr/(^| )$apid:/, "(a) A's record left with its backend");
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
	kill 'KILL', $apid;
	eval { $a->quit };
	eval { $b->quit };
	ok($node->poll_query_until('postgres', 'SELECT true'), '(c) the postmaster restarted the server after the kill');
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
	cmp_ok($median->(@first), '>', 0, '(f) the first check was timed');
}
$node->stop;

# (d) two real libraries that differ only in their build ID: the installed library replaced (a new
# file renamed over it, as an installer does) while a session that loaded A stays open.
SKIP:
{
	my $dir = $ENV{BITBM25_TWO_BUILDS};
	skip 'BITBM25_TWO_BUILDS is not set (a private install and two libraries that differ only in their build ID)', 9 unless $dir && wanted('d');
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
done_testing();
