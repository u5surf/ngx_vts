# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# A server that a reload takes out of the configuration keeps its counters for a
# while, and then loses them: where names come and go, they would fill the zone
# otherwise. Its requests stay in the sum of all servers, as a counter that goes
# down looks like a restart to Prometheus. A server of the configuration keeps
# its counters no matter how long it is idle.
#
# This takes an hour, so clock_offset.c is preloaded into nginx to move its clock
# forward.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
(my $here = __FILE__) =~ s{[^/]+$}{};

local $SIG{PIPE} = 'IGNORE';

my $dir = tempdir(CLEANUP => 1);

my $port = do {
    my $s = IO::Socket::INET->new(Listen => 1, LocalAddr => '127.0.0.1')
        or die "no free port: $!";
    $s->sockport;
};

# The first server answers for the names that no other has. Its own name tells
# which configuration nginx runs on.
sub write_conf {
    my ($generation, @names) = @_;
    my $servers = join '', map {
        "server { listen 127.0.0.1:$port; server_name $_; location / { return 200 ok; } }\n"
    } @names;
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
    vts_measure_status_codes all;
    server {
        listen 127.0.0.1:$port default_server;
        server_name default;
        location /generation { return 200 $generation; }
        location /status { vts_status; }
    }
    $servers
}
_EOC_
    close $fh or die "nginx.conf: $!";
}

# The body of the response, or undef when none came within three seconds.
sub get {
    my ($uri, $host) = @_;
    $host //= 'default';
    my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3)
        or return undef;
    print $s "GET $uri HTTP/1.0\r\nHost: $host\r\n\r\n";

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

sub error_log {
    open my $log, '<', "$dir/error.log" or return '';
    local $/;
    return <$log> // '';
}

# How many requests of the host were answered with 200: by class, by code, and
# in the histogram. All of them are in one string, "3 3 3", or "- - -" without a
# record.
sub counted {
    my ($host) = @_;
    my $body = get('/status') // die "no /status";
    return join ' ', map { $body =~ /^nginx_vts_$_ (\d+)$/m ? $1 : '-' } (
        qr/server_requests_total\{host="\Q$host\E",code="2xx"\}/,
        qr/status_code_requests_total\{host="\Q$host\E",code="200"\}/,
        qr/server_request_duration_seconds_count\{host="\Q$host\E"\}/,
    );
}

sub rows_of_sum {
    return scalar(() = get('/status') =~ /^nginx_vts_server_requests_total\{host="\*",code="2xx"\}/mg);
}

sub nodes {
    return get('/status') =~ /^nginx_vts_main_shm_usage_bytes\{shared="used_node"\} (\d+)/m ? $1 : -1;
}

my $library = "$dir/clock_offset.so";
system($ENV{CC} || 'cc', '-shared', '-fPIC', '-o', $library, "${here}clock_offset.c") == 0
    or die "cannot build clock_offset.c";

my $clock = 0;
open my $clock_file, '+>', "$dir/clock" or die "clock: $!";

# Moves the clock of nginx. The worker notices at the next request, and runs the
# timers that are due after it.
sub skip_minutes {
    $clock += 60 * shift;
    sysseek $clock_file, 0, 0;
    defined syswrite($clock_file, pack('q', $clock)) or die "clock: $!";
    if ($clock) {
        defined get('/generation') or die "no answer after the clock was moved";
        sleep 0.2;
    }
}
skip_minutes(0);

my $pid;

END {
    if ($pid) {
        local $?;
        kill 'TERM', $pid;
        waitpid $pid, 0;
    }
}

my $generation = 1;

sub serves_generation {
    return wait_for(sub { (get('/generation') // '') eq $generation });
}

# The worker before the reload goes on for a moment after the new one has started,
# and to it a removed server is still there. So this waits until it has stopped.
sub reload_with {
    my $stopped = () = error_log() =~ /gracefully shutting down/g;
    $generation++;
    write_conf($generation, @_);
    kill 'HUP', $pid;
    return wait_for(sub { (() = error_log() =~ /gracefully shutting down/g) > $stopped })
        && serves_generation();
}

write_conf($generation, 'stays', 'goes');
$pid = fork // die "fork: $!";
if (!$pid) {
    $ENV{CLOCK_OFFSET_FILE} = "$dir/clock";
    $ENV{$^O eq 'darwin' ? 'DYLD_INSERT_LIBRARIES' : 'LD_PRELOAD'} = $library;
    open STDERR, '>', "$dir/stderr";
    exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
}
serves_generation() or BAIL_OUT("$nginx did not start");

# The requests for /generation are counted against "default", and so in the sum.
sub sum_without_default {
    my ($sum, $default) = map { (split ' ', counted($_))[0] } '*', 'default';
    return $sum - $default;
}

get('/', 'stays') for 1 .. 2;
get('/', 'goes') for 1 .. 3;
is(counted('goes'), '3 3 3', 'the requests of a server are counted');
is(sum_without_default(), 5, 'and are in the sum');

skip_minutes(150);
is(counted('goes'), '3 3 3', 'a server of the configuration keeps its counters while idle');

ok(reload_with('stays'), 'a reload removes the server');
skip_minutes(50);
is(counted('goes'), '3 3 3', 'its counters are still there after 50 minutes');

ok(reload_with('stays', 'goes'), 'the server comes back');
skip_minutes(2);
ok(reload_with('stays'), 'and is removed again');
skip_minutes(50);
is(counted('goes'), '3 3 3', 'the time starts again for a server that came back');

my $before = nodes();
skip_minutes(15);
is(counted('goes'), '- - -', 'the counters of a server that stays away are removed');
is(counted('stays'), '2 2 2', 'the other server is kept');
is(sum_without_default(), 5, 'the sum does not go down');
is(rows_of_sum(), 1, 'the sum is printed once');

# The server had one entry for itself and one for its code. What is left of both
# is kept for the sum, so that only the next server frees memory.
is(nodes(), $before, 'what it counted is kept for the sum');

ok(reload_with('stays', 'goes', 'goes-too'), 'the server is there once more');
get('/', 'goes');
get('/', 'goes-too') for 1 .. 4;
is(counted('goes'), '1 1 1', 'it starts from zero');
is(sum_without_default(), 10, 'the sum goes on');

$before = nodes();
ok(reload_with('stays'), 'two servers are removed');
skip_minutes(65);
is(counted('goes') . ' ' . counted('goes-too'), '- - - - - -', 'the counters of both are removed');
is(sum_without_default(), 10, 'the sum still does not go down');
is(nodes(), $before - 4, 'the memory is freed');

unlike(error_log(), qr/exited on signal|\[(?:emerg|crit)\]/, 'no worker crashed');

done_testing();
