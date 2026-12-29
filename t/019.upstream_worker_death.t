# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# /status reads the peers of an upstream group. With a `zone` they are in shared
# memory, under a rwlock that nginx takes to choose a peer. nginx does not
# release that lock when a worker dies with it, so a death in the middle of a
# scrape would stop every worker that proxies to the group. The mutex of the
# zone's slab pool is released, with "was locked by" in the log.
#
# As in 017, this keeps the worker busy with scrapes and kills it until the log
# says that the mutex was held. The group has many peers, so that reading them
# takes a good part of the time.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
my $peers = 2000;
my $rounds = 600;
my $locked = qr/shared memory zone "peers" was locked by/;

local $SIG{PIPE} = 'IGNORE';

my $dir = tempdir(CLEANUP => 1);
my $port = do {
    my $s = IO::Socket::INET->new(Listen => 1, LocalAddr => '127.0.0.1')
        or die "no free port: $!";
    $s->sockport;
};

# None but the first is ever used.
my $down = join '', map {
    "server 127.1." . ($_ >> 8) . '.' . ($_ & 255) . ":$port down;\n"
} 1 .. $peers;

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
    vts_zone main 1m;
    upstream group {
        zone peers 4m;
        server 127.0.0.1:$port max_fails=0;
        $down
    }
    server {
        listen 127.0.0.1:$port;
        location /pid { return 200 "\$pid"; }
        location /proxy { proxy_pass http://group/pid; }
        location /status { vts_status; }
    }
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
    print $s "GET $uri HTTP/1.0\r\nHost: a\r\n\r\n";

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

sub serves {
    return defined get('/proxy');
}

my $pid = fork // die "fork: $!";
if (!$pid) {
    open STDERR, '>', "$dir/stderr";
    exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
}
wait_for(sub { defined get('/pid') }) or BAIL_OUT("$nginx did not start");

my $all = sub {
    my $n = () = (get('/status') // '')
        =~ /^nginx_vts_upstream_server_up\{upstream="group",/mg;
    return $n;
};
ok(serves(), 'the group serves');
is($all->(), $peers + 1, 'every peer is reported');

my ($serving, $round) = (1, 0);
while ($serving && $round++ < $rounds && error_log() !~ $locked) {
    my $worker = get('/pid') // last;

    my $s = connection() or last;
    # HEAD builds the whole page and sends none of it, so that the worker does
    # not end up waiting for this side to read.
    print $s "HEAD /status HTTP/1.1\r\nHost: a\r\n\r\n" x 100;
    sysread($s, my $buf, 1);
    sleep rand 0.01;
    kill 'KILL', $worker;
    wait_for(sub { error_log() =~ /worker process $worker exited/ });

    $serving = serves();
}

ok($serving, 'requests are proxied after a worker was killed')
    or diag("stopped serving after $round kills");
ok(error_log() =~ $locked, 'a worker died with the lock held')
    or diag("no such death in $round kills");
is($all->(), $peers + 1, 'every peer is still reported');

kill 'HUP', $pid;
wait_for(sub { error_log() =~ /reconfiguring/ });
sleep 0.5;
ok(serves(), 'requests are proxied after a reload');

my @workers = error_log() =~ /start worker process (\d+)/g;
kill 'TERM', $pid;
wait_for(sub { waitpid($pid, WNOHANG) != 0 }) or do {
    # Workers that spin do not see the signal, and outlive a killed master.
    kill 'KILL', $pid;
    waitpid $pid, 0;
    kill 'KILL', grep { !(error_log() =~ /worker process $_ exited/) } @workers;
};

done_testing();
