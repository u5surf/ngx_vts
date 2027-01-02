# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# The zone a request is counted in has to be the one its own configuration
# names. nginx unmaps a zone when a reload drops it, and when a reload that
# made it fails, so a pointer to the last zone that was initialized can
# outlive the memory it points at. A worker that used it stopped on every
# request.
#
# Test::Nginx expects every reload to succeed, and one of the cases here is a
# reload that must not, so this drives nginx by itself.

use strict;
use warnings;

use File::Temp qw(tempdir);
use IO::Socket::INET;
use POSIX qw(WNOHANG);
use Test::More;
use Time::HiRes qw(sleep time);

my $nginx = $ENV{TEST_NGINX_BINARY} || 'nginx';
my ($dir, $port, $pid, $old);

sub free_port {
    my $s = IO::Socket::INET->new(Listen => 1, LocalAddr => '127.0.0.1')
        or die "no free port: $!";
    return $s->sockport;
}

sub write_conf {
    my (%o) = @_;
    my $http = $o{http} // '';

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
    $http
    server {
        listen 127.0.0.1:$port;
        server_name a.test;
        location /gen    { return 200 "$o{gen}"; }
        location /pid    { return 200 "\$pid"; }
        location /status { vts_status; }
    }
}
_EOC_
    close $fh;
}

# The body of the response, or undef when there was none.
sub get {
    my ($uri) = @_;
    my $s = IO::Socket::INET->new(PeerAddr => "127.0.0.1:$port", Timeout => 3)
        or return undef;
    print $s "GET $uri HTTP/1.0\r\nHost: a.test\r\n\r\n";
    my $res = do { local $/; <$s> };
    return undef unless defined $res && $res =~ s/\A.*?\r\n\r\n//s;
    return $res;
}

sub wait_for {
    my ($what, $check) = @_;
    my $end = time + 10;
    while (time < $end) {
        return 1 if $check->();
        sleep 0.05;
    }
    diag("timed out waiting for $what");
    return 0;
}

sub error_log {
    open my $fh, '<', "$dir/error.log" or return '';
    local $/;
    return <$fh> // '';
}

sub start {
    $dir = tempdir(CLEANUP => 1);
    $port = free_port();
    write_conf(gen => 1, @_);
    $pid = fork // die "fork: $!";
    if (!$pid) {
        open STDERR, '>', "$dir/stderr";
        exec $nginx, '-p', $dir, '-c', "$dir/nginx.conf" or POSIX::_exit(127);
    }
    wait_for('the start', sub { (get('/gen') // '') eq '1' })
        or BAIL_OUT("$nginx did not start");
}

sub reload {
    $old = get('/pid');
    write_conf(gen => 2, @_);
    kill 'HUP', $pid;
}

# The old worker can still accept a connection after the new one has started,
# so wait until it is gone.
sub reloaded {
    return wait_for('the reload', sub {
        (get('/gen') // '') eq '2' && error_log() =~ /worker process $old exited/;
    });
}

sub stop {
    kill 'TERM', $pid;
    wait_for('the exit', sub { waitpid($pid, WNOHANG) != 0 })
        or do { kill 'KILL', $pid; waitpid $pid, 0; };
}

# A request is counted after its response is sent, so a worker that fails to
# count it has already answered. The log of the master is what shows it. The
# worker one of the blocks kills on purpose exits on signal 9.
sub no_crash {
    my ($name) = @_;
    sleep 0.3;
    unlike(error_log(), qr/exited on signal (?!9\b)/, $name);
}

my $size = qr/nginx_vts_main_shm_usage_bytes\{shared="max_size"\} (\d+)/;
my $hits = qr/nginx_vts_server_requests_total\{host="a\.test",code="2xx"\} (\d+)/;

subtest 'a reload that keeps the zone keeps its counters' => sub {
    start(http => 'vts_zone main 1m;');
    get('/pid') for 1 .. 5;
    reload(http => 'vts_zone main 1m;');
    ok(reloaded(), 'reloaded');
    my $status = get('/status') // '';
    like($status, $size, 'the zone is reported');
    cmp_ok($status =~ $hits ? $1 : 0, '>=', 5, 'the counters are kept');
    no_crash('no worker crashed');
    stop();
};

subtest 'a reload that resizes the zone' => sub {
    start(http => 'vts_zone main 1m;');
    reload(http => 'vts_zone main 2m;');
    ok(reloaded(), 'reloaded');
    my $status = get('/status') // '';
    is($status =~ $size ? $1 : '', 2097152, 'the new zone is reported');
    no_crash('no worker crashed');
    stop();
};

subtest 'a reload that drops the zone' => sub {
    start(http => 'vts_zone main 1m;');
    reload();
    ok(reloaded(), 'reloaded');
    ok(defined get('/pid'), 'a request is served');
    my $status = get('/status') // '';
    like($status, $hits, 'requests are counted in the process');
    unlike($status, $size, 'no zone is reported');
    no_crash('no worker crashed');
    stop();
};

subtest 'a worker started after a reload that failed' => sub {
    start(http => 'vts_zone main 1m;');
    get('/pid') for 1 .. 5;

    # The zone is made before the sockets are opened, and 192.0.2.1 is
    # reserved for documentation, so this fails with the new zone in place.
    reload(http => 'vts_zone main 2m; server { listen 192.0.2.1:80; }');
    ok(wait_for('the failure', sub { error_log() =~ /bind\(\) to 192\.0\.2\.1:80 failed/ }),
        'the reload failed');

    my $worker = get('/pid');
    kill 'KILL', $worker;
    ok(wait_for('a new worker', sub { my $p = get('/pid'); defined $p && $p ne $worker }),
        'the worker was replaced');

    my $status = get('/status') // '';
    is($status =~ $size ? $1 : '', 1048576, 'the zone in use is reported');
    cmp_ok($status =~ $hits ? $1 : 0, '>=', 5, 'the counters are kept');
    no_crash('no worker crashed');
    stop();
};

my $code = qr/nginx_vts_status_code_requests_total\{host="a\.test",code="404"\} (\d+)/;

# The codes are classified by the configuration, so changing it empties their
# counters. nginx goes on with the old configuration when a reload fails, and
# the counters have to go on with it.
subtest 'a reload that changes the measured codes, but fails' => sub {
    start(http => 'vts_zone main 1m; vts_measure_status_codes 200 404;');
    get('/none') for 1 .. 3;

    reload(http => 'vts_zone main 1m; vts_measure_status_codes 200 404 503;'
        . ' server { listen 192.0.2.1:80; }');
    ok(wait_for('the failure', sub { error_log() =~ /bind\(\) to 192\.0\.2\.1:80 failed/ }),
        'the reload failed');

    my $status = get('/status') // '';
    is($status =~ $code ? $1 : '', 3, 'the counters are kept');

    reload(http => 'vts_zone main 1m; vts_measure_status_codes 200 404 503;');
    ok(reloaded(), 'the next reload succeeds');
    $status = get('/status') // '';
    is($status =~ $code ? $1 : '', 0, 'and empties them');
    like($status, qr/host="a\.test",code="503"\} 0/, 'the new code is measured');

    get('/none') for 1 .. 2;
    kill 'KILL', my $worker = get('/pid');
    ok(wait_for('a new worker', sub { my $p = get('/pid'); defined $p && $p ne $worker }),
        'a worker is replaced');
    $status = get('/status') // '';
    is($status =~ $code ? $1 : '', 2, 'which keeps them');
    no_crash('no worker crashed');
    stop();
};

done_testing();
