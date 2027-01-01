# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# vts_upstream_stats is accepted for old configurations only. Setting it to
# off must not pass in silence, since the peers are counted all the same.

use Test::Nginx::Socket;

repeat_each(1);
plan tests => 10;
no_shuffle();
run_tests();

__DATA__

=== TEST 1: off is warned about
--- http_config
    vts_zone main 1m;
--- config
    vts_upstream_stats off;
    location /status { vts_status; }
--- request
GET /status
--- error_code: 200
--- error_log eval
qr/\[warn\].*"vts_upstream_stats off" has no effect/



=== TEST 2: peers are counted even with off
--- http_config
    vts_zone main 1m;
    upstream backend { server 127.0.0.1:1985; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
    }
--- config
    vts_upstream_stats off;
    location /proxy  { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /proxy', 'GET /status']
--- error_code eval
[200, 200]
--- response_body_like eval
[
    qr/ok/,
    qr/nginx_vts_upstream_requests_total\{upstream="backend",backend="127.0.0.1:1985",code="2xx"\} 1\n/,
]



=== TEST 3: on is silent
--- http_config
    vts_zone main 1m;
--- config
    vts_upstream_stats on;
    location /status { vts_status; }
--- request
GET /status
--- error_code: 200
--- no_error_log
vts_upstream_stats



=== TEST 4: any other value is refused
--- http_config
    vts_zone main 1m;
--- config
    vts_upstream_stats maybe;
    location /status { vts_status; }
--- must_die
--- error_log
invalid value "maybe" in "vts_upstream_stats" directive
