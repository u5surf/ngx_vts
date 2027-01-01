# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# No original.
#
# A request that error_page or X-Accel-Redirect sends on to another location
# has used the cache of the first one all the same. nginx forgets that cache on
# the way, and it used to be left out of the counters: an upstream that was down
# improved the hit ratio of its cache.
#
# Nothing listens on port 1981.

use Test::Nginx::Socket;

# See 005.cache_zones.t for the names of the cache directories.
our $http = <<"_EOC_";
    vts_zone main 1m;
    proxy_cache_path /tmp/vts_t024_$$\_a keys_zone=cache_one:1m;
    proxy_cache_path /tmp/vts_t024_$$\_b keys_zone=cache_two:1m;
    proxy_cache_valid 200 1m;
    upstream primary   { server 127.0.0.1:1981 max_fails=0; }
    upstream secondary { server 127.0.0.1:1985 max_fails=0; }
    server {
        listen 1985;
        location / { return 200 "ok"; }
        location /accel { add_header X-Accel-Redirect /internal; return 200; }
    }
_EOC_

repeat_each(1);
plan tests => 36;
no_shuffle();
run_tests();

__DATA__

=== TEST 1: error_page to a named location with another upstream
--- http_config eval: $::http
--- config
    location /x { proxy_cache cache_one; proxy_pass http://primary; error_page 502 = @fallback; }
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
    qr/\A(?=.*cache_zone="cache_one",status="miss"\} 2\n)/s,
]



=== TEST 2: error_page to a uri
--- http_config eval: $::http
--- config
    location /x { proxy_cache cache_one; proxy_pass http://primary; error_page 502 = /fallback; }
    location /fallback { proxy_pass http://secondary; }
    location /status { vts_status; }
--- request eval
['GET /x', 'GET /x', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Aok\z/,
    qr/\Aok\z/,
    qr/\A(?=.*cache_zone="cache_one",status="miss"\} 2\n)/s,
]



=== TEST 3: X-Accel-Redirect to a location without an upstream
--- http_config eval: $::http
--- config
    location /accel    { proxy_cache cache_one; proxy_pass http://secondary; }
    location /internal { internal; return 200 "static"; }
    location /status { vts_status; }
--- request eval
['GET /accel', 'GET /accel', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Astatic\z/,
    qr/\Astatic\z/,
    qr/\A(?=.*cache_zone="cache_one",status="miss"\} 2\n)/s,
]



=== TEST 4: the other location has a cache as well
--- http_config eval: $::http
--- config
    location /x { proxy_cache cache_one; proxy_pass http://primary; error_page 502 = @fallback; }
    location @fallback { proxy_cache cache_two; proxy_pass http://secondary; }
    location /status { vts_status; }
--- request eval
['GET /x', 'GET /x', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Aok\z/,
    qr/\Aok\z/,
    qr/\A(?=.*cache_zone="cache_one",status="miss"\} 2\n)(?=.*cache_zone="cache_one",status="hit"\} 0\n)(?=.*cache_zone="cache_two",status="miss"\} 1\n)(?=.*cache_zone="cache_two",status="hit"\} 1\n)/s,
]



=== TEST 5: a cache is counted once however many redirects follow
# @missing looks for a file. A return would end the request before the phase in
# which the module notes the cache.
--- http_config eval: $::http
--- config
    recursive_error_pages on;
    location /x { proxy_cache cache_one; proxy_pass http://primary; error_page 502 = @missing; }
    location @missing { error_page 404 = /static.txt; }
    location /status { vts_status; }
--- user_files
>>> static.txt
static
--- request eval
['GET /x', 'GET /x', 'GET /status']
--- error_code eval
[200, 200, 200]
--- response_body_like eval
[
    qr/\Astatic\n?\z/,
    qr/\Astatic\n?\z/,
    qr/\A(?=.*cache_zone="cache_one",status="miss"\} 2\n)/s,
]



=== TEST 6: the name of the cache is in a variable
--- http_config eval: $::http
--- config
    location /x { set $cache cache_one; proxy_cache $cache; proxy_pass http://primary; error_page 502 = @fallback; }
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
    qr/\A(?=.*cache_zone="cache_one",status="miss"\} 2\n)/s,
]
