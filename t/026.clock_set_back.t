# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# The time of a request is the difference of two times of day, so it is negative
# if the clock is set back meanwhile. nginx makes $request_time 0 then, and the
# time that is counted has to be the same.
#
# clock_offset.c is preloaded into nginx to set its clock, which then stands still
# until it is set again. So the times do not depend on how fast the test runs.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX ();
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
(my $here = __FILE__) =~ s{[^/]+$}{};

local $SIG{PIPE} = 'IGNORE';

my $dir = tempdir(CLEANUP => 1);

sub listen_on {
    return IO::Socket::INET->new(
        Proto => 'tcp', LocalAddr => "127.0.0.1:$_[0]", Listen => 5, Timeout => 5,
    ) // die "cannot listen: $!";
}
my $origin = listen_on(0);
my $origin_port = $origin->sockport;
my $port = listen_on(0)->sockport;

open my $conf, '>', "$dir/nginx.conf" or die "nginx.conf: $!";
print $conf <<"_EOC_";
daemon off;
worker_processes 1;
pid $dir/nginx.pid;
error_log $dir/error.log notice;
events { worker_connections 64; }
http {
    log_format time '\$host \$request_time';
    access_log off;
    client_body_temp_path $dir/body;
    proxy_temp_path $dir/proxy;
    fastcgi_temp_path $dir/fastcgi;
    uwsgi_temp_path $dir/uwsgi;
    scgi_temp_path $dir/scgi;
    vts_zone main 1m;
    upstream steady { server 127.0.0.1:$origin_port; }
    upstream setback { server 127.0.0.1:$origin_port; }
    server {
        listen 127.0.0.1:$port default_server;
        server_name status.test;
        location / { return 200 ok; }
        location /status { vts_status; }
    }
    server {
        listen 127.0.0.1:$port;
        server_name steady.test;
        access_log $dir/access.log time;
        location / { proxy_pass http://steady; }
    }
    server {
        listen 127.0.0.1:$port;
        server_name setback.test;
        access_log $dir/access.log time;
        location / { proxy_pass http://setback; }
    }
}
_EOC_
close $conf;

# What comes within three seconds, up to $last or to the end.
sub receive {
    my ($s, $last) = @_;
    my ($data, $end) = ('', time + 3);
    while ((my $left = $end - time) > 0) {
        vec(my $r = '', fileno($s), 1) = 1;
        last unless select($r, undef, undef, $left);
        last unless sysread($s, $data, 65536, length $data);
        last if defined $last && $data =~ $last;
    }
    return $data;
}

# For a request that is passed on, $respond gets the connection to the origin.
sub get {
    my ($host, $uri, $respond) = @_;
    my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3)
        or return undef;
    print $s "GET $uri HTTP/1.0\r\nHost: $host\r\n\r\n";
    $respond->($origin->accept // return undef) if $respond;

    my $res = receive($s);
    return $res =~ s/\A.*?\r\n\r\n//s ? $res : undef;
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

sub content {
    open my $fh, '<', "$dir/$_[0]" or return '';
    local $/;
    return <$fh> // '';
}

my $library = "$dir/clock_offset.so";
system($ENV{CC} || 'cc', '-shared', '-fPIC', '-o', $library, "${here}clock_offset.c") == 0
    or die "cannot build clock_offset.c";

open my $clock_file, '+>', "$dir/clock" or die "clock: $!";

sub set_clock {
    my ($ms) = @_;
    my $record = pack 'q2', 0, $ms;
    sysseek $clock_file, 0, 0 or die "clock: $!";
    (syswrite($clock_file, $record) // -1) == length $record
        or die "clock: not written: $!";
}
my $second = 1000 * int time;
set_clock($second);

my $pid = fork // die "fork: $!";
if (!$pid) {
    $ENV{CLOCK_OFFSET_FILE} = "$dir/clock";
    $ENV{$^O eq 'darwin' ? 'DYLD_INSERT_LIBRARIES' : 'LD_PRELOAD'} = $library;
    open STDERR, '>', "$dir/stderr";
    exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
}

END {
    if ($pid) {
        local $?;
        kill 'TERM', $pid;
        waitpid $pid, 0;
    }
}

wait_for(sub { defined get('status.test', '/') }) or BAIL_OUT("$nginx did not start");

# Sends a request that starts at one time and ends at another. nginx has started
# it once it is at the origin.
sub request {
    my ($host, $start, $end) = @_;
    set_clock($start);
    return get($host, '/', sub {
        my ($s) = @_;
        # Without an answer nginx makes this a 502, which fails the test.
        my $headers_end = qr/\r\n\r\n/;
        return unless receive($s, $headers_end) =~ $headers_end;
        set_clock($end);
        print $s "HTTP/1.0 200 OK\r\n\r\nok";
        close $s;
    });
}

is(request('steady.test', $second + 100, $second + 400), 'ok',
    'a request that takes 0.3 seconds');
# The seconds go back while the milliseconds go forward.
is(request('setback.test', $second + 100, $second - 2000 + 400), 'ok',
    'and one during which the clock is set back');

ok(wait_for(sub { (() = content('access.log') =~ /\n/g) == 2 }), 'both are logged');
my %logged = content('access.log') =~ /^(\S+)\.test (\S+)$/mg;
is($logged{steady}, '0.300', 'nginx logs the time of the first');
is($logged{setback}, '0.000', 'and none for the second');

my $status = get('status.test', '/status') // '';
for my $name ('steady', 'setback') {
    for my $family (qq(server_request_duration_seconds_sum{host="$name.test"}),
        qq(upstream_request_duration_seconds_sum{upstream="$name",backend="127.0.0.1:$origin_port"})) {
        my ($counted) = $status =~ /^nginx_vts_\Q$family\E (\S+)$/m;
        is($counted, $logged{$name}, "$family is what nginx logs");
    }
}

unlike(content('error.log'), qr/exited on signal|\[(?:emerg|alert|crit)\]/, 'no worker crashed');

done_testing();
