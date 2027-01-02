# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# The time of a request is the difference of two times of day, so it is negative
# if the clock is set back meanwhile. nginx makes $request_time 0 then, and the
# time that is counted has to be the same.
#
# clock_offset.c is preloaded into nginx to set its clock back.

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

my $port = do {
    my $s = IO::Socket::INET->new(
        Proto => 'tcp', LocalAddr => '127.0.0.1', Listen => 1,
    ) or die "no free port: $!";
    $s->sockport;
};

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
    upstream steady { server 127.0.0.1:$port; }
    upstream setback { server 127.0.0.1:$port; }
    server {
        listen 127.0.0.1:$port default_server;
        server_name origin;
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

# The request takes as long as $meanwhile, which runs when nginx has half of it.
sub get {
    my ($host, $uri, $meanwhile) = @_;
    my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3)
        or return undef;
    $s->autoflush(1);
    print $s "GET $uri HTTP/1.0\r\n";
    $meanwhile->() if $meanwhile;
    print $s "Host: $host\r\n\r\n";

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

sub set_time_of_day {
    my ($offset) = @_;
    sysseek $clock_file, 0, 0;
    syswrite $clock_file, pack('q2', 0, $offset);
}
set_time_of_day(0);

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

wait_for(sub { defined get('origin', '/') }) or BAIL_OUT("$nginx did not start");

# The start and the end of a request are in the same second of the real clock, so
# that the milliseconds go forward while the seconds go back.
sub wait_for_new_second {
    my $now = time;
    sleep(1.1 - ($now - int $now));
}

wait_for_new_second();
is(get('steady.test', '/', sub { sleep 0.3 }), 'ok', 'a request that takes 0.3 seconds');
wait_for_new_second();
is(get('setback.test', '/', sub { sleep 0.3; set_time_of_day(-2) }), 'ok',
    'and one during which the clock is set back by 2 seconds');

ok(wait_for(sub { (() = content('access.log') =~ /\n/g) == 2 }), 'both are logged');
my %logged = content('access.log') =~ /^(\S+)\.test (\S+)$/mg;
cmp_ok($logged{steady}, '>=', 0.3, 'nginx logs the time of the first');
cmp_ok($logged{setback}, '==', 0, 'and none for the second');

my $status = get('origin', '/status') // '';
for my $name ('steady', 'setback') {
    for my $family (qq(server_request_duration_seconds_sum{host="$name.test"}),
        qq(upstream_request_duration_seconds_sum{upstream="$name",backend="127.0.0.1:$port"})) {
        my ($counted) = $status =~ /^nginx_vts_\Q$family\E (\S+)$/m;
        cmp_ok($counted // -1, '==', $logged{$name}, "$family is what nginx logs");
    }
}

unlike(content('error.log'), qr/exited on signal|\[(?:emerg|alert|crit)\]/, 'no worker crashed');

done_testing();
