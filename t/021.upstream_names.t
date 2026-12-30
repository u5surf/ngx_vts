# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# Which upstream a request is counted against, where the configuration does not
# simply name it.
#
# With a variable in proxy_pass, nginx picks the group for each request, so
# there is none in the location's configuration to read a name from. Requests
# that were proxied that way were not counted at all.
#
# Without a vts_zone, /status used to list an upstream "backend" with a server
# 127.0.0.1:8080, whatever the configuration said.

use Test::Nginx::Socket;

repeat_each(1);
plan tests => 24;
no_shuffle();
run_tests();

__DATA__

=== TEST 1: a group named by a variable is counted like one named directly
--- http_config
    vts_zone main 1m;
    upstream app { server 127.0.0.1:1985; }
    server { listen 1985; location / { return 200 "app"; } }
--- config
    location /direct   { proxy_pass http://app; }
    location /variable { set $group app; proxy_pass http://$group; }
    location /status   { vts_status; }
--- request eval
['GET /direct', 'GET /variable', 'GET /variable', 'GET /status']
--- response_body_like eval
[
    qr/\Aapp\z/,
    qr/\Aapp\z/,
    qr/\Aapp\z/,
    qr/nginx_vts_upstream_requests_total\{upstream="app",backend="127\.0\.0\.1:1985",code="2xx"\} 3\b/,
]



=== TEST 2: the name is the group's own, not what the variable held
--- http_config
    vts_zone main 1m;
    upstream app { server 127.0.0.1:1985; }
    server { listen 1985; location / { return 200 "app"; } }
--- config
    location /variable { proxy_pass http://$arg_group; }
    location /status   { vts_status; }
--- request eval
['GET /variable?group=app', 'GET /variable?group=APP', 'GET /status']
--- response_body_like eval
[
    qr/\Aapp\z/,
    qr/\Aapp\z/,
    qr/\A(?!.*upstream="APP").*nginx_vts_upstream_requests_total\{upstream="app",backend="127\.0\.0\.1:1985",code="2xx"\} 2\b/s,
]



=== TEST 3: an address that a variable held makes no entry
# The client can choose it, so counting it would let anyone fill the zone.
--- http_config
    vts_zone main 1m;
    server { listen 1985; location / { return 200 "app"; } }
--- config
    location /variable { proxy_pass http://$arg_to; }
    location /status   { vts_status; }
--- request eval
['GET /variable?to=127.0.0.1:1985', 'GET /status']
--- response_body_like eval
[
    qr/\Aapp\z/,
    qr/\A(?!.*127\.0\.0\.1:1985).*nginx_vts_server_requests_total/s,
]



=== TEST 4: without a zone, only upstreams of the configuration are listed
--- http_config
    upstream app { server 127.0.0.1:1985; }
    server { listen 1985; location / { return 200 "app"; } }
--- config
    location /direct { proxy_pass http://app; }
    location /status { vts_status; }
--- request eval
['GET /status', 'GET /direct', 'GET /status']
--- response_body_like eval
[
    qr/\A(?!.*upstream="backend").*# VTS Status: Active/s,
    qr/\Aapp\z/,
    qr/\A(?!.*upstream="backend").*nginx_vts_upstream_requests_total\{upstream="app",backend="127\.0\.0\.1:1985",code="2xx"\} 1\b/s,
]
