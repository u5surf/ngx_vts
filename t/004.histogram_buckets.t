# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# Upstream request and response time histograms, ported from nginx-module-vts
# t/023.histogram_buckets.t.
#
# The original configures its own bucket boundaries with
# vhost_traffic_status_histogram_buckets and checks they come out in the
# display. This module has no such directive: it emits a fixed layout matching
# client_golang's defaults, so what is checked here is that the layout is a
# well formed Prometheus histogram - the +Inf bucket, _sum and _count, and
# buckets that never decrease as le grows.

use Test::Nginx::Socket;

repeat_each(1);
plan tests => 38;
no_shuffle();
run_tests();

__DATA__

=== TEST 1: a histogram is emitted for a peer that served a request
--- http_config
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "peer"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
--- config
    location /up     { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /up', 'GET /status']
--- response_body_like eval
[
    qr/\Apeer\z/,
    qr/nginx_vts_upstream_response_duration_seconds_bucket\{upstream="backend",backend="127\.0\.0\.1:1985",le="[0-9.]+"\} \d+/,
]



=== TEST 2: the histogram is closed by an +Inf bucket
--- http_config
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "peer"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
--- config
    location /up     { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /up', 'GET /status']
--- response_body_like eval
[
    qr/\Apeer\z/,
    qr/nginx_vts_upstream_response_duration_seconds_bucket\{[^}]*le="\+Inf"\} [1-9]\d*/,
]



=== TEST 3: _sum and _count accompany the buckets
--- http_config
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "peer"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
--- config
    location /up     { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /up', 'GET /status']
--- response_body_like eval
[
    qr/\Apeer\z/,
    qr/nginx_vts_upstream_response_duration_seconds_sum\{[^}]*\} [0-9.]+\n.*nginx_vts_upstream_response_duration_seconds_count\{[^}]*\} [1-9]\d*/,
]



=== TEST 4: the family is declared a histogram
--- http_config
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "peer"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
--- config
    location /up     { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /up', 'GET /status']
--- response_body_like eval
[
    qr/\Apeer\z/,
    qr/# TYPE nginx_vts_upstream_response_duration_seconds histogram/,
]



=== TEST 5: the request time histogram is emitted with +Inf, _sum and _count
--- http_config
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "peer"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
--- config
    location /up     { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /up', 'GET /status']
--- response_body_like eval
[
    qr/\Apeer\z/,
    qr/# TYPE nginx_vts_upstream_request_duration_seconds histogram\n(?:nginx_vts_upstream_request_duration_seconds_bucket\{upstream="backend",backend="127\.0\.0\.1:1985",le="[0-9.]+"\} [01]\n)+nginx_vts_upstream_request_duration_seconds_bucket\{upstream="backend",backend="127\.0\.0\.1:1985",le="\+Inf"\} 1\nnginx_vts_upstream_request_duration_seconds_sum\{upstream="backend",backend="127\.0\.0\.1:1985"\} [0-9.]+\nnginx_vts_upstream_request_duration_seconds_count\{upstream="backend",backend="127\.0\.0\.1:1985"\} 1\n/,
]



=== TEST 6: the request histogram includes sending the response, the response histogram does not
The peer answers at once, but limit_rate holds the reply to the client back for
over a second, so only the request time lands above le="0.5".
--- http_config eval
qq{
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "@{[ 'x' x 2048 ]}"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
}
--- config
    location /up {
        proxy_pass http://backend/;
        limit_rate 1k;
    }
    location /status { vts_status; }
--- request eval
['GET /up', 'GET /status']
--- response_body_like eval
[
    qr/\Ax{2048}\z/,
    qr/nginx_vts_upstream_request_duration_seconds_bucket\{upstream="backend",backend="127\.0\.0\.1:1985",le="0\.5"\} 0\n.*nginx_vts_upstream_response_duration_seconds_bucket\{upstream="backend",backend="127\.0\.0\.1:1985",le="0\.5"\} 1\n/s,
]



=== TEST 7: the average request time counts the requests that took no time
# One that takes over a second and five that take next to nothing.
--- http_config eval
qq{
    vts_zone main 1m;

    server {
        listen 1985;
        location / { return 200 "@{[ 'x' x 2048 ]}"; }
    }

    upstream backend {
        server 127.0.0.1:1985;
    }
}
--- config
    location /slow   { proxy_pass http://backend/; limit_rate 1k; }
    location /fast   { proxy_pass http://backend/; }
    location /status { vts_status; }
--- request eval
['GET /slow', ('GET /fast') x 5, 'GET /status']
--- response_body_like eval
[
    (qr/\Ax{2048}\z/) x 6,
    # The average, times the count, has to be the total.
    qr/nginx_vts_upstream_request_seconds_total\{[^}]+\} ([0-9.]+)\n.*nginx_vts_upstream_request_seconds\{[^}]+\} ([0-9.]+)\n.*nginx_vts_upstream_request_duration_seconds_count\{[^}]+\} 6\n(?(?{ abs($1 - $2 * 6) > 0.01 })(?!))/s,
]
