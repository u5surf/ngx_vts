# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# A peer that a re-resolve takes out of its group keeps its counters for a
# while, in case it comes back, and then loses them: an upstream whose addresses
# keep changing would fill the zone otherwise. A peer of the group keeps them no
# matter how long it is idle.
#
# This takes an hour, so clock_offset.c is preloaded into nginx to move its clock
# forward. The resolver is started again with another address to replace the peer.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
(my $here = __FILE__) =~ s{[^/]+$}{};
my $resolver = "${here}dns_server.pl";

local $SIG{PIPE} = 'IGNORE';

my $dir = tempdir(CLEANUP => 1);

sub free_port {
    my ($proto) = @_;
    my $s = IO::Socket::INET->new(
        Proto => $proto, LocalAddr => '127.0.0.1',
        $proto eq 'tcp' ? (Listen => 1) : (),
    ) or die "no free port: $!";
    return $s->sockport;
}
my ($port, $dns_port) = (free_port('tcp'), free_port('udp'));

# Nothing listens on the second address. That a request to it fails does not
# matter here, it is counted all the same.
my ($first, $second) = ('127.0.0.1', '127.0.0.2');

sub write_conf {
    my ($processes) = @_;
    open my $fh, '>', "$dir/nginx.conf" or die "nginx.conf: $!";
    print $fh <<"_EOC_";
daemon off;
$processes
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
    resolver 127.0.0.1:$dns_port valid=1s ipv6=off;
    resolver_timeout 1s;
    upstream group {
        zone peers 1m;
        server vts-test.example:$port resolve max_fails=0;
    }
    server {
        listen 127.0.0.1:$port;
        server_name a;
        location /ok { return 200 ok; }
        location /proxy { proxy_pass http://group/ok; proxy_connect_timeout 300ms; }
        location /status { vts_status; }
    }
}
_EOC_
    close $fh;
}

# The body of the response, or undef when none came within three seconds.
sub get {
    my ($uri) = @_;
    my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3)
        or return undef;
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
    my ($check, $seconds) = @_;
    my $end = time + ($seconds // 10);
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

# How many requests are counted against the address, undef without a record.
sub counted {
    my ($address) = @_;
    my ($sum, $found) = (0, 0);
    my $body = get('/status') // die "no /status";
    while ($body =~ /^nginx_vts_upstream_requests_total\{upstream="group",backend="\Q$address\E:$port",code="\dxx"\} (\d+)/mg) {
        $sum += $1;
        $found = 1;
    }
    return $found ? $sum : undef;
}

sub nodes {
    return (get('/status') // '')
        =~ /^nginx_vts_main_shm_usage_bytes\{shared="used_node"\} (\d+)/m ? $1 : -1;
}

my $dns_pid;

sub stop_resolver {
    if ($dns_pid) {
        local $?;
        kill 'TERM', $dns_pid;
        waitpid $dns_pid, 0;
        undef $dns_pid;
    }
}

# Answers with the address from now on.
sub start_resolver {
    my ($address) = @_;
    stop_resolver();
    $dns_pid = fork // die "fork: $!";
    if (!$dns_pid) {
        exec $^X, $resolver, $dns_port, 0, $address, $address
            or POSIX::_exit(127);
    }
}

# The same, and waits until the address is the only peer.
sub resolve_to {
    my ($address) = @_;
    start_resolver($address);
    return wait_for(sub {
        my @up = (get('/status') // '')
            =~ /^nginx_vts_upstream_server_up\{upstream="group",backend="([^"]+)"/mg;
        return "@up" eq "$address:$port";
    });
}

my $library = "$dir/clock_offset.so";
system($ENV{CC} || 'cc', '-shared', '-fPIC', '-o', $library, "${here}clock_offset.c") == 0
    or die "cannot build clock_offset.c";

my $clock = 0;
open my $clock_file, '+>', "$dir/clock" or die "clock: $!";

# Moves the clock of nginx, and waits until its timers have run. A worker that
# has nothing to do notices at its next timer: that of the resolver is due
# every second.
sub skip_minutes {
    $clock += 60 * shift;
    sysseek $clock_file, 0, 0;
    syswrite $clock_file, pack('q', $clock);
    sleep 2.5;
}
skip_minutes(0);

my $pid;

sub stop_nginx {
    if ($pid) {
        local $?;
        kill 'TERM', $pid;
        waitpid $pid, 0;
        undef $pid;
    }
}

sub start_nginx {
    write_conf(@_);
    $pid = fork // die "fork: $!";
    if (!$pid) {
        $ENV{CLOCK_OFFSET_FILE} = "$dir/clock";
        $ENV{$^O eq 'darwin' ? 'DYLD_INSERT_LIBRARIES' : 'LD_PRELOAD'} = $library;
        open STDERR, '>', "$dir/stderr";
        exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
    }
    wait_for(sub { defined get('/ok') }) or BAIL_OUT("$nginx did not start");
}

END {
    stop_resolver();
    stop_nginx();
}

start_nginx('worker_processes 2;');

# /status has nothing on the group before one of its peers is used.
start_resolver($first);
ok(wait_for(sub { (get('/proxy') // '') eq 'ok' }), 'the first address is used');
get('/proxy') for 1 .. 2;
is(counted($first), 3, 'its requests are counted');

skip_minutes(150);
is(counted($first), 3, 'a peer of the group keeps its counters while idle');

ok(resolve_to($second), 'the second address replaces it');
skip_minutes(50);
is(counted($first), 3, 'its counters are still there after 50 minutes');

# Twice 50 minutes, but not in a row.
ok(resolve_to($first), 'the first address comes back');
skip_minutes(2);
ok(resolve_to($second), 'the second address replaces it again');
skip_minutes(50);
is(counted($first), 3, 'the time starts again for a peer that came back');

get('/proxy');
is(counted($second), 1, 'a request to the second address is counted');
my $before = nodes();

# One worker does the work; the one that takes its place has to go on with it.
kill 'KILL', error_log() =~ /start worker process (\d+)/g;
ok(wait_for(sub { (() = error_log() =~ /start worker process \d+/g) == 4 }),
    'the workers are replaced');

skip_minutes(15);
is(counted($first), undef, 'the counters of a peer that stays away are removed');
is(nodes(), $before - 1, 'its memory is freed');
is(counted($second), 1, 'the peer of the group is kept');

kill 'HUP', $pid;
wait_for(sub { error_log() =~ /reconfiguring/ });
ok(resolve_to($first), 'the first address is the peer after a reload');
skip_minutes(65);
is(counted($second), undef, 'counters are removed after a reload as well');

# Without a master the only process does the work.
stop_nginx();
start_resolver($first);
start_nginx('master_process off;');
ok(wait_for(sub { (get('/proxy') // '') eq 'ok' }), 'a peer is used with master_process off');
ok(resolve_to($second), 'another one replaces it');
skip_minutes(50);
ok(counted($first), 'its counters are still there after 50 minutes');
skip_minutes(15);
is(counted($first), undef, 'its counters are removed later');

unlike(error_log(), qr/exited on signal (?!9\b)|\[(?:emerg|crit)\]/, 'no worker crashed');

done_testing();
