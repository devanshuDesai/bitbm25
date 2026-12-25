# A database with a bitbm25 index of each kind, for the tests that carry one to another server,
# database or tablespace (t/065_pg_upgrade.pl, t/066_copies.pl): what its queries answer, to compare
# before and after the move, and then the same queries against the tables themselves, through writes,
# VACUUM and REINDEX.
package MovedDatabase;
use strict;
use warnings FATAL => 'all';
use Exporter 'import';
use PostgreSQL::Test::Utils;
use Test::More;

our @EXPORT = qw(setup answers same_answers definitions aggregate_plan verified write_to reindex lives_on dump_and_restore cache_dirs);

# a row's text: w7 is in 120 rows of 3,000, and x<g> in one
my $text = q{'w' || g % 50 || ' w' || g * 7 % 50 || ' x' || g};
# each table's columns after id, for generate_series's g
my %rows = (
	docs => "$text, 'c' || g % 5, g % 100, g / 4.0",
	coll => "$text, 'k' || g % 5",
	js => "jsonb_build_object('title', $text, 'n', g % 100)",
	expr => "$text, g % 3 > 0",
	parts => $text,
	ranges => "$text, g % 100",
	quick => $text,
	placed => $text,
);
# what is asked: a name, the table, the condition that its index answers, and the same condition as the
# table alone answers it
my @matches = (
	['a term', 'docs', q{body ==> 'w7'}, q{body ~ '\mw7\M'}],
	['a phrase', 'docs', q{body ==> '"w1 w7"'}, q{body ~ '\mw1 w7\M'}],
	['filters on covered columns', 'docs', q{body ==> 'w7 OR w8' AND cat = 'c3' AND n < 60}, q{body ~ '\mw[78]\M' AND cat = 'c3' AND n < 60}],
	['a keyword under a collation of its own', 'coll', q{body ==> 'w7' AND k = 'k3'}, q{body ~ '\mw7\M' AND k = 'k3'}],
	['jsonb', 'js', q{meta ->> 'title' ==> 'w7' AND (meta ->> 'n')::int8 < 60}, q{meta ->> 'title' ~ '\mw7\M' AND (meta ->> 'n')::int8 < 60}],
	['an alias in a partial index', 'expr', q{bitbm25.alias(body, 'whole') ==> 'w7' AND live}, q{body ~ '\mw7\M' AND live}],
	['an expression in a partial index', 'expr', q{upper(body) ==> 'w7' AND live}, q{body ~ '\mw7\M' AND live}],
	['a partitioned table', 'parts', q{body ==> 'w7'}, q{body ~ '\mw7\M'}],
	['key ranges', 'ranges', q{body ==> 'w7' AND n BETWEEN 20 AND 80}, q{body ~ '\mw7\M' AND n BETWEEN 20 AND 80}],
	['an unlogged table', 'quick', q{body ==> 'w7'}, q{body ~ '\mw7\M'}],
	['an index placed in a tablespace', 'placed', q{body ==> 'w7'}, q{body ~ '\mw7\M'}],
);
my @either = (q{body ==> 'w7 OR w8'}, q{body ~ '\mw[78]\M'});
sub count_of { return "SELECT count(*) FROM docs WHERE $_[0]" }
sub aggregate_of { return "SELECT cat, count(*), sum(n), max(price) FROM docs WHERE $_[0] GROUP BY cat ORDER BY cat" }

# the valid bitbm25 indexes that hold rows, a partitioned table's partitions' included: 9 of them
my $indexes = q{FROM pg_class c JOIN pg_am a ON a.oid = c.relam JOIN pg_index i ON i.indexrelid = c.oid
	WHERE a.amname = 'bitbm25' AND c.relkind = 'i' AND i.indisvalid};

# Fills the empty database `$db`, `placed` and its index in `$tablespace` if one is given. docs_idx ends
# with 150 excluded rows and 40 pending ones, and docs_bad is what a failed CREATE INDEX CONCURRENTLY
# leaves. The setting on docs makes every build of docs_idx a parallel one, on an empty table too, as
# pg_upgrade and pg_restore make it.
sub setup
{
	my ($node, $db, $tablespace) = @_;
	my $in = $tablespace ? "TABLESPACE $tablespace" : '';
	my $insert = sub { join "\n", map { "INSERT INTO $_ SELECT g, $rows{$_} FROM generate_series($_[0], $_[1]) g;" } sort keys %rows };
	my $fill = $insert->(1, 3000);
	my $pending = $insert->(3001, 3040);
	my $delete = join "\n", map { "DELETE FROM $_ WHERE id % 20 = 0;" } sort keys %rows;
	$node->safe_psql($db, qq{
		CREATE EXTENSION pg_bitbm25;
		CREATE COLLATION own (provider = libc, locale = 'C');
		CREATE TABLE docs (id int PRIMARY KEY, body text, cat text COLLATE "C", n int, price numeric(10, 2)) WITH (parallel_workers = 2);
		CREATE TABLE coll (id int, body text, k text COLLATE own);
		CREATE TABLE js (id int, meta jsonb);
		CREATE TABLE expr (id int, body text, live boolean);
		CREATE TABLE parts (id int, body text) PARTITION BY RANGE (id);
		CREATE TABLE parts_low PARTITION OF parts FOR VALUES FROM (MINVALUE) TO (1500);
		CREATE TABLE parts_high PARTITION OF parts FOR VALUES FROM (1500) TO (MAXVALUE);
		CREATE TABLE ranges (id int, body text, n int);
		CREATE UNLOGGED TABLE quick (id int, body text);
		CREATE TABLE placed (id int, body text) $in;
		$fill
		CREATE INDEX docs_idx ON docs USING bitbm25 (body bitbm25_text_ops (positions = true), cat bitbm25_keyword_ops, n, price);
		CREATE INDEX coll_idx ON coll USING bitbm25 (body, k bitbm25_keyword_ops);
		CREATE INDEX js_idx ON js USING bitbm25 (meta);
		CREATE INDEX expr_idx ON expr USING bitbm25 ((bitbm25.alias(body, 'whole')) bitbm25_text_ops (tokenizer = 'whitespace'), (upper(body))) WHERE live;
		CREATE INDEX parts_idx ON parts USING bitbm25 (body);
		CREATE INDEX ranges_idx ON ranges USING bitbm25 (body, n) WITH (partition_by = 'n', target_segment_count = 4);
		CREATE INDEX quick_idx ON quick USING bitbm25 (body);
		CREATE INDEX placed_idx ON placed USING bitbm25 (body) WITH (k1 = 1.5, b = 0.5) $in;
		$delete
		VACUUM ANALYZE;
		$pending
		CREATE VIEW found AS SELECT id, bitbm25.score(ctid) AS score FROM docs WHERE body ==> 'w7';
		CREATE MATERIALIZED VIEW kept AS SELECT id FROM docs WHERE body ==> 'w7' AND n < 60;
	});
	my ($ret) = $node->psql($db, 'CREATE INDEX CONCURRENTLY docs_bad ON docs USING bitbm25 ((10 / (n - 7)))');
	die 'docs_bad was built' if $ret == 0;
	is($node->safe_psql($db, q{SELECT indisvalid FROM pg_index WHERE indexrelid = 'docs_bad'::regclass}), 'f', "$db: docs_bad is invalid");
	is($node->safe_psql($db, q{SELECT i -> 'segments' ->> 'excluded', i -> 'pending' ->> 'rows' FROM bitbm25.index_info('docs_idx'::regclass) i}), '150|40', "$db: docs_idx has excluded rows and pending ones");
}

# What each query answers in `$db`, by name, but for those named in `@without`: the rows with their
# scores, the best ten, a count, an aggregate, a highlight (which the planner binds through the
# function's support function), and what the two views hold.
sub answers
{
	my ($node, $db, @without) = @_;
	my %ask = map { $_->[0] => "SELECT id, bitbm25.score(ctid) FROM $_->[1] WHERE $_->[2] ORDER BY id" } @matches;
	$ask{'the best ten'} = "SELECT id, bitbm25.score(ctid) FROM docs WHERE $either[0] ORDER BY bitbm25.score(ctid) DESC, id LIMIT 10";
	$ask{'a count'} = count_of($either[0]);
	$ask{'an aggregate'} = aggregate_of($either[0]);
	$ask{'a highlight'} = q{SELECT id, bitbm25.highlight(body) FROM docs WHERE body ==> 'w7' AND n < 10 ORDER BY id};
	$ask{'a view'} = 'SELECT * FROM found ORDER BY id';
	$ask{'a materialized view'} = 'SELECT * FROM kept ORDER BY id';
	delete @ask{@without};
	my %got = map { $_ => $node->safe_psql($db, $ask{$_}) } keys %ask;
	for (sort keys %got) { die "$db: $_: no rows, so nothing is compared" if $got{$_} eq '' }
	return \%got;
}

# Two of `answers`' results, query by query.
sub same_answers
{
	my ($got, $want, $what) = @_;
	is($got->{$_}, $want->{$_}, "$what: $_") for sort keys %$want;
}

# The indexes' definitions, with their options.
sub definitions { my ($node, $db) = @_; return $node->safe_psql($db, "SELECT pg_get_indexdef(c.oid) $indexes ORDER BY 1") }

# The aggregate's plan.
sub aggregate_plan { my ($node, $db) = @_; return $node->safe_psql($db, 'EXPLAIN (COSTS OFF) ' . aggregate_of($either[0])) }

# `verify`, every term encoded again, finds nothing wrong with any index of `$db`.
sub verified
{
	my ($node, $db, $what) = @_;
	my ($ret, $out, $err) = $node->psql($db, "SELECT c.oid::regclass, bitbm25.verify(c.oid::regclass, deep => true) $indexes");
	is($ret, 0, "$what: verify passes") or diag($err // '');
	is(scalar(split /\n/, $out), 9, "$what: for each of the 9 indexes") or diag($out);
}

# 300 new rows in each table, from id `$first`, and rows updated and deleted, old and new.
sub write_to
{
	my ($node, $db, $first) = @_;
	my $last = $first + 299;
	$node->safe_psql($db, join "\n", map { qq{
		INSERT INTO $_ SELECT g, $rows{$_} FROM generate_series($first, $last) g;
		UPDATE $_ SET id = id + 1000000 WHERE id % 11 = 0 AND id < 1000000;
		DELETE FROM $_ WHERE id % 7 = 0;
	} } sort keys %rows);
}

# Every index of `$db` built again.
sub reindex { my ($node, $db) = @_; $node->safe_psql($db, "SELECT format('REINDEX INDEX %s', c.oid::regclass) $indexes \\gexec") }

# Every query's rows are those the table holds, and the indexes verify.
sub as_the_tables
{
	my ($node, $db, $what) = @_;
	my $sql = sub { $node->safe_psql($db, $_[0]) };
	for (@matches)
	{
		my ($name, $table, $match, $truth) = @$_;
		is($sql->("SELECT id FROM $table WHERE $match ORDER BY id"), $sql->("SELECT id FROM $table WHERE $truth ORDER BY id"), "$what: $name, as the table has it");
	}
	is($sql->(count_of($either[0])), $sql->(count_of($either[1])), "$what: a count, as the table has it");
	is($sql->(aggregate_of($either[0])), $sql->(aggregate_of($either[1])), "$what: an aggregate, as the table has it");
	verified($node, $db, $what);
}

# The database goes on: writes (new ids from `$first`), VACUUM and REINDEX, the queries after each.
sub lives_on
{
	my ($node, $db, $what, $first) = @_;
	write_to($node, $db, $first);
	as_the_tables($node, $db, "$what, after writes");
	$node->safe_psql($db, 'VACUUM');
	as_the_tables($node, $db, "$what, after VACUUM");
	reindex($node, $db);
	as_the_tables($node, $db, "$what, after REINDEX");
	is($node->safe_psql($db, 'REFRESH MATERIALIZED VIEW kept; SELECT id FROM kept ORDER BY id'), $node->safe_psql($db, q{SELECT id FROM docs WHERE body ~ '\mw7\M' AND n < 60 ORDER BY id}), "$what: the materialized view refreshed");
}

# `$db` of `$from` dumped and restored as the new database `$as` of `$to`, with `$to`'s programs: as SQL
# through psql, or in the directory format with four jobs.
sub dump_and_restore
{
	my ($from, $db, $to, $as, $format) = @_;
	my $dump = PostgreSQL::Test::Utils::tempdir() . '/dump';
	$to->safe_psql('postgres', "CREATE DATABASE $as TEMPLATE template0");
	my ($source, $target) = ($from->connstr($db), $to->connstr($as));
	if ($format eq 'sql')
	{
		$to->command_ok(['pg_dump', '-f', $dump, '-d', $source], "$as: pg_dump");
		$to->command_ok(['psql', '-X', '-q', '-v', 'ON_ERROR_STOP=1', '-f', $dump, '-d', $target], "$as: psql restores it");
	}
	else
	{
		$to->command_ok(['pg_dump', '-Fd', '-j', '2', '-f', $dump, '-d', $source], "$as: pg_dump, two jobs");
		$to->command_ok(['pg_restore', '--exit-on-error', '-j', '4', '-d', $target, $dump], "$as: pg_restore, four jobs");
	}
}

# The databases that have cache files on `$node`, as <tablespace>/<database>.
sub cache_dirs { my ($node) = @_; return join ' ', sort map { m{/bitbm25_cache/(\d+/\d+)$} ? $1 : () } glob($node->data_dir . '/bitbm25_cache/*/*') }

1;
