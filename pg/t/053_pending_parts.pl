# Per-backend pending parts across a real flush (write-path plan R20, I10, I22). A flush parks
# holding the structure lock while appends go on without it; a reader with reuse on builds parts
# over the list; the flush publishes a head inside the reader's oldest part, which the reader then
# drops and rebuilds from the new head, keeping its newer part. Plain records, mixed record kinds,
# covered values against a twin table, and an index with partition_by. Then Task 3's captured
# descriptor case (t/050 (d)) with the reader's build incremental and straddling, and a fresh
# backend's reference build, whose peak doesn't depend on another backend's parts.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('parts');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\nshared_preload_libraries = 'injection_points'\nmax_worker_processes = 16");
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
$q->(q{CREATE EXTENSION pg_bitbm25; CREATE EXTENSION injection_points});
if ($q->(q{SELECT to_regproc('bitbm25.test_reference_check') IS NULL}) eq 't') {
	plan skip_all => 'needs an install built with injection points';
}

# measure_pending_peaks only reads: inside an open transaction that has no id, it leaves none
# assigned (a sampled query must not write WAL on one side only; W0m's shape).
{
	$q->(q{
		CREATE TABLE mp (id int, body text);
		INSERT INTO mp SELECT g, 'w' || g % 10 FROM generate_series(1, 300) g;
		CREATE INDEX mp_idx ON mp USING bitbm25 (body) WITH (max_mutable_segment_size = 67108864);
		INSERT INTO mp SELECT g, 'w' || g % 10 || ' late' FROM generate_series(1001, 1100) g;
	});
	is($q->(q{BEGIN; SELECT count(*) FROM bitbm25.measure_pending_peaks('mp_idx'::regclass, $$SELECT id FROM mp WHERE body ==> 'w1 OR late'$$); SELECT txid_current_if_assigned() IS NULL; COMMIT;}),
		"1\nt", 'measure_pending_peaks assigns no transaction id');
}

my @words = ('common', 'a1', 'b1', 'c2', 'd3', 'w1 OR a1', 'w2 b1', 'p');

# The straddle (I10) on table $t, in one of four variants.
sub straddle {
	my ($t, $variant) = @_;
	my $idx = "${t}_idx";
	my $cols = $variant eq 'covered' ? 'body, n, doc' : $variant eq 'partitioned' ? 'body, grp, doc' : 'body, doc';
	my $with = 'max_mutable_segment_size = 67108864' . ($variant eq 'partitioned' ? ", partition_by = 'grp'" : '') . ($variant eq 'mixed' ? ', pending_analyzed = false' : '');
	my @tables = ($t, $variant eq 'covered' ? ("${t}_twin") : ());
	for my $x (@tables) {
		$q->(qq{
			CREATE TABLE $x (id int, body text, n int, grp int, doc jsonb);
			INSERT INTO $x SELECT g, 'w' || g % 10 || ' common', g % 13, g % 3, jsonb_build_object('a', g) FROM generate_series(1, 300) g;
			CREATE INDEX ${x}_idx ON $x USING bitbm25 ($cols) WITH ($with);
		});
	}
	my $rows = sub {
		my ($word, $from, $n, $doc) = @_;
		my $sql = "SELECT g, '$word common w' || g % 10, g % 13, g % 3, $doc FROM generate_series($from, $from + $n - 1) g";
		$q->("INSERT INTO $_ $sql") for @tables;
	};
	my $covered = sub {
		my ($x) = @_;
		(qq{SELECT array_agg(id ORDER BY id) FROM $x WHERE body ==> 'common' AND n > 7},
		 qq{SELECT array_agg(id ORDER BY id) FROM $x WHERE body ==> 'b1 OR c2' AND n BETWEEN 2 AND 5},
		 qq{SELECT id, bitbm25.score(ctid) FROM $x WHERE body ==> 'w1 OR d3' AND n % 2 = 0 ORDER BY 2 DESC, id LIMIT 20});
	};

	# 1: batch 1a under D, then a row with a new jsonb path P, committed: D + 1 published
	$rows->('a1', 1001, 100, q{jsonb_build_object('a', g)});
	$q->("ALTER INDEX $idx SET (pending_analyzed = true)") if $variant eq 'mixed';
	$q->("INSERT INTO $_ VALUES (1500, 'p common', 1, 1, '{\"p\": \"x\"}')") for @tables;
	like($q->("SELECT split_part(bitbm25.test_pending_json('$idx'::regclass), ';', 1)"), qr/\bp\b/, "$variant: P's descriptor is published");

	# 2: A's flush parks after writing its segment, holding the structure lock
	my $a = $node->background_psql('postgres', on_error_stop => 0);
	$a->set_query_timer_restart();
	my $apid = $a->query_safe('SELECT pg_backend_pid()');
	$a->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-flush-after-write', 'wait')});
	$a->query_until(qr/started/, "\\echo started\nVACUUM $t;\n");
	$node->wait_for_event('client backend', 'bitbm25-flush-after-write');
	my $held = "SELECT count(*) FROM pg_locks WHERE locktype = 'page' AND relation = '$idx'::regclass AND granted AND pid = $apid";
	is($q->($held), '1', "$variant: the parked flush holds the structure lock");

	# 3: batch 1b, under P without extending it: no structure lock needed
	$rows->('b1', 2001, 100, q{jsonb_build_object('p', 'y' || g)});
	is($q->($held), '1', "$variant: batch 1b was appended while the flush held the lock");
	is($q->(q{SELECT count(*) FROM pg_locks WHERE locktype = 'page' AND NOT granted}), '0', "$variant: nothing waited for it");

	# R: reuse on; after each query the exactness reference holds, and covered values match the twin
	my $r = $node->background_psql('postgres', on_error_stop => 0);
	$r->set_query_timer_restart();
	$r->query_safe('SET bitbm25.enable_pending_reuse = on');
	my $counters = sub { [split /\|/, $r->query_safe(q{SELECT part_builds, rows_added, compactions, rows_rewritten FROM bitbm25.measure_pending_counters()})] };
	my $parts = sub { $r->query_safe("SELECT string_agg(rows::text, ',') FROM bitbm25.test_pending_parts('$idx'::regclass)") };
	my $lens = sub { [split /\n/, $r->query_safe("SELECT rows || ':' || cached_len || ':' || actual_len FROM bitbm25.test_pending_parts('$idx'::regclass)")] };
	my $read = sub {
		my ($what) = @_;
		$r->query_safe("SELECT count(*) FROM $t WHERE body ==> 'common'");
		for my $w (@words) {
			like($r->query_safe("SELECT bitbm25.test_reference_check('$idx'::regclass, '$w')"), qr/^ok /, "$variant, $what: the reference for '$w'");
		}
		if ($variant eq 'covered') {
			my @mine = $covered->($t);
			my @twin = $covered->("${t}_twin");
			is($r->query_safe($mine[$_]), $q->($twin[$_]), "$variant, $what: covered values, query $_") for 0 .. $#mine;
		}
	};

	# 4: one part spanning 1a, the row and 1b
	$read->('step 4');
	is($parts->(), '201', "$variant: one part over 1a, P's row and 1b");

	# 5: batch 2, a second part
	$rows->('c2', 3001, 50, q{jsonb_build_object('p', 'z')});
	$read->('step 5');
	is($parts->(), '201,50', "$variant: batch 2 a part of its own");
	my $p2 = $lens->()->[1];

	# 6: the flush publishes; the head lies inside P1
	$q->(q{SELECT injection_points_detach('bitbm25-flush-after-write')});
	$q->(q{SELECT injection_points_wakeup('bitbm25-flush-after-write')});
	$a->query(q{SELECT 'flushed'});
	unlike($a->{stderr}, qr/ERROR/, "$variant: the flush finished") or diag($a->{stderr});
	$a->quit;

	# 7: P1 straddled and dropped, its remainder (1b) rebuilt, P2 kept
	my $before = $counters->();
	$read->('step 7');
	is($parts->(), '100,50', "$variant: the remainder rebuilt beside batch 2");
	is($lens->()->[1], $p2, "$variant: P2's rows and cached length unchanged");
	my $after = $counters->();
	is(join(',', map { $after->[$_] - $before->[$_] } 0 .. 3), '1,100,0,0', "$variant: one part build of 100 rows, no compaction");

	# 8: batch 3 makes merge_plan compact
	$q->("ALTER INDEX $idx SET (pending_analyzed = false)") if $variant eq 'mixed';
	$rows->('d3', 4001, 300, q{jsonb_build_object('p', 'w')});
	$before = $counters->();
	$read->('step 8');
	$after = $counters->();
	my @now = split /,/, $parts->();
	is($after->[2] - $before->[2], 1, "$variant: one compaction (parts $before->[2] -> @now)");
	is($after->[3] - $before->[3], $now[-1], "$variant: rows rewritten are the merged run's");
	if ($variant eq 'mixed') {
		my $kinds = $q->("SELECT array_to_string(bitbm25.test_pending_kinds('$idx'::regclass), ',')");
		like($kinds, qr/analyzed/, "$variant: analyzed records");
		like($kinds, qr/raw/, "$variant: raw records");
	}
	$r->quit;
}

straddle('sp', 'plain');
straddle('sm', 'mixed');
straddle('sc', 'covered');
straddle('sg', 'partitioned');

# Task 3's t/050 (d) with R building incrementally and straddling: R holds parts [201, 50] when a
# flush publishes a head inside the older; R's next build reads only the remainder, parks there
# while another session publishes a newer descriptor (a new jsonb path) and appends under it, and
# answers with the view it captured. Raw and pre-analyzed records.
for my $analyzed ('false', 'true') {
	my $t = "dd_$analyzed";
	$q->(qq{
		CREATE TABLE $t (id int, body text, doc jsonb);
		INSERT INTO $t SELECT g, 'w' || g % 10 || ' apple', jsonb_build_object('a', g) FROM generate_series(1, 300) g;
		CREATE INDEX ${t}_idx ON $t USING bitbm25 (body, doc) WITH (max_mutable_segment_size = 67108864, pending_analyzed = $analyzed);
		INSERT INTO $t SELECT g, 'w' || g % 10 || ' apple first', jsonb_build_object('a', g) FROM generate_series(1001, 1100) g;
	});
	my $a = $node->background_psql('postgres', on_error_stop => 0);
	$a->set_query_timer_restart();
	$a->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-flush-after-write', 'wait')});
	$a->query_until(qr/started/, "\\echo started\nVACUUM $t;\n");
	$node->wait_for_event('client backend', 'bitbm25-flush-after-write');
	$q->("INSERT INTO $t SELECT g, 'w' || g % 10 || ' apple second', jsonb_build_object('a', g) FROM generate_series(2001, 2100) g");
	my $r = $node->background_psql('postgres', on_error_stop => 0);
	$r->set_query_timer_restart();
	$r->query_safe('SET bitbm25.enable_pending_reuse = on');
	$r->query_safe("SELECT count(*) FROM $t WHERE body ==> 'apple'");
	$q->("INSERT INTO $t SELECT g, 'w' || g % 10 || ' apple third', jsonb_build_object('a', g) FROM generate_series(3001, 3050) g");
	$r->query_safe("SELECT count(*) FROM $t WHERE body ==> 'apple'");
	is($r->query_safe("SELECT string_agg(rows::text, ',') FROM bitbm25.test_pending_parts('${t}_idx'::regclass)"), '200,50', "(d) records $analyzed: R holds two parts");
	$q->(q{SELECT injection_points_detach('bitbm25-flush-after-write')});
	$q->(q{SELECT injection_points_wakeup('bitbm25-flush-after-write')});
	$a->query(q{SELECT 'flushed'});
	$a->quit;
	my $pre = $q->("SELECT bitbm25.test_search_bits('${t}_idx'::regclass, 'apple', 1000)");
	$r->query_safe(q{SELECT injection_points_set_local(); SELECT injection_points_attach('bitbm25-pending-before-decode', 'wait')});
	$r->query_until(qr/started/, "\\echo started\nSELECT bitbm25.test_reference_check('${t}_idx'::regclass, 'apple');\n");
	$node->wait_for_event('client backend', 'bitbm25-pending-before-decode');
	$q->("INSERT INTO $t VALUES (9000, 'w1 apple late', jsonb_build_object('late', 1))");
	like($q->("SELECT split_part(bitbm25.test_pending_json('${t}_idx'::regclass), ';', 1)"), qr/\blate\b/, "(d) records $analyzed: the newer descriptor is published");
	$q->(q{SELECT injection_points_detach('bitbm25-pending-before-decode')});
	$q->(q{SELECT injection_points_wakeup('bitbm25-pending-before-decode')});
	my $out = $r->query(q{SELECT 'done'});
	unlike($r->{stderr}, qr/ERROR/, "(d) records $analyzed: no error") or diag($r->{stderr});
	like($out, qr/^\Qok $pre\E$/m, "(d) records $analyzed: the incremental build answers with the captured view");
	is($r->query_safe("SELECT string_agg(rows::text, ',') FROM bitbm25.test_pending_parts('${t}_idx'::regclass)"), '100,50', "(d) records $analyzed: the remainder rebuilt, the newer part kept");
	$r->quit;
}

# A fresh reference (I22): a new backend's reference build over a capture read in session A, with
# writers paused, is complete, and its peak is the same within 64 kB whether A holds 16 MB of
# parts or none. (Each of its queries takes seconds: 100 MB took one past a session's timer of three
# minutes on a slow machine.)
{
	$q->(q{
		CREATE TABLE fr (id int, body text);
		INSERT INTO fr VALUES (0, 'seed');
		CREATE INDEX fr_idx ON fr USING bitbm25 (body) WITH (max_mutable_segment_size = 2147483647);
		INSERT INTO fr SELECT g, 'w' || g % 10 || ' ' || bitbm25.test_entropy_text(g, 9000) FROM generate_series(1, 2000) g;
	});
	my $a = $node->background_psql('postgres', on_error_stop => 0);
	$a->set_query_timer_restart();
	my ($gen) = $a->query_safe(q{SELECT generation FROM bitbm25.measure_manifest_state('fr_idx'::regclass)});
	my $tail = $a->query_safe(q{SELECT ordinal << 16 | lower FROM bitbm25.test_pending_pages('fr_idx'::regclass) ORDER BY ordinal DESC LIMIT 1});
	my $fresh = sub { $q->("SELECT peak || ',' || complete FROM bitbm25.measure_single_reference('fr_idx'::regclass, $gen, -1, $tail)") };
	my ($none, $c0) = split /,/, $fresh->();
	is($c0, 'true', 'the fresh reference is complete with A holding no parts');
	$a->query_safe('SET bitbm25.enable_pending_reuse = on');
	$a->query_safe(q{SELECT count(*) FROM fr WHERE body ==> 'w1'});
	my $held = $a->query_safe(q{SELECT sum(cached_len) FROM bitbm25.test_pending_parts('fr_idx'::regclass)});
	cmp_ok($held, '>=', 16_000_000, "A holds 16 MB of parts ($held bytes)");
	my ($some, $c1) = split /,/, $fresh->();
	is($c1, 'true', 'and complete with A holding them');
	cmp_ok(abs($some - $none), '<=', 64 * 1024, "its peak is the same within 64 kB ($none, $some)");
	# A's last query comes after the measurement, which can outlast A's timer (quit checks it)
	is($a->query_safe(q{SELECT sum(cached_len) FROM bitbm25.test_pending_parts('fr_idx'::regclass)}), $held, 'A held its parts throughout');
	$a->quit;
}

$node->stop;
done_testing();
