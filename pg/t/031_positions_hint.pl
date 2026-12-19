# phrase-needs-positions names the switchover for the field (query-language plan, Task 13, ruling
# 23): its HINT runs as one file (psql -X -v ON_ERROR_STOP=1 -f), gives that field positions and no
# other, swaps and drops only the index it was made for, swaps in only a copy whose definition is
# the old index's as it is then (but for positions and retired), and leaves the old index serving
# when a step fails. It does nothing outside the database and cluster it was made in, nor once the
# old index is invalid or retired (in any spelling Postgres reads as true), and each refusal names
# the fresh HINT to get. Pasted at psql's
# defaults (no ON_ERROR_STOP), a failed swap drops nothing either.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;

my $node = PostgreSQL::Test::Cluster->new('hint');
$node->init;
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION pg_bitbm25');
my $dir = PostgreSQL::Test::Utils::tempdir();

# The HINT of `$sql`'s phrase-needs-positions error.
sub hint_of {
	my ($sql) = @_;
	my ($ret, $out, $err) = $node->psql('postgres', $sql);
	like($err, qr/See bitbm25 error phrase-needs-positions\./, "$sql needs positions");
	my ($hint) = $err =~ /^HINT:\s+(.*)$/m;
	return $hint;
}

# Runs `$sql` as the HINT says: saved as a file, then psql -X -v ON_ERROR_STOP=1 -f, in database
# `$db` (default postgres) as user `$user` (default the bootstrap superuser). Returns (psql's exit
# status, stderr).
sub run_file {
	my ($sql, $db, $user) = @_;
	open(my $f, '>', "$dir/swap.sql") or die "swap.sql: $!";
	print $f $sql;
	close($f);
	my ($out, $err) = ('', '');
	my $conn = $node->connstr($db // 'postgres') . (defined $user ? " user=$user" : '');
	IPC::Run::run(['psql', '-X', '-v', 'ON_ERROR_STOP=1', '-d', $conn, '-f', "$dir/swap.sql"], '>', \$out, '2>', \$err);
	return ($? >> 8, $err);
}

# Runs `$sql` as a user would paste it into psql: statements on, errors or not.
sub paste {
	my ($sql) = @_;
	my ($ret, $out, $err) = $node->psql('postgres', $sql, on_error_stop => 0);
	return $err;
}

sub ids {
	my ($sql, $db) = @_;
	return $node->safe_psql($db // 'postgres', $sql);
}

# `$t`'s indexes, by name, each marked * when retired (the option's value as Postgres parses it).
sub indexes_of {
	my ($t, $db) = @_;
	return ids(qq{SELECT string_agg(c.relname || CASE WHEN coalesce((SELECT option_value::boolean FROM pg_options_to_table(c.reloptions) WHERE option_name = 'retired'), false) THEN '*' ELSE '' END, ',' ORDER BY c.relname)
		FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = '$t'::regclass}, $db);
}

# the generated statements, wherever the HINT puts the CREATE among them
my $create = qr/(?:^|; )CREATE INDEX CONCURRENTLY/;

# the field gains positions; the other doesn't
$node->safe_psql('postgres', q{
	CREATE TABLE pt (id int, title text, body text);
	INSERT INTO pt VALUES (1, 'x y', 'a b'), (2, 'y x', 'b a');
	CREATE INDEX pt_idx ON pt USING bitbm25 (title, body bitbm25_text_ops (k1 = 2)) WITH (b = 0.5) WHERE id > 0;
});
my $q = q{SELECT id FROM pt WHERE id > 0 AND body ==> '"a b"' ORDER BY id};
my $hint = hint_of($q);
like($hint, qr/$create pt_idx_positions_\d+ ON public\.pt USING bitbm25 /, 'the HINT is the switchover');
my ($ret, $err) = run_file($hint);
is($ret, 0, "the switchover runs as a file ($err)");
unlike($err, qr/ERROR/, "the switchover runs ($err)");
is(ids($q), '1', 'the phrase is answered');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'pt_idx'}), '0', 'the old index is dropped');
is(ids(q{SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE c.relname LIKE 'pt_idx_positions_%' AND i.indisvalid AND NOT 'retired=true' = ANY (coalesce(c.reloptions, '{}'))}), '1', 'the new index serves');
hint_of(q{SELECT id FROM pt WHERE id > 0 AND title ==> '"x y"'});
is(ids(q{SELECT id FROM pt WHERE id > 0 AND body ==> 'a' ORDER BY id}), "1\n2", 'terms still answered');

# a jsonb path's field takes the index-level positions; the text column keeps none
$node->safe_psql('postgres', q{
	CREATE TABLE pj (id int, title text, meta jsonb);
	INSERT INTO pj VALUES (1, 'x y', '{"c": "a b"}'), (2, 'y x', '{"c": "b a"}');
	CREATE INDEX pj_idx ON pj USING bitbm25 (title, meta);
});
my $jq = q{SELECT id FROM pj WHERE meta->>'c' ==> '"a b"' ORDER BY id};
($ret, $err) = run_file(hint_of($jq));
is($ret, 0, "the jsonb switchover runs ($err)");
is(ids($jq), '1', 'the path phrase is answered');
hint_of(q{SELECT id FROM pj WHERE title ==> '"x y"'});

# names that need quoting
$node->safe_psql('postgres', q{
	CREATE TABLE "q t" (id int, body text);
	INSERT INTO "q t" VALUES (1, 'a b');
	CREATE INDEX "q'idx" ON "q t" USING bitbm25 (body);
});
my $qq = q{SELECT id FROM "q t" WHERE body ==> '"a b"'};
($ret, $err) = run_file(hint_of($qq));
is($ret, 0, "the quoted switchover runs ($err)");
is(ids($qq), '1', 'the quoted table answers the phrase');

# failures leave the old index serving: (i) the new name taken meanwhile by another table's index
$node->safe_psql('postgres', q{
	CREATE TABLE f1 (id int, body text); INSERT INTO f1 VALUES (1, 'a b');
	CREATE INDEX f1_idx ON f1 USING bitbm25 (body);
	CREATE TABLE other (id int, body text);
});
$hint = hint_of(q{SELECT id FROM f1 WHERE body ==> '"a b"'});
my ($new) = $hint =~ /$create (\S+) /;
$node->safe_psql('postgres', qq{CREATE INDEX $new ON other USING bitbm25 (body)});
$err = paste($hint);
like($err, qr/not the copy the HINT builds \(another table, not retired, no positions on the field\)/, 'the swap refuses another table\'s index');
is(ids(q{SELECT id FROM f1 WHERE body ==> 'a'}), '1', 'f1_idx still answers');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'f1_idx'}), '1', 'f1_idx is kept');

# (ii) the new index left invalid (as a stopped concurrent build leaves it)
$node->safe_psql('postgres', q{
	CREATE TABLE f2 (id int, body text); INSERT INTO f2 VALUES (1, 'a b');
	CREATE INDEX f2_idx ON f2 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM f2 WHERE body ==> '"a b"'});
($new) = $hint =~ /$create (\S+) /;
$node->safe_psql('postgres', qq{
	CREATE INDEX $new ON f2 USING bitbm25 (body bitbm25_text_ops (positions = true)) WITH (retired = true);
	UPDATE pg_index SET indisvalid = false WHERE indexrelid = '$new'::regclass;
});
$err = paste($hint);
like($err, qr/not the copy the HINT builds \(not valid\)/, 'the swap refuses an invalid index');
is(ids(q{SELECT id FROM f2 WHERE body ==> 'a'}), '1', 'f2_idx still answers');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'f2_idx'}), '1', 'f2_idx is kept');
# the swap failed, so the drop that follows it finds nothing and drops nothing
like($err, qr/NOTICE:  index "\S+" does not exist, skipping/, 'the drop after the failed swap finds nothing');
unlike($err, qr/ERROR:  index "\S+" does not exist/, 'and is no error');
is(ids(q{SELECT count(*) FROM pg_index WHERE indrelid = 'f2'::regclass}), '2', 'f2 keeps both its indexes');

# (iii) the old index dropped and another made under its name, on another table, between the HINT
# and the run: the swap refuses (the HINT names the old index by OID) and the script stops
$node->safe_psql('postgres', q{
	CREATE TABLE f3 (id int, body text); INSERT INTO f3 VALUES (1, 'a b');
	CREATE INDEX f3_idx ON f3 USING bitbm25 (body);
	CREATE TABLE f3b (id int, body text); INSERT INTO f3b VALUES (1, 'a b');
});
$hint = hint_of(q{SELECT id FROM f3 WHERE body ==> '"a b"'});
$node->safe_psql('postgres', q{DROP INDEX f3_idx; CREATE INDEX f3_idx ON f3b USING bitbm25 (body)});
my $other = ids(q{SELECT 'f3_idx'::regclass::oid});
($ret, $err) = run_file($hint);
isnt($ret, 0, 'the switchover stops');
like($err, qr/the old index \(OID \d+\) is gone/, 'the swap refuses another index of the old one\'s name');
is(ids(qq{SELECT relname FROM pg_class WHERE oid = $other AND NOT 'retired=true' = ANY (coalesce(reloptions, '{}'))}), 'f3_idx', 'that index is kept, serving, under its name');
my (undef, $answer) = $node->psql('postgres', q{SELECT id FROM f3b WHERE body ==> 'a'});
is($answer, '1', 'and still answers');

# (iv) the retired name taken when the SQL runs: the rename refuses, the script stops, and both the
# old index and the one holding that name are kept
$node->safe_psql('postgres', q{
	CREATE TABLE f4 (id int, body text); INSERT INTO f4 VALUES (1, 'a b');
	CREATE INDEX f4_idx ON f4 USING bitbm25 (body);
	CREATE TABLE f4b (id int, body text);
});
$hint = hint_of(q{SELECT id FROM f4 WHERE body ==> '"a b"'});
my ($retired) = $hint =~ /DROP INDEX CONCURRENTLY (?:IF EXISTS )?[^.\s]+\.(\S+);/;
$node->safe_psql('postgres', qq{CREATE INDEX $retired ON f4b USING bitbm25 (body)});
($ret, $err) = run_file($hint);
isnt($ret, 0, 'the switchover stops');
like($err, qr/relation "\Q$retired\E" already exists/, 'the rename refuses the taken name');
is(ids(qq{SELECT count(*) FROM pg_class WHERE relname IN ('f4_idx', '$retired')}), '2', 'the old index and the one holding the name are kept');
is(ids(q{SELECT id FROM f4 WHERE body ==> 'a'}), '1', 'f4_idx still answers');

# (v) the new name taken by an index on the same table, valid and retired, without positions:
# pasted, the CREATE fails and the swap refuses that index, so nothing is dropped
$node->safe_psql('postgres', q{
	CREATE TABLE f5 (id int, body text); INSERT INTO f5 VALUES (1, 'a b');
	CREATE INDEX f5_idx ON f5 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM f5 WHERE body ==> '"a b"'});
($new) = $hint =~ /$create (\S+) /;
$node->safe_psql('postgres', qq{CREATE INDEX $new ON f5 USING bitbm25 (body) WITH (retired = true)});
$err = paste($hint);
like($err, qr/not the copy the HINT builds \(no positions on the field\)/, 'the swap refuses an index without positions');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'f5_idx'}), '1', 'f5_idx is kept');
is(ids(q{SELECT id FROM f5 WHERE body ==> 'a'}), '1', 'f5_idx still answers');
is(ids(q{SELECT count(*) FROM pg_index WHERE indrelid = 'f5'::regclass}), '2', 'f5 keeps both its indexes');

# (vi) a copy made under the new name beforehand, valid, retired and with positions on the field,
# that differs from the old index in one part: pasted, the CREATE fails and the swap refuses that
# copy, naming the part, so the old index keeps serving
sub refuses_copy {
	my ($t, $part, $copy) = @_;
	$node->safe_psql('postgres', qq{
		CREATE TABLE $t (id int, title text, body text); INSERT INTO $t VALUES (1, 'x y', 'a b');
		CREATE INDEX ${t}_idx ON $t USING bitbm25 (title, body) WHERE id > 0;
	});
	my $hint = hint_of(qq{SELECT id FROM $t WHERE id > 0 AND body ==> '"a b"'});
	my ($new) = $hint =~ /$create (\S+) /;
	$node->safe_psql('postgres', "CREATE INDEX $new ON $t USING bitbm25 $copy");
	my $err = paste($hint);
	like($err, qr/not the copy the HINT builds \(\Q$part\E\)/, "the swap refuses a copy with $part");
	is(ids(qq{SELECT count(*) FROM pg_class WHERE relname = '${t}_idx' AND NOT 'retired=true' = ANY (coalesce(reloptions, '{}'))}), '1', "${t}_idx is kept, serving");
}
refuses_copy('g1', 'another predicate', q{(title, body bitbm25_text_ops (positions = true)) WITH (retired = true) WHERE id > 1});
refuses_copy('g2', 'other operator classes', q{(title bitbm25_keyword_ops, body bitbm25_text_ops (positions = true)) WITH (retired = true) WHERE id > 0});
refuses_copy('g3', 'other collations', q{(title COLLATE "C", body bitbm25_text_ops (positions = true)) WITH (retired = true) WHERE id > 0});
refuses_copy('g4', 'other column options', q{(title bitbm25_text_ops (k1 = 3), body bitbm25_text_ops (positions = true)) WITH (retired = true) WHERE id > 0});
refuses_copy('g5', 'other options', q{(title, body bitbm25_text_ops (positions = true)) WITH (retired = true, b = 0.3) WHERE id > 0});

# (vii) the old index changed after the HINT was made: run as a file, the copy is built from the
# HINT, the swap compares it with the old index as it now is and refuses it, and the script stops
$node->safe_psql('postgres', q{
	CREATE TABLE g6 (id int, body text); INSERT INTO g6 VALUES (1, 'a b');
	CREATE INDEX g6_idx ON g6 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM g6 WHERE body ==> '"a b"'});
$node->safe_psql('postgres', q{ALTER INDEX g6_idx SET (score_stop_words = 'a')});
($ret, $err) = run_file($hint);
isnt($ret, 0, 'the switchover stops');
like($err, qr/not the copy the HINT builds \(other options\)/, 'the swap refuses a copy without the old index\'s new score_stop_words');
like($err, qr/drop it, then run the query again for a fresh HINT from the current index/, 'and names the fresh HINT, not the stale CREATE');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'g6_idx' AND 'score_stop_words=a' = ANY (reloptions) AND NOT 'retired=true' = ANY (reloptions)}), '1', 'g6_idx is kept, serving, with its score_stop_words');

# (viii) the copy built in another tablespace (the session's default_tablespace): refused alike
$node->safe_psql('postgres', q{
	SET allow_in_place_tablespaces = on; CREATE TABLESPACE g7_ts LOCATION '';
	CREATE TABLE g7 (id int, body text); INSERT INTO g7 VALUES (1, 'a b');
	CREATE INDEX g7_idx ON g7 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM g7 WHERE body ==> '"a b"'});
($ret, $err) = run_file("SET default_tablespace = g7_ts; $hint");
isnt($ret, 0, 'the switchover stops');
like($err, qr/not the copy the HINT builds \(another tablespace\)/, 'the swap refuses a copy in another tablespace');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'g7_idx' AND reltablespace = 0 AND NOT 'retired=true' = ANY (coalesce(reloptions, '{}'))}), '1', 'g7_idx is kept, serving');

# (ix) run in a copy of the database (CREATE DATABASE ... TEMPLATE: the same OIDs and definitions),
# the switchover refuses before it builds anything, naming both databases
$node->safe_psql('postgres', q{
	CREATE TABLE h1 (id int, body text); INSERT INTO h1 VALUES (1, 'a b');
	CREATE INDEX h1_idx ON h1 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM h1 WHERE body ==> '"a b"'});
$node->safe_psql('template1', 'CREATE DATABASE hint_copy TEMPLATE postgres');
is(ids(q{SELECT 'h1_idx'::regclass::oid}, 'hint_copy'), ids(q{SELECT 'h1_idx'::regclass::oid}), 'the copy holds the index under its OID');
($ret, $err) = run_file($hint, 'hint_copy');
isnt($ret, 0, 'the switchover stops in the copy');
like($err, qr/this HINT is for database postgres of cluster \d+, and this is database hint_copy of cluster \d+: nothing was done/, 'the switchover refuses another database');
like($err, qr/run it there, or run the query again here for a fresh HINT from the current index/, 'and names the fresh HINT');
is(indexes_of('h1', 'hint_copy'), 'h1_idx', 'the copy\'s index is kept, serving, and nothing was built beside it');
is(ids(q{SELECT id FROM h1 WHERE body ==> 'a'}, 'hint_copy'), '1', 'and still answers');

# (x) the HINT made in another cluster (another system identifier, the same database name): refused
# alike
$node->safe_psql('postgres', q{
	CREATE TABLE h2 (id int, body text); INSERT INTO h2 VALUES (1, 'a b');
	CREATE INDEX h2_idx ON h2 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM h2 WHERE body ==> '"a b"'});
my $sysid = ids(q{SELECT system_identifier FROM pg_control_system()});
ok($hint =~ s/(?<!\d)\Q$sysid\E(?!\d)/1/g, 'the HINT carries the cluster\'s system identifier');
($ret, $err) = run_file($hint);
isnt($ret, 0, 'the switchover stops');
like($err, qr/this HINT is for database postgres of cluster 1, and this is database postgres of cluster \Q$sysid\E: nothing was done/, 'the switchover refuses another cluster');
is(indexes_of('h2'), 'h2_idx', 'h2_idx is kept, serving, and nothing was built beside it');

# (xi) the old index retired (another index took over) or invalid when the SQL runs: refused before
# anything is built, naming the fresh HINT. Postgres keeps the spelling given ('on', 1) in reloptions
# and reads it as true, so those are retired too.
for my $case (['h3', q{CREATE INDEX h3_other ON h3 USING bitbm25 (body); ALTER INDEX h3_idx SET (retired = true)}, 'retired', 'h3_idx*,h3_other'],
	['h6', q{CREATE INDEX h6_other ON h6 USING bitbm25 (body); ALTER INDEX h6_idx SET (retired = 'on')}, 'retired', 'h6_idx*,h6_other'],
	['h7', q{CREATE INDEX h7_other ON h7 USING bitbm25 (body); ALTER INDEX h7_idx SET (retired = 1)}, 'retired', 'h7_idx*,h7_other'],
	['h9', q{CREATE INDEX h9_other ON h9 USING bitbm25 (body); ALTER INDEX h9_idx SET (k1 = 1.2); ALTER INDEX h9_idx SET (retired = 'on')}, 'retired', 'h9_idx*,h9_other'],
	['h4', q{UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'h4_idx'::regclass}, 'not valid', 'h4_idx']) {
	my ($t, $change, $state, $kept) = @$case;
	$node->safe_psql('postgres', qq{
		CREATE TABLE $t (id int, body text); INSERT INTO $t VALUES (1, 'a b');
		CREATE INDEX ${t}_idx ON $t USING bitbm25 (body);
	});
	my $hint = hint_of(qq{SELECT id FROM $t WHERE body ==> '"a b"'});
	$node->safe_psql('postgres', $change);
	my ($ret, $err) = run_file($hint);
	isnt($ret, 0, "the switchover stops ($state)");
	like($err, qr/the old index \(OID \d+\) is \Q$state\E: nothing was done; run the query again for a fresh HINT from the current index/, "the switchover refuses an old index $state");
	is(indexes_of($t), $kept, "$t keeps its indexes as they were, and nothing was built beside them");
}

# a copy made under the new name beforehand, retired as 'on' and otherwise the copy the HINT
# builds: the swap reads its retired as Postgres does and takes it (pasted, the CREATE fails on the
# name), so the old index is dropped and the copy answers
$node->safe_psql('postgres', q{
	CREATE TABLE h8 (id int, body text); INSERT INTO h8 VALUES (1, 'a b');
	CREATE INDEX h8_idx ON h8 USING bitbm25 (body);
});
my $h8 = q{SELECT id FROM h8 WHERE body ==> '"a b"'};
$hint = hint_of($h8);
($new) = $hint =~ /$create (\S+) /;
$node->safe_psql('postgres', qq{CREATE INDEX $new ON h8 USING bitbm25 (body bitbm25_text_ops (positions = true)) WITH (retired = 'on')});
$err = paste($hint);
unlike($err, qr/not the copy the HINT builds/, "the swap takes a copy retired as 'on' ($err)");
is(indexes_of('h8'), $new, 'the old index is dropped and the copy is no longer retired');
(undef, $answer) = $node->psql('postgres', $h8);
is($answer, '1', 'the phrase is answered');

# (xii) the table's owner, not a superuser, runs it: the guard reads the cluster's identifier
# through pg_control_system(), which PUBLIC may execute
$node->safe_psql('postgres', q{
	CREATE ROLE hint_owner LOGIN; GRANT CREATE ON SCHEMA public TO hint_owner; SET ROLE hint_owner;
	CREATE TABLE h5 (id int, body text); INSERT INTO h5 VALUES (1, 'a b');
	CREATE INDEX h5_idx ON h5 USING bitbm25 (body);
});
my $h5 = q{SELECT id FROM h5 WHERE body ==> '"a b"'};
($ret, $err) = run_file(hint_of($h5), 'postgres', 'hint_owner');
is($ret, 0, "the owner's switchover runs ($err)");
is(ids($h5), '1', 'the phrase is answered');

$node->stop;
done_testing();
