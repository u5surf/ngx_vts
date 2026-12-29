# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# A worker can die while it holds the lock of the zone: the kernel is out of
# memory, or another module crashes in it. nginx releases the mutex of a slab
# pool when that happens, and logs "was locked by". A lock it does not know of
# stays taken for good, and every worker then spins on it, also after a reload.
#
# There is no way to ask for a death at that moment, so this keeps the worker
# busy with scrapes of a zone with many entries, which hold the lock for a
# good part of the time, and kills it until the log says that the lock was
# held. It starts nginx itself, as 016 does.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
my $zones = 1000;
my $rounds = 600;
my $locked = qr/shared memory zone "main" was locked by/;

local $SIG{PIPE} = 'IGNORE';

my $dir = tempdir(CLEANUP => 1);
my $port = do {
    my $s = IO::Socket::INET->new(Listen => 1, LocalAddr => '127.0.0.1')
        or die "no free port: $!";
    $s->sockport;
};

my $servers = join '', map {
    "server { listen 127.0.0.1:$port; server_name s$_.test;"
    . " keepalive_requests 100000;"
    . " location /pid { return 200 \"\$pid\"; }"
    . " location /status { vts_status; } }\n"
} 1 .. $zones;

open my $fh, '>', "$dir/nginx.conf" or die "nginx.conf: $!";
print $fh <<"_EOC_";
daemon off;
worker_processes 1;
pid $dir/nginx.pid;
error_log $dir/error.log notice;
events { worker_connections 64; }
http {
    access_log off;
    client_body_temp_path $dir/body;
    proxy_temp_path $dir/proxy;
    fastcgi_temp_path $dir/fastcgi;
    uwsgi_temp_path $dir/uwsgi;
    scgi_temp_path $dir/scgi;
    server_names_hash_max_size 8192;
    vts_zone main 4m;
    $servers
}
_EOC_
close $fh;

sub connection {
    return IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3);
}

# The body of the response, or undef when none came within three seconds.
sub get {
    my ($uri) = @_;
    my $s = connection() or return undef;
    print $s "GET $uri HTTP/1.0\r\nHost: s1.test\r\n\r\n";

    my ($res, $end) = ('', time + 3);
    while ((my $left = $end - time) > 0) {
        vec(my $r = '', fileno($s), 1) = 1;
        last unless select($r, undef, undef, $left);
        last unless sysread($s, $res, 65536, length $res);
    }
    return $res =~ s/\A.*?\r\n\r\n//s ? $res : undef;
}

sub wait_for {
    my ($check) = @_;
    my $end = time + 10;
    while (time < $end) {
        return 1 if $check->();
        sleep 0.02;
    }
    return 0;
}

sub error_log {
    open my $log, '<', "$dir/error.log" or return '';
    local $/;
    return <$log> // '';
}

# A request is counted after its response is sent, so the first one is
# answered even if the worker never gets the lock. The second is not.
sub serves {
    return defined get('/pid') && defined get('/pid');
}

my $pid = fork // die "fork: $!";
if (!$pid) {
    open STDERR, '>', "$dir/stderr";
    exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
}
wait_for(sub { defined get('/pid') }) or BAIL_OUT("$nginx did not start");

# One entry for each server.
{
    my $s = connection() or BAIL_OUT("connect: $!");
    for my $i (1 .. $zones) {
        print $s "GET /pid HTTP/1.1\r\nHost: s$i.test\r\n\r\n";
        sysread($s, my $buf, 65536) or BAIL_OUT("no response from s$i.test");
    }
}

my $hits = qr/nginx_vts_server_requests_total\{host="s$zones\.test",code="2xx"\} 1$/m;
like(get('/status') // '', $hits, 'the zone holds an entry for each server');

my ($serving, $round) = (1, 0);
while ($serving && $round++ < $rounds && error_log() !~ $locked) {
    my $worker = get('/pid') // last;

    my $s = connection() or last;
    # HEAD builds the whole page and sends none of it, so that the worker does
    # not end up waiting for this side to read.
    print $s "HEAD /status HTTP/1.1\r\nHost: s1.test\r\n\r\n" x 100;
    sysread($s, my $buf, 1);
    sleep rand 0.01;
    kill 'KILL', $worker;
    wait_for(sub { error_log() =~ /worker process $worker exited/ });

    $serving = serves();
}

ok($serving, 'requests are served after a worker was killed')
    or diag("stopped serving after $round kills");
ok(error_log() =~ $locked, 'a worker died with the lock held')
    or diag("no such death in $round kills");
like(get('/status') // '', $hits, 'the counters are kept');

kill 'HUP', $pid;
wait_for(sub { error_log() =~ /reconfiguring/ });
sleep 0.5;
ok(serves(), 'requests are served after a reload');

my @workers = error_log() =~ /start worker process (\d+)/g;
kill 'TERM', $pid;
wait_for(sub { waitpid($pid, WNOHANG) != 0 }) or do {
    # Workers that spin do not see the signal, and outlive a killed master.
    kill 'KILL', $pid;
    waitpid $pid, 0;
    kill 'KILL', grep { !(error_log() =~ /worker process $_ exited/) } @workers;
};

done_testing();
