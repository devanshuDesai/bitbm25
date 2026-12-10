# The truncation NOTICE (piece 4, ruling R10): once per top-level statement, through SPI, DO and
# a statement that failed after truncating. Real top-level statements of one session.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('functions_notice');
$node->init;
$node->append_conf('postgresql.conf', 'max_parallel_workers_per_gather = 0');
$node->start;
$node->safe_psql('postgres', q{
	CREATE EXTENSION pg_bitbm25;
	CREATE TABLE big (t text);
	INSERT INTO big VALUES (repeat('x', 400000) || ' needle');
});
my $hl = q{bitbm25.highlight(big.t, query => 'nee', tokenizer => 'ngram', ngram_min => 1, ngram_max => 3)};
my $s = $node->background_psql('postgres', on_error_stop => 0);
# each highlight takes seconds in a debug build: time out per query, not per session
$s->set_query_timer_restart;

# NOTICE lines a statement raised, and its stderr
sub run {
	my ($sql) = @_;
	$s->{stderr} = '';
	$s->query($sql);
	my $err = $s->{stderr};
	my $n = () = $err =~ /NOTICE:/g;
	return ($n, $err);
}

run("SELECT length($hl) FROM big");    # warm-up: installs the hooks
my ($n, $err) = run("SELECT length($hl) FROM big, generate_series(1, 3)");
is($n, 1, 'one NOTICE for a statement that truncates three times');
like($err, qr/highlight-truncated/, 'the NOTICE names its id');
like($err, qr/only the first 349525 of 400007 bytes of a document were highlighted \(the field's analyzer stacks tokens\)/, 'the DETAIL');
($n) = run("SELECT length($hl) FROM big, generate_series(1, 3)");
is($n, 1, 'the next statement raises its own');

$s->{stderr} = '';
$s->query_safe(qq{CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS \$\$ DECLARE n int; BEGIN SELECT length($hl) INTO n FROM big; RETURN n; END \$\$});
($n) = run("SELECT f() FROM generate_series(1, 3)");
is($n, 1, 'SPI statements of one top-level statement share its NOTICE');
($n) = run(qq{DO \$\$ DECLARE n int; BEGIN FOR i IN 1..3 LOOP SELECT length($hl) INTO n FROM big; END LOOP; END \$\$});
is($n, 1, 'a DO block raises one');

($n, $err) = run("SELECT length($hl), 1 / (g - 1) FROM big, generate_series(1, 1) g");
like($err, qr/division by zero/, 'the statement failed after truncating');
($n) = run("SELECT length($hl) FROM big");
is($n, 1, 'the statement after a failed one still raises its NOTICE');

# a failing utility statement after the hooks are in (0b's ProcessUtility hook re-throws): the
# nesting level comes back, and the next statement still raises its NOTICE
($n, $err) = run("DROP TABLE nope");
like($err, qr/does not exist/, 'the utility statement failed');
($n) = run("SELECT length($hl) FROM big");
is($n, 1, 'the statement after a failed utility statement still raises its NOTICE');
($n) = run("SELECT length($hl) FROM big");
is($n, 1, 'and so does the one after it (the nesting level came back)');

$s->quit;
$node->stop;
done_testing();
