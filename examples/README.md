# nginx-vts-rust + Prometheus + Grafana example

A self-contained docker compose stack that builds `nginx` with the
`ngx_vts_rust` module, scrapes `/status` from Prometheus, and renders
the metrics in a pre-provisioned Grafana dashboard.

![Grafana dashboard rendering cache hit ratio and usage, request rates by zone and status code, upstream request distribution, which upstream servers are up, connection counts, and upstream request and response time percentiles](grafana/dashboard.png)

## Layout

```
examples/
├── docker-compose.yml
├── nginx/
│   ├── Dockerfile          # multi-stage: rust + nginx + slim runtime
│   └── nginx.conf          # vts_zone + proxy_cache_path + /status
├── prometheus/
│   └── prometheus.yml
└── grafana/
    ├── dashboard.png       # screenshot used above
    ├── provisioning/       # datasource + dashboard loader
    └── dashboards/
        └── nginx-vts.json
```

The build context is the repository root, so the Dockerfile can `COPY`
the Rust crate. Run all commands from this `examples/` directory.

## Bring it up

```bash
cd examples
docker compose up --build
```

Initial build pulls Rust + nginx source and compiles both — expect
5–10 minutes the first time. Subsequent runs use the layer cache.

Once the stack is healthy (the ports are open to this host only):

| Service     | URL                              | Notes                  |
|-------------|----------------------------------|------------------------|
| nginx       | http://localhost:18080            | proxy + cache          |
| /status     | http://localhost:18080/status     | Prometheus text output |
| Prometheus  | http://localhost:9090            |                        |
| Grafana     | http://localhost:3000            | anonymous Viewer       |

The dashboard is under **Dashboards → nginx-vts → nginx-vts**.
Admin login is `admin` / `admin` if you need to edit.

## Drive some traffic

The bundled `load.sh` produces a continuous mix of HIT / MISS / BYPASS
requests so the Grafana panels have something to plot:

```bash
./load.sh              # ~10 req/s against http://127.0.0.1:18080, forever
./load.sh -r 50        # ~50 req/s
./load.sh -d 60        # stop after 60 seconds
./load.sh -h           # full options
```

Or roll your own one-liners:

```bash
# Cacheable — first request is a MISS, the rest are HIT.
for i in $(seq 1 50); do curl -s http://localhost:18080/foo > /dev/null; done

# Force a BYPASS via the configured header.
for i in $(seq 1 10); do
  curl -s -H "X-Bypass: 1" http://localhost:18080/bypass/ > /dev/null
done

# A slow client: the upstream answers at once, the reply takes ~2 s.
curl -s http://localhost:18080/slow > /dev/null
```

Then refresh the Grafana panel — the cache hit ratio gauge, the
stacked `cache_requests_total` chart, the cache usage and the
server/upstream request rate panels should update.

The bottom row compares the two upstream histograms.
`nginx_vts_upstream_request_duration_seconds` is the whole request as
the client saw it, `nginx_vts_upstream_response_duration_seconds` only
the upstream's part. The `/slow` requests that `load.sh` sends open a
gap between them in the "request vs response p99" panel: the upstream
stays fast, the clients do not.

## What's inside nginx.conf

- `vts_zone main 1m;` — 1 MB of shared memory for the cross-worker
  counter table.
- `vts_measure_status_codes all;` — counts each status code, for the
  "Server responses / sec by status code" panel. Without it the panel
  shows the status classes.
- `proxy_cache_path … keys_zone=cache_zone1:1m` — the cache zone whose
  name becomes the `cache_zone` label in `nginx_vts_cache_requests_total`
  and `nginx_vts_cache_usage_bytes`.
- A `127.0.0.1:18091` origin server in the same container so the
  example needs no extra service.
- `location = /slow { … limit_rate 8k; }` — a 16 KB reply from the
  origin, sent to the client at 8 KB/s. It is what separates the
  upstream request and response time histograms.
- `location = /status { vts_status; access_log off; allow all; }` —
  Prometheus scrape target.  `access_log off` keeps the scrape out
  of the access log, and the LOG_PHASE handler also excludes /status
  from `nginx_vts_server_requests_total` so scrape frequency does
  not inflate the per-vhost counters.

## Stop

```bash
docker compose down -v
```

`-v` also clears the Prometheus TSDB volume if you added one.
