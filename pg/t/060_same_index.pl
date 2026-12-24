# One table gives one index (scale_build_tests::builds_of_one_table_are_the_same, here with another
# scan of the table under way): under synchronize_seqscans a build's scan of a table over a quarter
# of shared_buffers starts where the other scan is, not at the first page, and wraps. Each index is
# built with no workers, 2 and 4, several times, and each time its segments hold the same bytes, and
# so after REINDEX.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('same_index');
$node->init;
$node->append_conf('postgresql.conf', qq{autovacuum = off
shared_buffers = 4MB
synchronize_seqscans = on
max_worker_processes = 16
max_parallel_workers = 8
max_parallel_workers_per_gather = 0
maintenance_work_mem = '256MB'
});
$node->start;
my $q = sub { $node->safe_psql('postgres', $_[0]) };
# t: rows of few lengths, a jsonb column whose keys k0 to k9 come one after another along the table and
# again, in reverse, in its second half, and whose texts under a and b are about as long; HOT chains,
# whose rows are indexed under their roots' ids
$q->(q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE t (id int, body text, n int, meta jsonb, note int) WITH (fillfactor = 80, parallel_workers = 4);
	INSERT INTO t SELECT g, 'w' || g % 50 || ' x' || g % 7 || repeat(' f', g % 11), g * 7919 % 1000,
		jsonb_build_object('k' || CASE WHEN g <= 15000 THEN g / 1501 ELSE 9 - (g - 15001) / 1500 END, 'v' || g % 5,
			'a', repeat('x ', g * 7919 % 1013 % 16), 'b', repeat('y ', g * 7907 % 1019 % 16)), 0
	FROM generate_series(1, 30000) g;
	UPDATE t SET note = 1 WHERE id % 5 = 0;
	VACUUM ANALYZE t;
});
cmp_ok($q->(q{SELECT pg_relation_size('t') / 8192}), '>', 2 * 128, 'the table is over a quarter of shared_buffers');

# the other scan, a cursor's: it stands somewhere in the table while a build runs (and holds a lock
# on the table that DROP INDEX would wait for, so each build makes an index of its own)
my $other = $node->background_psql('postgres');
$other->set_query_timer_restart();    # (the builds between its statements take longer than one session's time)
$other->query_safe('BEGIN');
my $n = 0;

my $with = q{tokenizer = 'whitespace'};
my %index = (
	'text' => "(body) WITH ($with, target_segment_count = 1)",
	'columns and jsonb paths' => "(body, n, meta) WITH ($with, target_segment_count = 1)",
	'only jsonb' => "(meta) WITH ($with, target_segment_count = 1)",
	'no text' => "(n) WITH (target_segment_count = 1)",
	'partition_by' => "(body, n) WITH ($with, partition_by = 'n', target_segment_count = 4)",
);
my $digest = sub { "SELECT string_agg(md5(b), ' ') FROM bitbm25.test_segment_bytes('i$n'::regclass) b" };
for my $what (sort keys %index)
{
	my ($want, @wrong);
	my $elsewhere = 0;
	$other->query_safe('DECLARE c CURSOR FOR SELECT id FROM t');
	for my $workers (0, 0, 2, 4, 0, 2, 4, 2, 4)
	{
		$n++;
		$other->query_safe('MOVE FORWARD 2500 FROM c');
		$elsewhere++ if $q->(q{SELECT (ctid::text::point)[0] > 0 FROM t LIMIT 1}) eq 't';
		my ($ret, $out, $err) = $node->psql('postgres', qq{SET max_parallel_maintenance_workers = $workers; SET bitbm25.build_summary_min_duration = 0;
			CREATE INDEX i$n ON t USING bitbm25 $index{$what}; @{[ $digest->() ]};}, on_error_die => 1);
		like($err, qr/bitbm25 build: \d+ rows, \d+ segments, \d+ bytes, $workers workers/, "$what: $workers workers");
		$want //= $out;
		push @wrong, "$workers workers" if $out ne $want;
		push @wrong, "REINDEX, $workers workers" if $q->("SET max_parallel_maintenance_workers = $workers; REINDEX INDEX i$n; @{[ $digest->() ]}") ne $want;
	}
	$other->query_safe('CLOSE c');
	cmp_ok($elsewhere, '>=', 6, "$what: scans of the table began past its first page");
	is(join(', ', @wrong), '', "$what: every build gave the first one's segments");
}
$other->query_safe('COMMIT');
$other->quit;
$node->stop;
done_testing();
