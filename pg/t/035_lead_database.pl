# The Lead comparison tests' database rule (t/LeadServer.pm), without Lead: a plain cluster stands
# in for the LEAD_PORT server. A test works in a database it creates for the run and drops it when
# the test exits, passed or failed, keeping the test's exit status; nothing in any other database
# is created, altered or dropped.
use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use IPC::Run;
use FindBin;

# reached as LeadServer reaches Lead: on 127.0.0.1, as user postgres
my $lead = PostgreSQL::Test::Cluster->new('lead_standin');
$lead->init;
$lead->append_conf('postgresql.conf', "listen_addresses = '127.0.0.1'");
$lead->start;
$lead->safe_psql('postgres', q{
	DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'postgres') THEN CREATE ROLE postgres SUPERUSER LOGIN; END IF; END $$;
	CREATE TABLE docs (sentinel text); INSERT INTO docs VALUES ('keep');
});
my $databases = $lead->safe_psql('postgres', 'SELECT string_agg(datname, \' \' ORDER BY datname) FROM pg_database');

# A Lead test's process: the setup t/030 runs on Lead (DROP and CREATE of docs), then `$end`.
# Returns (exit status, the database it worked in, stderr).
sub lead_test {
	my ($end) = @_;
	my $code = q{
		use LeadServer;
		my ($out, $err) = LeadServer->new->run('DROP TABLE IF EXISTS docs; CREATE TABLE docs (id int); SELECT current_database()');
		die "Lead: $err" if $err ne '';
		print $out;
	} . $end;
	local $ENV{LEAD_PORT} = $lead->port;
	my ($out, $err) = ('', '');
	IPC::Run::run([$^X, (map { "-I$_" } $FindBin::RealBin, @INC), '-e', $code], '>', \$out, '2>', \$err);
	return ($? >> 8, $out, $err);
}

for my $end ('exit 0;', 'die "failing on purpose\n";') {
	my ($status, $db, $err) = lead_test($end);
	if ($end =~ /^exit/) {
		is($status, 0, "the test passes ($err)");
	} else {
		isnt($status, 0, 'the failed test still fails');
	}
	like($db, qr/^bitbm25_lead_\d+_\d+$/, "$end: it worked in a database of its own ($db)");
	is($lead->safe_psql('postgres', 'SELECT string_agg(datname, \' \' ORDER BY datname) FROM pg_database'), $databases, "$end: and dropped it at exit");
	my (undef, $sentinel) = $lead->psql('postgres', 'SELECT sentinel FROM docs');
	is($sentinel, 'keep', "$end: the postgres database's docs is untouched");
}

$lead->stop;
done_testing();
