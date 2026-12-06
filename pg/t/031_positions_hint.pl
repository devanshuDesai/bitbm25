# phrase-needs-positions names the switchover for the field (query-language plan, Task 13, ruling
# 23): its HINT runs as given in psql at psql's defaults (no ON_ERROR_STOP), gives that field
# positions and no other, and leaves the old index serving when a step fails.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('hint');
$node->init;
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION pg_bitbm25');

# The HINT of `$sql`'s phrase-needs-positions error.
sub hint_of {
	my ($sql) = @_;
	my ($ret, $out, $err) = $node->psql('postgres', $sql);
	like($err, qr/See bitbm25 error phrase-needs-positions\./, "$sql needs positions");
	my ($hint) = $err =~ /^HINT:\s+(.*)$/m;
	return $hint;
}

# Runs `$sql` as a user would paste it into psql: statements on, errors or not.
sub paste {
	my ($sql) = @_;
	my ($ret, $out, $err) = $node->psql('postgres', $sql, on_error_stop => 0);
	return $err;
}

sub ids {
	my ($sql) = @_;
	return $node->safe_psql('postgres', $sql);
}

# the field gains positions; the other doesn't
$node->safe_psql('postgres', q{
	CREATE TABLE pt (id int, title text, body text);
	INSERT INTO pt VALUES (1, 'x y', 'a b'), (2, 'y x', 'b a');
	CREATE INDEX pt_idx ON pt USING bitbm25 (title, body bitbm25_text_ops (k1 = 2)) WITH (b = 0.5) WHERE id > 0;
});
my $q = q{SELECT id FROM pt WHERE id > 0 AND body ==> '"a b"' ORDER BY id};
my $hint = hint_of($q);
like($hint, qr/^CREATE INDEX CONCURRENTLY pt_idx_positions_\d+ ON public\.pt USING bitbm25 /, 'the HINT is the switchover');
my $err = paste($hint);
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
$err = paste(hint_of($jq));
unlike($err, qr/ERROR/, "the jsonb switchover runs ($err)");
is(ids($jq), '1', 'the path phrase is answered');
hint_of(q{SELECT id FROM pj WHERE title ==> '"x y"'});

# names that need quoting
$node->safe_psql('postgres', q{
	CREATE TABLE "q t" (id int, body text);
	INSERT INTO "q t" VALUES (1, 'a b');
	CREATE INDEX "q'idx" ON "q t" USING bitbm25 (body);
});
my $qq = q{SELECT id FROM "q t" WHERE body ==> '"a b"'};
$err = paste(hint_of($qq));
unlike($err, qr/ERROR/, "the quoted switchover runs ($err)");
is(ids($qq), '1', 'the quoted table answers the phrase');

# failures leave the old index serving: (i) the new name taken meanwhile by another table's index
$node->safe_psql('postgres', q{
	CREATE TABLE f1 (id int, body text); INSERT INTO f1 VALUES (1, 'a b');
	CREATE INDEX f1_idx ON f1 USING bitbm25 (body);
	CREATE TABLE other (id int, body text);
});
$hint = hint_of(q{SELECT id FROM f1 WHERE body ==> '"a b"'});
my ($new) = $hint =~ /^CREATE INDEX CONCURRENTLY (\S+) /;
$node->safe_psql('postgres', qq{CREATE INDEX $new ON other USING bitbm25 (body)});
$err = paste($hint);
like($err, qr/missing, not valid or not retired/, 'the swap refuses another table\'s index');
is(ids(q{SELECT id FROM f1 WHERE body ==> 'a'}), '1', 'f1_idx still answers');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'f1_idx'}), '1', 'f1_idx is kept');

# (ii) the new index left invalid (as a stopped concurrent build leaves it)
$node->safe_psql('postgres', q{
	CREATE TABLE f2 (id int, body text); INSERT INTO f2 VALUES (1, 'a b');
	CREATE INDEX f2_idx ON f2 USING bitbm25 (body);
});
$hint = hint_of(q{SELECT id FROM f2 WHERE body ==> '"a b"'});
($new) = $hint =~ /^CREATE INDEX CONCURRENTLY (\S+) /;
$node->safe_psql('postgres', qq{
	CREATE INDEX $new ON f2 USING bitbm25 (body) WITH (positions = true, retired = true);
	UPDATE pg_index SET indisvalid = false WHERE indexrelid = '$new'::regclass;
});
$err = paste($hint);
like($err, qr/missing, not valid or not retired/, 'the swap refuses an invalid index');
is(ids(q{SELECT id FROM f2 WHERE body ==> 'a'}), '1', 'f2_idx still answers');
is(ids(q{SELECT count(*) FROM pg_class WHERE relname = 'f2_idx'}), '1', 'f2_idx is kept');

$node->stop;
done_testing();
