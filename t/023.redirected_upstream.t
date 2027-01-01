# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# A request can go through more than one upstream: error_page or
# X-Accel-Redirect sends it on to a location with another proxy_pass. Each
# attempt belongs to the upstream it was made for. All of them used to be
# counted against the last one, so an upstream that was down showed no errors
# as long as another stood in for it.
#
# Nothing listens on ports 1981 and 1982.

use Test::Nginx::Socket;

repeat_each(1);
plan tests => 30;
no_shuffle();
run_tests();

__DATA__

=== TEST 1: error_page to another upstream
--- http_config
    vts_zone main 1m;
    upstream primary   { server 127.0.0.1:1981 max_fails=0; }
    upstream secondary { server 127.0.0.1:1985 max_fails=0; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
    }
--- config
    location /x { proxy_pass http://primary; error_page 502 = @fallback; }
    location @fallback { proxy_pass http://secondary; }
    location /status { vts_status; }
--- request eval
['GET /x', 'GET /x', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Aok\z/,
    qr/\Aok\z/,
    qr/\A(?!.*upstream="secondary",backend="127\.0\.0\.1:1981")(?=.*upstream="primary",backend="127\.0\.0\.1:1981",code="5xx"\} 2\n)(?=.*upstream="secondary",backend="127\.0\.0\.1:1985",code="2xx"\} 2\n)/s,
]



=== TEST 2: X-Accel-Redirect to another upstream
--- http_config
    vts_zone main 1m;
    upstream app       { server 127.0.0.1:1985; }
    upstream secondary { server 127.0.0.1:1985 max_fails=0; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
        location /accel { add_header X-Accel-Redirect /internal; return 200; }
    }
--- config
    location /accel    { proxy_pass http://app; }
    location /internal { internal; proxy_pass http://secondary; }
    location /status { vts_status; }
--- request eval
['GET /accel', 'GET /accel', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Aok\z/,
    qr/\Aok\z/,
    qr/\A(?=.*upstream="app",backend="127\.0\.0\.1:1985",code="2xx"\} 2\n)(?=.*upstream="secondary",backend="127\.0\.0\.1:1985",code="2xx"\} 2\n)/s,
]



=== TEST 3: error_page to a location without an upstream counts once
--- http_config
    vts_zone main 1m;
    upstream primary   { server 127.0.0.1:1981 max_fails=0; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
    }
--- config
    location /x { proxy_pass http://primary; error_page 502 = @static; }
    location @static { return 200 "static"; }
    location /status { vts_status; }
--- request eval
['GET /x', 'GET /x', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Astatic\z/,
    qr/\Astatic\z/,
    qr/\A(?=.*upstream="primary",backend="127\.0\.0\.1:1981",code="5xx"\} 2\n)/s,
]



=== TEST 4: one redirect after another
# /missing has no upstream of its own, and is passed through all the same.
--- http_config
    vts_zone main 1m;
    upstream primary   { server 127.0.0.1:1981 max_fails=0; }
    upstream secondary { server 127.0.0.1:1982 max_fails=0; }
    upstream app       { server 127.0.0.1:1985; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
    }
--- config
    recursive_error_pages on;
    location /x { proxy_pass http://primary; error_page 502 = @second; }
    location @second { proxy_pass http://secondary; error_page 502 = /missing; }
    location /missing { error_page 404 = @third; }
    location @third { proxy_pass http://app; }
    location /status { vts_status; }
--- request eval
['GET /x', 'GET /x', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Aok\z/,
    qr/\Aok\z/,
    qr/\A(?!.*upstream="app",backend="127\.0\.0\.1:198[12]")(?!.*upstream="secondary",backend="127\.0\.0\.1:1981")(?=.*upstream="primary",backend="127\.0\.0\.1:1981",code="5xx"\} 2\n)(?=.*upstream="secondary",backend="127\.0\.0\.1:1982",code="5xx"\} 2\n)(?=.*upstream="app",backend="127\.0\.0\.1:1985",code="2xx"\} 2\n)/s,
]



=== TEST 5: an address that a variable held stays uncounted
--- http_config
    vts_zone main 1m;
    upstream primary   { server 127.0.0.1:1981 max_fails=0; }
    upstream secondary { server 127.0.0.1:1985 max_fails=0; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
    }
--- config
    location /x { proxy_pass http://$arg_to; error_page 502 = @fallback; }
    location @fallback { proxy_pass http://secondary; }
    location /status { vts_status; }
--- request eval
['GET /x?to=127.0.0.1:1981', 'GET /x?to=127.0.0.1:1981', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Aok\z/,
    qr/\Aok\z/,
    qr/\A(?!.*upstream="[a-z]+",backend="127\.0\.0\.1:1981",code="5xx"\} [1-9])(?!.*upstream="secondary",backend="127\.0\.0\.1:1981")(?=.*upstream="secondary",backend="127\.0\.0\.1:1985",code="2xx"\} 2\n)/s,
]
