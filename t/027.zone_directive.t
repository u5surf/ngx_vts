# vi:set ft=perl ts=4 sw=4 et fdm=marker:

# What vts_zone refuses. There is one zone, so a second directive would leave
# the memory of the first one unused.

use Test::Nginx::Socket;

repeat_each(1);
plan tests => 8;
no_shuffle();
run_tests();

__DATA__

=== TEST 1: a second zone is refused
--- http_config
    vts_zone main 1m;
    vts_zone other 1m;
--- config
    location /status { vts_status; }
--- must_die
--- error_log
"vts_zone" directive is duplicate



=== TEST 2: so is the same zone again
--- http_config
    vts_zone main 1m;
    vts_zone main 1m;
--- config
    location /status { vts_status; }
--- must_die
--- error_log
"vts_zone" directive is duplicate



=== TEST 3: a zone without a name is refused
--- http_config
    vts_zone "" 1m;
--- config
    location /status { vts_status; }
--- must_die
--- error_log
invalid zone name ""



=== TEST 4: one zone is fine
--- http_config
    vts_zone main 1m;
--- config
    location /status { vts_status; }
--- request
GET /status
--- response_body_like
nginx_vts_main_shm_usage_bytes\{shared="max_size"\} 1048576
