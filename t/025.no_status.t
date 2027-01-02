# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# A request can end without a status: here a client starts one over HTTP/2 and
# leaves before its headers are complete. nginx logs it as 000. It was counted
# as a 200, so that anyone could raise the number of successful requests.
#
# Test::Nginx does not speak HTTP/2, so this starts nginx itself, as 016 does.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';

plan skip_all => "$nginx has no HTTP/2"
    unless `$nginx -V 2>&1` =~ /--with-http_v2_module/;

my $dir = tempdir(CLEANUP => 1);
my $port = do {
    my $s = IO::Socket::INET->new(Listen => 1, LocalAddr => '127.0.0.1')
        or die "no free port: $!";
    $s->sockport;
};

open my $fh, '>', "$dir/nginx.conf" or die "nginx.conf: $!";
print $fh <<"_EOC_";
daemon off;
worker_processes 1;
pid $dir/nginx.pid;
error_log $dir/error.log notice;
events { worker_connections 64; }
http {
    log_format status \$status;
    access_log $dir/access.log status;
    client_body_temp_path $dir/body;
    proxy_temp_path $dir/proxy;
    fastcgi_temp_path $dir/fastcgi;
    uwsgi_temp_path $dir/uwsgi;
    scgi_temp_path $dir/scgi;
    vts_zone main 1m;
    vts_measure_status_codes all;
    server {
        listen 127.0.0.1:$port;
        http2 on;
        server_name a.test;
        location /ok     { return 200 "ok"; }
        location /status { vts_status; }
    }
}
_EOC_
close $fh;

sub connection {
    return IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3);
}

sub get {
    my ($uri) = @_;
    my $s = connection() or return '';
    print $s "GET $uri HTTP/1.0\r\nHost: a.test\r\n\r\n";
    return do { local $/; <$s> } // '';
}

sub access_log {
    open my $fh, '<', "$dir/access.log" or return '';
    local $/;
    return <$fh> // '';
}

sub wait_for {
    my ($check) = @_;
    my $end = time + 10;
    while (time < $end) {
        return 1 if $check->();
        sleep 0.05;
    }
    return 0;
}

my $pid = fork // die "fork: $!";
if (!$pid) {
    open STDERR, '>', "$dir/stderr";
    exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
}
wait_for(sub { connection() }) or BAIL_OUT("$nginx did not start");

like(get('/ok'), qr/ok\z/, 'a request is served');

# The preface, empty SETTINGS, and HEADERS without END_HEADERS that hold
# ":method: GET" and ":scheme: http" only.
my $s = connection();
print $s "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
    pack('CnCCN', 0, 0, 4, 0, 0),
    pack('CnCCN', 0, 2, 1, 0, 1), "\x82\x86";
$s->flush;
sleep 0.2;
close $s;

ok(wait_for(sub { access_log() =~ /^000$/m }), 'nginx logs a request without a status');

my $status = get('/status');
my $of = sub { $status =~ /^nginx_vts_$_[0] (\d+)$/m ? $1 : 'none' };

is($of->('server_requests_total\{host="a\.test",code="2xx"\}'), 1, 'it is not a success');
is($of->('status_code_requests_total\{host="a\.test",code="200"\}'), 1, 'nor a 200');
is($of->('status_code_requests_total\{host="a\.test",code="other"\}'), 1, 'but an other');
is($of->('server_request_duration_seconds_count\{host="a\.test"\}'), 2, 'and a request');

kill 'TERM', $pid;
wait_for(sub { waitpid($pid, WNOHANG) != 0 })
    or do { kill 'KILL', $pid; waitpid $pid, 0; };

done_testing();
