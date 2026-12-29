# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# Memory goes back to the slab pool in two cases only: a reload that changes
# vts_measure_status_codes empties that map, and an entry that does not fit in
# the zone is given up halfway. Neither happens in the other tests. This one
# fills the zone and then does both over and over, with requests being counted
# all the while, and looks for what a mistake there would leave behind: a
# worker that crashed, a complaint of the slab allocator, memory that did not
# come back, or a counter that is off. It starts nginx itself, as 016 does.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
my $zones = 2500;
my $rounds = 8;
my @uris = qw(/ /404 /503 /302);

local $SIG{PIPE} = 'IGNORE';

my $dir = tempdir(CLEANUP => 1);
my $port = do {
    my $s = IO::Socket::INET->new(Listen => 1, LocalAddr => '127.0.0.1')
        or die "no free port: $!";
    $s->sockport;
};

my $servers = join '', map {
    "server { listen 127.0.0.1:$port; server_name s$_.test;"
    . " keepalive_requests 1000000;"
    . " location / { return 200 \"\$pid\"; }"
    . " location /404 { return 404; }"
    . " location /503 { return 503; }"
    . " location /302 { return 302 /; }"
    . " location /status { vts_status; } }\n"
} 1 .. $zones;

sub configure {
    my ($codes) = @_;
    open my $fh, '>', "$dir/nginx.conf" or die "nginx.conf: $!";
    print $fh <<"_EOC_";
daemon off;
worker_processes 2;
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
    server_names_hash_max_size 16384;
    vts_zone main 1m;
    vts_measure_status_codes $codes;
    $servers
}
_EOC_
    close $fh;
}

# One request on a connection that is kept, and opened again when a reload
# closed it. Returns the body, or undef when there is no answer.
my $conn;

sub request {
    my ($uri, $host) = @_;
    for (1 .. 3) {
        $conn //= IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 5)
            or return undef;
        my $res = '';
        print $conn "GET $uri HTTP/1.1\r\nHost: $host\r\n\r\n";
        while (1) {
            if ($res =~ /\A(.*?\r\n\r\n)/s) {
                my $head = length $1;
                my ($body) = $1 =~ /^Content-Length: (\d+)/mi;
                return substr $res, $head if length $res >= $head + ($body // 0);
            }
            vec(my $r = '', fileno($conn), 1) = 1;
            select($r, undef, undef, 5) or return undef;
            sysread($conn, $res, 65536, length $res) or last;
        }
        undef $conn;
    }
    return undef;
}

# The log without the lines about the zone being full, which are only
# counted.
my ($log, $rest, $full, $log_fh) = ('', '', 0);

sub error_log {
    $log_fh //= do { open my $fh, '<', "$dir/error.log" or return ''; $fh };
    seek $log_fh, 0, 1;
    while (my $line = <$log_fh>) {
        $line = $rest . $line;
        if ($line !~ /\n\z/) { $rest = $line; last }
        $rest = '';
        if ($line =~ /vts_zone "main" is full/) { $full++ }
        else { $log .= $line }
    }
    return $log;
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

# Every status on every server, always in the same order.
sub fill {
    for my $uri (@uris) {
        for my $i (1 .. $zones) {
            defined request($uri, "s$i.test") or return 0;
        }
    }
    return 1;
}

# How many status codes the zone had room for.
sub codes {
    my $page = request('/status', 's1.test') // return 0;
    return scalar(() = $page =~ /^nginx_vts_status_code_requests_total\{host="s/mg);
}

configure('all');
my $pid = fork // die "fork: $!";
if (!$pid) {
    open STDERR, '>', "$dir/stderr";
    exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
}
wait_for(sub { defined request('/404', 's2.test') }) or BAIL_OUT("$nginx did not start");

ok(fill(), 'every server answers');
error_log();
is($full, 1, 'the zone is full, and the log says so once');
my @codes = codes();

# Requests that go on during the reloads. They stay off s1, whose requests are
# counted below.
my $traffic = fork // die "fork: $!";
if (!$traffic) {
    my $stop = 0;
    local $SIG{TERM} = sub { $stop = 1 };
    undef $conn;
    for (my $i = 0; !$stop; $i += 7) {
        defined request($uris[$i % @uris], 's' . (2 + $i % ($zones - 1)) . '.test')
            or $stop || POSIX::_exit(1);
    }
    POSIX::_exit(0);
}

my $filled = 1;
for my $round (1 .. $rounds) {
    for my $codes ('200 404', 'all') {
        my @old = error_log() =~ /start worker process (\d+)/g;
        configure($codes);
        kill 'HUP', $pid;
        wait_for(sub {
            my $seen = error_log();
            !grep { $seen !~ /worker process $_ exited/ } @old;
        }) or diag("round $round: the old workers did not exit");
    }
    $filled &&= fill();
    push @codes, codes();
}

ok($filled, 'every server answers after each reload');
kill 'TERM', $traffic;
waitpid $traffic, 0;
is($?, 0, 'and so did they during the reloads');

# Not quite as many as at first, since the counters of the servers that did not
# fit then have taken some of the room.
cmp_ok($codes[1], '>', $codes[0] * 0.75, 'a reload gives the memory back')
    or diag("codes: @codes");
cmp_ok($codes[-1], '>', $codes[1] * 0.9, 'and so does each one after it')
    or diag("codes: @codes");

my $requests = 1 + $rounds;
like(request('/status', 's1.test') // '',
    qr/nginx_vts_server_requests_total\{host="s1\.test",code="5xx"\} $requests$/m,
    'the counters of a server are right');

my @workers = error_log() =~ /start worker process (\d+)/g;
kill 'TERM', $pid;
wait_for(sub { waitpid($pid, WNOHANG) != 0 }) or do {
    # Workers that spin do not see the signal, and outlive a killed master.
    kill 'KILL', $pid;
    waitpid $pid, 0;
    kill 'KILL', grep { error_log() !~ /worker process $_ exited/ } @workers;
};

unlike(error_log(), qr/exited on signal/, 'no worker crashed');
cmp_ok($full, '<=', 1 + 2 * $rounds, 'nor more than once after each reload');
unlike(error_log(), qr/failed: no memory/, 'and the slab allocator logs no failure');
unlike(error_log(), qr/\[alert\]/, 'the slab allocator has nothing to complain about');

done_testing();
