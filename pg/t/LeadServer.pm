# The Lead server t/030 to t/033 compare with: the one LEAD_PORT names, reached on 127.0.0.1 as
# user postgres with password LEAD_PASSWORD (default "fixtures"), whatever PG variables the
# environment holds. Each test works in a database it creates for the run,
# bitbm25_lead_<pid>_<epoch>, and drops it when the test exits, passed or failed, so it never
# creates, alters or drops anything in a database it didn't create. Sessions
# run at client_min_messages = warning: stderr carries warnings and errors only, which the tests
# read as Lead's errors (in the new database every DROP TABLE IF EXISTS raises a NOTICE).
package LeadServer;

use strict;
use warnings FATAL => 'all';
use IPC::Run;

# the databases this process created, dropped at its exit
my @created;

# Creates the run's database; dies if it can't, leaving any database of that name alone.
sub new {
	my ($class) = @_;
	my $self = bless { port => $ENV{LEAD_PORT}, password => $ENV{LEAD_PASSWORD} // 'fixtures', db => "bitbm25_lead_$$\_" . time }, $class;
	my (undef, $err, $ok) = $self->psql('postgres', "CREATE DATABASE $self->{db}");
	die "could not create database $self->{db} on the Lead server at port $self->{port}: $err" unless $ok;
	push @created, $self;
	return $self;
}

# Runs `$sql` in the run's database with ON_ERROR_STOP and the psql variables `%vars` set; returns
# (stdout, stderr).
sub run {
	my ($self, $sql, %vars) = @_;
	my ($out, $err) = $self->psql($self->{db}, $sql, %vars);
	return ($out, $err);
}

# Runs `$sql` in database `$db`; returns (stdout, stderr, whether psql succeeded). libpq reads every
# PG<letter> variable, and a PGHOSTADDR or a PGSERVICE's hostaddr beats -h, so psql sees none but
# the two set here.
sub psql {
	my ($self, $db, $sql, %vars) = @_;
	delete local @ENV{grep { /^PG[A-Z]/ } keys %ENV};
	local $ENV{PGPASSWORD} = $self->{password};
	local $ENV{PGOPTIONS} = '-c client_min_messages=warning';
	my ($out, $err) = ('', '');
	my $ok = IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $self->{port}, '-U', 'postgres', '-d', $db, '-v', 'ON_ERROR_STOP=1',
		(map { ('-v', "$_=$vars{$_}") } sort keys %vars), '-f', '-'], '<', \$sql, '>', \$out, '2>', \$err);
	chomp $out;
	return ($out, $err, $ok);
}

# Perl runs END after a normal exit, die, BAIL_OUT and skip_all alike (not after a signal). The
# drop's psql must not change the test's exit status.
END {
	local $?;
	for my $s (@created) {
		my (undef, $err, $ok) = $s->psql('postgres', "DROP DATABASE IF EXISTS $s->{db}");
		warn "could not drop database $s->{db} on the Lead server: $err" unless $ok;
	}
}

1;
