# The Lead server t/030 to t/033 compare with: the one LEAD_PORT names, reached on 127.0.0.1 as
# user postgres with password LEAD_PASSWORD (default "fixtures").
package LeadServer;

use strict;
use warnings FATAL => 'all';
use IPC::Run;

sub new {
	my ($class) = @_;
	return bless { port => $ENV{LEAD_PORT}, password => $ENV{LEAD_PASSWORD} // 'fixtures', db => 'postgres' }, $class;
}

# Runs `$sql` on the server with ON_ERROR_STOP and the psql variables `%vars` set; returns (stdout,
# stderr).
sub run {
	my ($self, $sql, %vars) = @_;
	local $ENV{PGPASSWORD} = $self->{password};
	my ($out, $err) = ('', '');
	IPC::Run::run(['psql', '-XAtq', '-h', '127.0.0.1', '-p', $self->{port}, '-U', 'postgres', '-d', $self->{db}, '-v', 'ON_ERROR_STOP=1',
		(map { ('-v', "$_=$vars{$_}") } sort keys %vars), '-f', '-'], '<', \$sql, '>', \$out, '2>', \$err);
	chomp $out;
	return ($out, $err);
}

1;
