# 04. Configuration & Features Guide

Ferrix's configuration file is written in **YAML** (`ferrix.yaml` by default), easy to edit by hand, review in Git or generate from infrastructure-as-code tools. The REST API and the dashboard exchange the same structure as JSON. A `ferrix.json` from an older version is still read; `ferrix convert-config ferrix.json ferrix.yaml` converts it.

---

## 📄 General Structure of `ferrix.yaml`

```yaml
admin:
  listen: 127.0.0.1:8081
http:
  listen: 0.0.0.0:80
  worker_threads: 4
upstreams:
  # ... see "Upstreams and Load Balancing"
vhosts:
  # ... see "Virtual Hosts"
```

---


## One file or a folder per kind

Everything can live in `ferrix.yaml`. On a server with many sites it is easier to keep only the core settings there (`http`, `admin`, `logging`, `acme`, `metrics`, `real_ip`) and one file per item in folders next to it:

```
/etc/ferrix/
├── ferrix.yaml            # core settings
├── sites/                 # one virtual host per file
│   ├── example.com.yaml
│   └── api.example.com.yaml
├── upstreams/             # one upstream per file
│   └── backend.yaml
└── streams/               # TCP/UDP proxies
    └── postgres.yaml
```

- `ferrix split-config` (or `ferrix -c /etc/ferrix/ferrix.yaml split-config`) converts an existing single file; the old one is kept as `ferrix.yaml.bak`.
- Ferrix reads the folders whenever one of them exists; nothing has to be declared. `ferrix reload` picks up new, changed and removed files.
- A site file is the virtual host itself (`id`, `server_names`, `routes`...), a list of them, or `vhosts: [...]`. An upstream file is `name: {targets: ...}`. A stream file is one entry of `streams`.
- To park a site without deleting it, add `enabled: false` at the top and wrap it: `enabled: false` + `vhosts: [ {...} ]`. There is no `sites-available` / `sites-enabled` pair.
- Saving from the dashboard or the API rewrites only the files that changed, one per site (`sites/<id>.yaml`); disabled files are left alone.
- `ferrix convert-config /etc/ferrix/ferrix.yaml /tmp/all.yaml` writes everything back as one file.
- `ferrix import --from nginx.conf --out /etc/ferrix/ferrix.yaml` writes the split layout when `sites/`, `upstreams/` or `streams/` already exists next to the output file.

## 🌐 Virtual Hosts (Sites)

Each Virtual Host represents a server block (equivalent to an Nginx `server { ... }` block).

```yaml
id: main-vhost
name: My Web Application
server_names: [mydomain.com, www.mydomain.com, localhost]
listen_port: 443        # default: 443 with tls, 80 without
headers:
  X-Powered-By: Ferrix/0.1.0
  X-Frame-Options: SAMEORIGIN
  X-Content-Type-Options: nosniff
allowed_ips: []
denied_ips: [192.168.1.100]
basic_auth:
  username: admin
  password: secure_password_here
rate_limit:
  requests_per_second: 50
  burst: 100
routes:
  # ... see "Routing Rules"
```

### Virtual Host Properties:

- `id`: Unique identifier (used in REST API URLs).
- `name`: Friendly human-readable name displayed on the dashboard.
- `server_names`: List of hostnames or IPs accepted in the `Host` header. Supports `*` as a catch-all for all domains.
- `listen_port`: Inbound traffic listening port.
- `headers`: HTTP headers injected into all responses served by this virtual host.
- `allowed_ips`: List of authorized IPs. If empty, all IPs are allowed (except explicitly denied ones).
- `denied_ips`: Blocked IP addresses (returns `403 Forbidden`).
- `basic_auth` (optional): Protects all routes with HTTP Basic Authentication.
- `rate_limit` (optional): Global host rate limit applied per client IP.

---

## 🛣️ Routing Rules (Routes)

Inside each Virtual Host, you configure path routing rules (`routes`), equivalent to Nginx `location` blocks:

### 1. Reverse Proxy Route

Forwards traffic to a backend server pool:

```yaml
id: api-route
path_prefix: /api
strip_prefix: false
target_type: proxy_upstream
upstream_name: my_backend_cluster
websocket_enabled: true
proxy_set_headers:
  Host: $host
  X-Real-IP: $remote_addr
  X-Forwarded-For: $proxy_add_x_forwarded_for
  X-Forwarded-Proto: $scheme
add_headers:
  Access-Control-Allow-Origin: '*'
```

- `strip_prefix`: If `true`, strips `/api` from the URI path before forwarding to the backend.
- `websocket_enabled`: Enables long-lived bidirectional WebSocket tunneling.
- `proxy_set_headers`: Custom upstream headers with special variable substitution (`$host`, `$remote_addr`, `$proxy_add_x_forwarded_for`, `$scheme`).

### 2. Static Files Route with SPA Fallback

Serves local disk files and routes missing paths to `index.html`:

```yaml
id: frontend-route
path_prefix: /
strip_prefix: false
target_type: static_files
static_root: ./frontend/dist
try_files: $uri $uri/ /index.html
websocket_enabled: false
```

- `static_root`: Local disk path where files are hosted.
- `try_files`: Checks for the exact file (`$uri`), then directory index (`$uri/`), falling back to (`/index.html`). Tailor-made for React Router, Vue Router, etc.
- `autoindex`: `true` lists the directory (HTML, like nginx `autoindex on`) when it has no `index.html`. Default `false`.
- `target_type: return` + `redirect_code` + `return_body`: fixed response (nginx `return 200 "ok"`). `$scheme`, `$host` and `$request_uri` are expanded.
- `valid_referers`: list like nginx (`none`, `blocked`, `server_names`, `*.ex.com`, `ex.*`, `ex.com/path`, `~regex`). Other Referers get 403 (the nginx `if ($invalid_referer) { return 403; }` pattern).
- `auth_request: { url, set_headers, timeout_ms }`: asks `url` (GET, original headers + `X-Original-URI`/`X-Original-Method`) before serving. 2xx passes and copies `set_headers` to the backend request; 401/403 go to the client; anything else is 500.
- `mirror: [http://shadow:8080]`: sends a copy of each request (method, URI, headers; no body, like `mirror_request_body off`) and ignores the response.
- `secure_link: { md5, hash_arg, expires_arg }`: nginx `secure_link`/`secure_link_md5` (base64url MD5). Wrong hash = 403, expired = 410.
- `sub_filter: { replacements: [[from, to]], once, types }`: nginx `sub_filter` on text/html (plus `types`); uncompressed bodies up to 8 MB.
- `proxy_redirect: [[from, to]]` (`default`, prefix or `~regex` with `$1`), `proxy_cookie_path` / `proxy_cookie_domain: [[from, to]]`, `proxy_cookie_flags: [[cookie|~regex|*, "secure httponly samesite=strict nosecure ..."]]`: nginx rewrites of `Location`/`Refresh` and `Set-Cookie` from the backend.
- `proxy_intercept_errors: true`: backend 4xx/5xx are answered with the vhost `error_pages`.
- `limit_except: { methods: [GET, POST], allow: [10.0.0.0/8] }`: other methods get 403 unless the client IP is in `allow` (GET also allows HEAD).
- `limit_rate: 102400`, `limit_rate_after: 1048576`: nginx `limit_rate` / `limit_rate_after`, bytes per second for each response body after the first N bytes (turns off zero-copy sendfile for that route).
- `flv: true`: nginx `flv` pseudo-streaming; `video.flv?start=<byte>` streams from that byte with an FLV header in front.
- `empty_gif: true`: nginx `empty_gif`, answers a 1×1 transparent GIF (tracking pixels).
- `random_index: true`: nginx `random_index`, a request for a directory serves a random visible file from it.
- `userid: { name: uid, domain, path: /, expires_secs: 31536000, flags: "Secure HttpOnly" }`: nginx `userid on`, a visitor-id cookie set on the first response (and added to that request so the backend sees it).
- `add_before_body: /header.html`, `add_after_body: /footer.html`, `addition_types`: nginx addition filter; the URI is fetched as a subrequest from the same vhost (or a full URL) and wrapped around text/html bodies.
- `gunzip: true`: nginx `gunzip on`, gzip responses are decompressed (streaming) for clients that do not accept gzip.
- `charset: utf-8`, `source_charset: windows-1251`, `override_charset`, `charset_types`: nginx charset module; text responses get `; charset=` and, when the source differs, the body is converted (WHATWG encodings).
- `ssi: true` (+ `ssi_types`): nginx SSI subset on text/html — `include file|virtual` (read from `static_root`, nested up to 10), `echo var default`, `set`, `if/elif/else/endif expr`. Bodies up to 8 MB.

### 3. HTTP Redirect Route

Redirects the browser to an alternate URL:

```yaml
id: docs-route
path_prefix: /docs
strip_prefix: false
target_type: redirect
redirect_url: https://github.com/my-project
redirect_code: 301
```

---

## ⚖️ Upstreams and Load Balancing

Upstreams define pools of backend servers that share incoming workload.

```yaml
upstreams:
  my_backend_cluster:
    name: my_backend_cluster
    algorithm: round_robin
    targets:
      - url: http://10.0.0.1:3000
        weight: 3
        max_fails: 3
        fail_timeout_secs: 10
      - url: http://10.0.0.2:3000
        weight: 1
        max_fails: 3
        fail_timeout_secs: 10
    health_check:
      path: /health
      interval_secs: 5
      timeout_secs: 2
      expected_status: 200
```

### Supported Balancing Algorithms (`algorithm`):

1. **`round_robin`**: Cycles sequentially through healthy targets.
2. **`weighted_round_robin`**: Distributes proportionally to each server's configured `weight` (e.g., weight 3 receives 3x more requests than weight 1).
3. **`least_conn`**: Routes to the target with the fewest active concurrent connections at request time.
4. **`ip_hash`**: Hashes client IP to ensure continuous affinity with the same backend (sticky session).
5. **`random`**: Uniform random distribution among healthy nodes.
6. **`consistent_hash`**: Ketama-style consistent hashing on `hash_key` (nginx `hash ... consistent`). Adding or removing a server only remaps the keys that belonged to it. `hash_key` accepts `$remote_addr` (default), `$request_uri`, `$uri`, `$host`, `$http_<header>`, `$cookie_<name>` and `$arg_<name>`.

```yaml
upstreams:
  api:
    name: api
    algorithm: consistent_hash
    hash_key: $request_uri
    targets:
      - url: http://10.0.0.1:8080
      - url: http://10.0.0.2:8080
```

### Automatic Failover (_proxy_next_upstream_):

If a pool node fails (connection error, timeout, or HTTP 502/504 status code):

1. Ferrix increments the node's consecutive failure counter.
2. Immediately tries the next available target in the pool without dropping the client request.
3. Once consecutive failures reach `max_fails`, the node is temporarily marked **UNHEALTHY** until active background health checks confirm recovery.


---

## 📊 Metrics (opt-in)

Metrics are **off by default**, like nginx's `stub_status`. While disabled, the proxy does no per-request bookkeeping at all: no counters, no in-memory request log, no byte counting. Turn them on when you want the dashboard charts, Live Requests or Prometheus:

```yaml
metrics:
  enabled: true
```

When enabled:

- `GET /metrics` on the admin port serves Prometheus text format (`ferrix_requests_total`, `ferrix_request_duration_seconds` histogram, `ferrix_response_bytes_total`, `ferrix_active_requests`, `ferrix_upstream_up`), plus request counts and latency histograms per virtual host (`ferrix_vhost_requests_total`, `ferrix_vhost_request_duration_seconds`, label `vhost` = the vhost `id`) and per upstream target (`ferrix_upstream_requests_total`, `ferrix_upstream_request_duration_seconds`, labels `upstream` and `target`; they count the responses a target sent). It uses the admin authentication unless `admin.metrics_public` is `true`.
- `/api/metrics`, `/api/logs` and `/api/logs/stream` feed the dashboard.

Turning metrics on costs roughly 4–9% of throughput in the benchmarks. The control plane itself can be switched off with `admin: { enabled: false }`; Ferrix is then configured only through `ferrix.yaml` and `ferrix reload`. The web dashboard is optional: it's served by the admin server from `admin.dashboard_dir` when that is set, under the same authentication as the API (open it with `/?token=<token>` in token mode), with no extra process.

## 🗜️ Compression

```yaml
http:
  compression:
    enabled: true
    level: default
    min_length: 1024
    algorithms:
      - zstd
      - br
      - gzip
    types:
      - text/*
      - application/json
      - application/javascript
      - image/svg+xml
```

The encoding is negotiated from `Accept-Encoding` in the order of `algorithms`. `level` is `fastest`, `default` or `best`; `gzip_level` (1-9, nginx `gzip_comp_level`), `brotli_level` (0-11) and `zstd_level` (1-22) set an exact level per algorithm. A route can override the global switch with `compression: true|false`. Static files are compressed once and kept in memory (like `gzip_static`), so repeated requests cost no CPU. Proxied responses are compressed on the fly.

## 📁 Static files: caching and ranges

Small files are kept in memory so they're served without touching the disk; larger ones
are sent with `sendfile` straight from the kernel's page cache. Both limits are
configurable:

```yaml
http:
  static_cache:
    max_file_bytes: 1048576      # files up to 1 MB are cached (0 disables the cache)
    max_total_bytes: 67108864    # the cache uses at most 64 MB
```

Static responses carry `ETag` and `Last-Modified`. `If-None-Match` and `If-Modified-Since` are answered with `304 Not Modified`, and single `Range` requests are answered with `206 Partial Content` (or `416`).

## 🌍 CORS

```yaml
cors:
  allow_origins:
    - https://app.example.com
  allow_methods:
    - GET
    - POST
  allow_headers:
    - Authorization
    - Content-Type
  expose_headers:
    - X-Request-Id
  allow_credentials: true
  max_age_secs: 600
```

Set this on a route. Preflight requests (`OPTIONS` with `Access-Control-Request-Method`) are answered by Ferrix without reaching the upstream. `"*"` in `allow_origins` allows any origin. With credentials enabled, the origin is echoed back instead of `*`.

## 🧾 Custom error pages and request IDs

```yaml
error_pages:
  '404': /var/www/errors/404.html
  5xx: /var/www/errors/50x.html
```

`error_pages` belongs to a virtual host and replaces the body of the errors Ferrix generates itself, while keeping the status code. Error responses that come from an upstream pass through untouched, like nginx without `proxy_intercept_errors`.

`http: { request_id: true }` adds an `X-Request-Id` to the upstream request and to the response. An ID already sent by the client is kept.

## 🌐 HTTP versions: HTTP/1.1, HTTP/2 and HTTP/3

```yaml
http:
  protocols: [http1, http2, http3]   # default: [http1, http2]
```

`protocols` lists the HTTP versions Ferrix serves to clients; leave one out and it is refused:

| Value | Where it runs |
| --- | --- |
| `http1` | HTTP/1.0 and 1.1, on plain and TLS ports |
| `http2` | Over TLS (negotiated with ALPN) and, on plain ports, for clients that start with it (h2c) |
| `http3` | Over QUIC (UDP) on the **same port number as every TLS port**, with the same certificates. TCP responses carry `Alt-Svc: h3=":443"` so browsers switch to it |

Notes:
- `http3` needs at least one TLS virtual host, and either `http1` or `http2` must stay on: clients discover HTTP/3 through a first TCP connection.
- Open the UDP port in your firewall (and publish it in Docker: `-p 443:443/udp`).
- Requests are routed, filtered and proxied the same way whatever the version; upstreams are always reached over HTTP/1.1, like nginx.
- Changing `protocols` needs a restart (`ferrix restart`), since it changes the listeners.
- HTTP/3 is **not in the default build**, so the packages and Docker images don't include it: build Ferrix with `cargo build --release --features http3`. Even when unused it would add about 1 MB to the binary and 0.7 MB of memory, and ~5 MB once in use. Without it, `http3` in `protocols` is ignored with a warning.

## 🔐 HTTPS: several certificates per port (SNI) and Let's Encrypt

Any number of virtual hosts can share a TLS port. The certificate is chosen per connection from the SNI name: exact `server_names` first, then wildcards (`*.example.com`), then the first TLS host on the port. Certificates are re-read when the configuration changes, so a renewal only needs `ferrix reload`.

For automatic certificates, use `acme` instead of file paths:

```yaml
acme:
  email: admin@example.com
  storage_dir: ./acme
vhosts:
  - id: site
    server_names: [example.com, www.example.com]
    listen_port: 443
    tls:
      acme: true
    routes:
      # ...
```

Ferrix answers the HTTP-01 challenge on its plain-HTTP ports, so port 80 must reach it. Certificates are stored in `storage_dir` and renewed `renew_before_days` (default 30) before they expire. To test against Let's Encrypt staging, set `"directory_url": "https://acme-staging-v02.api.letsencrypt.org/directory"`. Wildcard names can't be validated over HTTP-01 and are skipped.

## 🔌 TCP/UDP streams

Layer-4 proxying, like nginx's `stream {}` block. It works for databases, Redis, MQTT, DNS and anything else that runs over TCP or UDP:

```yaml
upstreams:
  pg:
    name: pg
    algorithm: least_conn
    targets:
      - url: tcp://10.0.0.5:5432
      - url: tcp://10.0.0.6:5432
streams:
  - id: postgres
    listen: 0.0.0.0:5432
    protocol: tcp
    upstream: pg
    connect_timeout_ms: 5000
    idle_timeout_ms: 600000
```

Streams use the pool's balancing algorithm and passive health marking. `ferrix import` converts nginx `stream {}` blocks automatically. Streams start with the process; adding a new one needs a restart.

## ⚙️ Workers, CPU, open files and the default page (nginx-style settings)

These live in the `http` section and mirror nginx's main-context directives:

```yaml
http:
  worker_threads: 4
  worker_cpu_affinity: auto
  worker_connections: 4096
  worker_rlimit_nofile: 65535
  server_tokens: true
  default_page: true
```

| Ferrix (`http.*`) | nginx | What it does |
| --- | --- | --- |
| `worker_threads` | `worker_processes` | Worker threads serving the proxy ports. Default: one per CPU core available to the process. |
| `worker_cpu_affinity` | `worker_cpu_affinity` | `"off"` (default), `"auto"` (worker N on the N-th allowed core) or a list of core ids such as `[0, 2, 4, 6]`. Linux only. |
| `worker_connections` | `worker_connections` | Maximum simultaneous client connections per worker (default 4096). A worker at the limit stops accepting until a connection closes; new connections wait in the kernel's listen queue. |
| `worker_rlimit_nofile` | `worker_rlimit_nofile` | Raises the open-file limit (`RLIMIT_NOFILE`) at startup. Every connection and served file uses one descriptor, so set it above `worker_threads × worker_connections`. Going above the system's hard limit needs root. |
| `server_tokens` | `server_tokens` | `true` (default) sends `Server: ferrix/<version>` and shows the version on the default page; `false` sends just `Server: ferrix`. |
| `default_page` | the default site | `true` (default) answers requests that match no virtual host (or a host with no routes yet) with a "Welcome to Ferrix" page; `false` answers a plain `404`. |

`ferrix import` converts the matching nginx directives (`worker_processes`, `worker_cpu_affinity`, `events { worker_connections }`, `worker_rlimit_nofile`, `server_tokens`) automatically.

### Connection limits and graceful shutdown

| Field | nginx | Meaning |
|---|---|---|
| `keepalive_requests` | `keepalive_requests` | Requests served on one keep-alive connection before it is closed (default 1000, 0 = no limit). |
| `keepalive_time_ms` | `keepalive_time` | Maximum lifetime of a keep-alive connection (default 1 h, 0 = no limit). |
| `etag` | `etag` | `false` stops sending `ETag` for static files (and ignores `If-None-Match`). |
| `if_modified_since` | `if_modified_since` | `exact` (default): 304 only when the date equals the file's; `before`: also when the file is older; `off`: ignore the header. |
| `max_ranges` | `max_ranges` | Byte ranges allowed per request; `0` disables ranges, `1` disables multipart answers. |
| `shutdown_timeout_ms` | `worker_shutdown_timeout` | On `ferrix stop` / SIGTERM, Ferrix stops keeping connections alive and waits up to this long (default 30 s) for requests in flight; `0` exits at once. |

### Access log in a file (`http.access_log`)

Equivalent to nginx `log_format` + `access_log`. Works with metrics on or off; routes with `access_log: false` are skipped.

```yaml
http:
  access_log:
    path: /var/log/ferrix/access.log
    format: combined   # or e.g. '$remote_addr "$request" $status $request_time $upstream_addr'
```

Variables: `$remote_addr $remote_user $time_local $time_iso8601 $msec $request $request_method $request_uri $uri $args $status $body_bytes_sent $request_time $host $http_host $http_referer $http_user_agent $upstream_addr $scheme $request_id`.

### Log destinations (`logging`)

nginx `error_log` and `access_log` with more destinations. Unused, nothing runs: errors go to stderr and requests are not logged. Each target gets its own writer thread, so a slow destination never blocks a request.

```yaml
logging:
  error:
    level: warn            # or "warn,ferrix::http=debug"; RUST_LOG overrides it
    format: json           # text (default) or json
    targets:
      - { kind: file, path: /var/log/ferrix/error.log, max_bytes: 104857600, keep: 5 }
  access:
    format: json           # combined, json or a $variable template
    targets:
      - { kind: stdout }
      - { kind: syslog, addr: "10.0.0.5:514", facility: local7, tag: ferrix }
      - { kind: http, url: "http://vector:8686/", batch_size: 500, flush_ms: 1000 }
```

| Target | Fields | Notes |
|---|---|---|
| `off` | — | discards (`targets: []` on `error` silences the error log completely) |
| `stdout` / `stderr` | — | for containers and systemd-journald |
| `file` | `path`, `max_bytes`, `keep` | rotates to `path.1 … path.<keep>` when `max_bytes` is reached (0 = no rotation) |
| `syslog` | `addr`, `facility`, `tag` | `host:port` = UDP, `/path` = unix socket, default `/dev/log` |
| `http` | `url`, `batch_size`, `flush_ms`, `headers` | POSTs NDJSON batches; send it to Vector/Fluent Bit/Loki/ClickHouse/Elastic (a database through its HTTP ingest) |

When `logging.access.targets` is set it replaces `http.access_log`. The in-memory log (dashboard, `/api/logs`) stays controlled by `metrics.enabled`. Changes apply on reload. `ferrix import` converts `error_log` (file, stderr, syslog, level) and `access_log syslog:...`.

### More nginx options

| Field | nginx | Where |
|---|---|---|
| `autoindex_format: html\|json\|xml`, `autoindex_exact_size`, `autoindex_localtime` | same names | static route with `autoindex: true` |
| `disable_symlinks: true` | `disable_symlinks on` | static route: 403 when the path crosses a symbolic link |
| `rate_limit.dry_run`, `limit_conn.dry_run` | `limit_req_dry_run`, `limit_conn_dry_run` | vhost or route: the excess is logged (`warn`) and let through |
| `basic_auth.delay_ms` | `auth_delay` | wait before the 401, to slow down password guessing |
| `mirror_request_body: false` | `mirror_request_body off` | mirrors are sent without the body (default: with it, buffered) |
| `post_action: http://host:port` | `post_action` | fire-and-forget call after each request, same method and path |
| `proxy_store: /dir` | `proxy_store` | every 200 answer to a GET is also written to `/dir/<path>` (at most 64 MB each) |
| `ssi_silent_errors`, `ssi_last_modified` | same names | routes with `ssi: true` |
| `image_filter.sharpen`, `image_filter.transparency` | `image_filter_sharpen`, `image_filter_transparency` | `interlace` and `webp_quality` are not available (the encoder has no such modes) |
| stream `access_log`, `half_close`, `preread_timeout_ms`, `proxy_requests`, `proxy_responses` | `access_log`, `proxy_half_close`, `preread_timeout`, `proxy_requests`, `proxy_responses` | `streams[]`; session lines go to `logging.access.targets` |

Extra variables for `map`, `if`, `set` and proxy headers: `$time_local`, `$time_iso8601`, `$msec`, `$server_name`, `$server_port`, `$server_protocol`, `$request`, `$remote_user`, `$hostname`, `$pid`, `$nginx_version`. `$status`, `$request_time` and `$upstream_addr` only exist once the answer is ready, so they stay access-log variables.

Not ported: `add_trailer`, `early_hints`, `proxy_ignore_client_abort` and `memcached_next_upstream`.

### Sticky sessions (`upstreams.<name>.sticky`)

nginx `sticky cookie srv_id expires=1h path=/`. The cookie stores a hash of the target, never its address.

```yaml
upstreams:
  app:
    sticky: { cookie: srv_id, path: /, max_age_secs: 3600 }
```

### SNI routing for TCP streams (`streams[].sni_routes`)

nginx `ssl_preread on` + `map $ssl_preread_server_name`. Ferrix peeks at the TLS ClientHello (without terminating TLS) and picks the upstream by server name: exact, `*.suffix`, then `default`, then `upstream`.

```yaml
streams:
  - id: tls-443
    listen: 0.0.0.0:443
    upstream: web
    sni_routes: { api.example.com: api, "*.example.com": web, default: web }
```

### Variables, `if`, `set` and `rewrite`

nginx `map`, `geo` and `split_clients` become `http.variables`; `set`, `if` and `rewrite` exist per route (and `conditions`/`rewrites` per vhost, run before route matching). Variables work in `rewrite` targets, `if` returns, `proxy_set_headers` values and `upstream_name: $var`.

```yaml
http:
  variables:
    is_bot:  { type: map, source: $http_user_agent, entries: [{ pattern: "~*bot", value: "1" }], default: "0" }
    network: { type: geo, ranges: [{ network: 10.0.0.0/8, value: lan }], default: wan }
    canary:  { type: split_clients, source: $remote_addr, buckets: [{ percent: 10, value: app_v2 }, { percent: 0, value: app_v1 }] }
vhosts:
  - id: site
    rewrites: [{ pattern: "^/old/(.*)$", replacement: "/new/$1", flag: permanent }]
    routes:
      - id: app
        path_prefix: /
        target_type: proxy_upstream
        upstream_name: $canary
        conditions: [{ condition: "$is_bot", return_code: 403 }]
        set: [["$tier", "$network"]]
        proxy_set_headers: { X-Tier: $tier }
```

Built-ins: `$uri $request_uri $args $arg_* $http_* $cookie_* $host $remote_addr $scheme $https $request_method $content_type $content_length $1..$9`. `if` operators: `= != ~ ~* !~ !~* -f !-f -d !-d -e !-e`. Rewrite flags: `last` (re-match routes, up to 10 times), `break`, `redirect`, `permanent`. `split_clients` hashes with Ferrix's own hash, so buckets keep their sizes but not nginx's exact client assignment.

### gRPC (`grpc: true`)

nginx `grpc_pass grpc://backend;`. The route proxies over HTTP/2 to the upstream (targets `http://`/`grpc://` = h2c, `https://`/`grpcs://` = TLS + ALPN h2), keeping one multiplexed connection per target. Trailers (`grpc-status`) pass through. If the backend is unreachable the client gets `grpc-status: 14` (UNAVAILABLE). Needs the `http2` feature (on by default), and clients must reach Ferrix over HTTP/2.

```yaml
routes:
  - id: api-grpc
    path_prefix: /pkg.Service/
    target_type: proxy_upstream
    upstream_name: grpc_backend
    grpc: true
```

### FastCGI, SCGI and uwsgi (`target_type: cgi`)

nginx `fastcgi_pass` / `scgi_pass` / `uwsgi_pass` (PHP-FPM, Python apps...). `pass` is `host:port`, `unix:/path.sock` or an upstream name (its live targets are tried in order). Ferrix sends the standard `fastcgi_params` (`SCRIPT_FILENAME` = root + script, `PATH_INFO` split at `.php/`, `HTTP_*` headers...); `params` add or override entries and accept the nginx variables used by `fastcgi_params` (`$document_root`, `$realpath_root`, `$fastcgi_script_name`, `$fastcgi_path_info`, `$query_string`, `$request_method`, `$request_uri`, `$scheme`, `$https`, `$server_name`, `$server_port`, `$remote_addr`, `$content_type`, `$content_length`, `$http_*`), so an imported `include fastcgi_params;` works as is. The request body is buffered (up to `client_max_body_size`) and so is the reply (up to 64 MB). `proxy_read_timeout_ms` is the longest silence allowed between two reads from the backend, not a limit on the whole answer. With several targets, a request that was already sent is only repeated on the next one when its method is idempotent (GET, HEAD, PUT, DELETE...), never a POST.

```yaml
routes:
  - id: php
    path_prefix: '\.php(/|$)'
    match_type: regex
    target_type: cgi
    static_root: /var/www/html
    cgi: { protocol: fastcgi, pass: "unix:/run/php/php8.3-fpm.sock", index: index.php }
```

### WebDAV (`dav`)

nginx `dav_methods PUT DELETE MKCOL COPY MOVE;` on a static route. Paths stay inside `static_root`; PUT writes atomically (temp file + rename). Protect the route (basic auth / IP list) — it lets clients change files.

```yaml
routes:
  - id: uploads
    path_prefix: /dav/
    strip_prefix: true
    target_type: static_files
    static_root: /srv/dav
    dav: { methods: [PUT, DELETE, MKCOL, COPY, MOVE], create_full_put_path: true, access: 0o644 }
    basic_auth: { username: admin, password: "$2b$..." }
```

### Image filter (`image_filter`, build feature `image-filter`)

nginx `image_filter resize|crop|rotate|size|test`, for JPEG, PNG, GIF and WebP, on static or proxied responses. Not in the default build (it adds image codecs): `cargo build --release --features image-filter`. Work runs on a blocking thread.

```yaml
routes:
  - id: thumbs
    path_prefix: /thumbs/
    target_type: static_files
    static_root: /srv/images
    strip_prefix: true
    image_filter: { op: resize, width: 300, height: 0, jpeg_quality: 80, buffer_bytes: 5242880 }
```

### `least_time` balancing

`algorithm: least_time` (nginx `least_time header`): each target keeps a moving average of its response time; the pool picks the lowest `average × (active connections + 1)`. Targets not measured yet are tried first.

### URL and redirect normalization (`http`)

- `merge_slashes` (default `true`, like nginx): `//a///b` is routed and forwarded as `/a/b`.
- `absolute_redirect` (default `true`): redirects Ferrix builds itself with a relative target (`/new`, directory slash redirects, `rewrite ... redirect`, `return 301 /x`) get `scheme://host`. Backend redirects are untouched (see `proxy_redirect`).
- `port_in_redirect` (default `true`): keep the Host port in those redirects.
- `server_name_in_redirect` (default `false`): use the vhost's first concrete server name instead of the Host header.

### Cache: stale, lock, revalidate, background update

Extra `cache:` fields on a proxy route (nginx `proxy_cache_*`):

```yaml
cache:
  valid_secs: 60
  use_stale: [error, timeout, updating, http_500, http_502, http_503, http_504]
  stale_keep_secs: 86400     # how long expired entries are kept for the options below
  lock: true                 # proxy_cache_lock: one request fills, the rest wait (lock_timeout_ms, default 5000)
  revalidate: true           # proxy_cache_revalidate: If-None-Match / If-Modified-Since; 304 refreshes the entry
  background_update: true    # serve stale (needs "updating") and refresh in the background
```

`x-cache-status` shows `HIT`, `MISS`, `STALE`, `UPDATING` or `REVALIDATED`.

### PROXY protocol

- `http.proxy_protocol: true` (nginx `listen ... proxy_protocol`): every HTTP/HTTPS connection must start with a PROXY protocol v1 or v2 header (AWS NLB, HAProxy, ...); its source address becomes the client IP. Connections without it are closed.
- `streams[].accept_proxy_protocol: true`: the same for a TCP stream.
- `streams[].send_proxy_protocol: true` (nginx `proxy_protocol on`): send a v1 header with the client address to the upstream.

### TLS to the backend (`upstreams.<name>.tls`)

nginx `proxy_ssl_certificate`, `proxy_ssl_certificate_key`, `proxy_ssl_trusted_certificate`, `proxy_ssl_name` (`proxy_ssl_verify` is `verify_tls`):

```yaml
upstreams:
  internal_api:
    targets: [{ url: "https://10.0.0.5:8443" }]
    verify_tls: true
    tls:
      client_cert: /etc/ferrix/client.pem   # mTLS: certificate shown to the backend
      client_key: /etc/ferrix/client.key
      trusted_ca: /etc/ferrix/internal-ca.pem   # instead of the public web roots
      server_name: api.internal            # SNI and certificate name instead of the IP
```

### Client certificates (`tls.verify_client`)

nginx `ssl_verify_client on|optional` + `ssl_client_certificate`:

```yaml
vhosts:
  - id: api
    listen_port: 443
    tls: { cert_path: /etc/ferrix/api.pem, key_path: /etc/ferrix/api.key, verify_client: on, client_ca: /etc/ferrix/clients-ca.pem }
```

`on` answers 400 without a valid certificate; `optional` lets the request through and `$ssl_client_verify` says `SUCCESS` or `NONE`. Variables for `proxy_set_headers`: `$ssl_client_verify`, `$ssl_client_s_dn`, `$ssl_client_i_dn`, `$ssl_client_escaped_cert`. Vhosts sharing a port share one trust list (the union of their CAs). Changing `verify_client` or `client_ca` takes effect after a restart.

Encrypted keys, revocation and refused names (per virtual host):

```yaml
tls:
  cert_path: /etc/ferrix/site.pem
  key_path: /etc/ferrix/site.key              # "BEGIN ENCRYPTED PRIVATE KEY" (PKCS#8)
  key_password_file: /etc/ferrix/site.pass     # ssl_password_file: one password per line
  crl: /etc/ferrix/clients.crl                 # ssl_crl: revoked client certificates (with verify_client)
# a vhost that refuses the TLS handshake for its names (ssl_reject_handshake); no certificate needed:
tls: { reject_handshake: true }
```

A legacy `Proc-Type: 4,ENCRYPTED` key must be converted once: `openssl pkcs8 -topk8 -v2 aes-256-cbc -in old.key -out new.key`. For backends, `upstreams.<name>.tls.crl` is nginx `proxy_ssl_crl`.

Protocols, ciphers and session tickets apply to every HTTPS port (`http.tls`, restart to apply):

```yaml
http:
  tls:
    protocols: [TLSv1.3]                       # ssl_protocols; only TLSv1.2 and TLSv1.3 exist
    ciphers: [ECDHE-RSA-AES256-GCM-SHA384]     # ssl_ciphers; OpenSSL or IANA names, AEAD suites only
    session_tickets: true                      # ssl_session_tickets
    session_ticket_key: /etc/ferrix/ticket.key # ssl_session_ticket_key: openssl rand 80 > ticket.key
    early_data: false                          # ssl_early_data: 0-RTT, HTTP/3 only
```

Not available: `ssl_ocsp` (live OCSP checks of client certificates; use `crl`), 0-RTT over TCP, TLS 1.0/1.1 and CBC suites.

OCSP stapling: `tls.ocsp_file: /etc/ferrix/site.ocsp` (nginx `ssl_stapling_file`) staples that DER OCSP response; refresh the file (e.g. `openssl ocsp ... -respout`) and run `ferrix reload`. Ferrix does not query OCSP responders itself (Let's Encrypt no longer runs one).

### memcached (`target_type: memcached`)

nginx `memcached_pass` + `set $memcached_key`: the body comes from memcached `get <key>`; a miss answers 404 (pair it with `error_pages`), errors answer 502.

```yaml
routes:
  - id: cached-pages
    path_prefix: /
    target_type: memcached
    memcached: { pass: "127.0.0.1:11211", key: "$uri?$args", content_type: text/html, gzip_flag: 2 }
```

### GeoIP (`http.geoip`, build feature `geoip`, on by default)

MaxMind GeoLite2/GeoIP2 `.mmdb` files (the legacy `.dat` format of nginx's geoip module is not read):

```yaml
http:
  geoip:
    country_db: /usr/share/GeoIP/GeoLite2-Country.mmdb
    city_db: /usr/share/GeoIP/GeoLite2-City.mmdb
    asn_db: /usr/share/GeoIP/GeoLite2-ASN.mmdb
```

Variables (usable in `map`, `if`, `set`, `rewrite` and `proxy_set_headers`): `$geoip_country_code`, `$geoip_country_name`, `$geoip_continent_code`, `$geoip_city`, `$geoip_city_country_code`, `$geoip_region`, `$geoip_region_name`, `$geoip_postal_code`, `$geoip_latitude`, `$geoip_longitude`, `$geoip_org`, `$geoip_asn`. They use the client IP after `real_ip`.

### JSON variables (`type: json`)

nginx `json_set $user_id $request_body .user.id;` → `http.variables.user_id: { type: json, source: $request_body, path: .user.id }`. Paths use `.key`, `[index]` and `["key with spaces"]`; strings come out raw, other values as compact JSON, missing ones empty. When a variable reads `$request_body`, request bodies up to `http.proxy_request_buffer_size` are read into it (and still forwarded unchanged); larger ones leave it empty.

### CONNECT forward proxy (`tunnel`)

nginx `tunnel_pass`: `CONNECT host:port` requests on the route open a TCP connection and relay bytes both ways (HTTPS through a forward proxy). Other methods get the route's normal target.

```yaml
routes:
  - id: forward-proxy
    path_prefix: /
    target_type: return
    redirect_code: 405
    tunnel: { allowed_ports: [443], allowed_hosts: ["*.example.com"], idle_timeout_ms: 600000 }
    allowed_ips: [10.0.0.0/8]   # keep a forward proxy private
```

`pass: "10.0.0.5:5432"` sends every tunnel to one fixed target.

### More stream options

```yaml
streams:
  - id: pg
    listen: 0.0.0.0:5433
    upstream: postgres
    tls: { cert_path: /etc/ferrix/pg.pem, key_path: /etc/ferrix/pg.key }   # terminate TLS (listen ... ssl)
    upstream_tls: { verify: true, server_name: db.internal, trusted_ca: /etc/ferrix/ca.pem }   # proxy_ssl on
    allowed_ips: [10.0.0.0/8]       # allow / deny
    denied_ips: []
    limit_conn: 20                  # per client IP
    upload_rate: 1048576            # proxy_upload_rate, bytes/s
    download_rate: 1048576          # proxy_download_rate
  - id: banner
    listen: 0.0.0.0:7000
    return_text: "maintenance\n"    # stream return: send and close, no upstream
  - id: to-https
    listen: 0.0.0.0:8443
    pass: 127.0.0.1:443             # stream pass: hand the connection to a local listener
```

### HTTP/2 and HTTP/3 limits

```yaml
http:
  http2:
    max_concurrent_streams: 128      # http2_max_concurrent_streams
    max_header_list_size: 65536      # http2_max_header_size
    initial_stream_window: 65535     # http2_recv_buffer_size / http2_body_preread_size
    initial_connection_window: 1048576
    max_frame_size: 16384            # http2_chunk_size
    keepalive_interval_ms: 30000     # PING idle connections
  http3:
    max_concurrent_streams: 128      # http3_max_concurrent_streams
    stream_buffer_size: 65536        # http3_stream_buffer_size
    idle_timeout_ms: 75000
```

They apply after a restart (the reload warns about it).

### Request validation (nginx behaviour)

- Ambiguous requests get 400 and never reach a backend: `Content-Length` with `Transfer-Encoding`, two different `Content-Length`s, two `Host` headers, HTTP/1.1 without `Host`, lowercase or non-token methods.
- `http.allowed_methods`: methods accepted at all (default: HTTP and WebDAV methods, without TRACE); others get 405. Static routes answer only GET and HEAD (405 with `Allow: GET, HEAD` otherwise), unless WebDAV handles the method.
- `http.underscores_in_headers: false` (default): request headers with `_` are dropped, like nginx.
- `http.ignore_invalid_headers: true` (default): malformed header lines are skipped instead of 400.
- `http.max_header_line_bytes: 8192`: longer request lines get 414 and longer header lines 400.
- HTTP/0.9 (`GET /path` with no version) is answered with the bare body on plain HTTP ports, like nginx.

### Static files, errors and headers (nginx behaviour)

- URLs are percent-decoded and `.`/`..` resolved before routing (`/meu%20arquivo.pdf` serves `meu arquivo.pdf`); a path escaping the root is 400.
- On Windows and macOS, where `/Private` and `/private` are the same folder, route paths and regexes ignore case, like nginx. Windows also refuses (404) names it would open as another file: `\` in a path, a trailing dot or space, `file::$DATA`, short names (`PROGRA~1`) and devices (`CON`, `NUL`).
- A directory requested without the trailing slash is redirected (301) to `dir/`.
- Multiple ranges (`Range: bytes=0-1,4-5`) get a `multipart/byteranges` 206.
- Errors and redirects Ferrix itself generates use a built-in HTML page (light/dark). Backend, CGI, gRPC and `return` bodies are never replaced; `error_pages` still wins.
- `http.default_type` (nginx `default_type`) and `http.mime_types` (nginx `types {}`).
- `add_headers` / vhost `headers` apply to 200, 201, 204, 206, 301, 302, 303, 304, 307 and 308; `add_headers_always` / `headers_always` apply to every status (nginx `add_header ... always`).
- The importer now decodes `\n`, `\t`, `\r`, `\"`, `\'` and `\\` in quoted strings and keeps other backslashes (regexes such as `"\.php$"`).

### Proxy requests (nginx behaviour)

- Only `proxy_set_headers` are added to the request. `Host` is the upstream's name (nginx `$proxy_host`), or `upstreams.<name>.host_header`; the importer sets `host_header` to `host:port` for `proxy_pass http://host:port`. The client's headers pass through unchanged (hop-by-hop ones removed). An empty value removes a header.
- `http.proxy_forwarded_headers: true` restores the old automatic `X-Real-IP` / `X-Forwarded-For` / `X-Forwarded-Proto`.
- With `strip_prefix` (nginx `proxy_pass` with a URI) the path sent is normalized (decoded, `.`/`..` resolved) and re-encoded; without it the original request URI is sent.
- `proxy_hide_headers`, `proxy_pass_headers` (X-Accel-* and X-Pad are hidden by default), `proxy_method`, `proxy_set_body` (variables allowed), `proxy_pass_request_headers`, `proxy_pass_request_body`, and `cache.ignore_headers` (nginx `proxy_ignore_headers`: `Cache-Control`, `Set-Cookie`).
- Responses no longer carry the internal `x-ferrix-upstream` header.

### Basic auth with htpasswd files

`basic_auth.user_file` reads an htpasswd file (nginx `auth_basic_user_file`), reloaded whenever it changes, and `basic_auth.realm` sets the realm (nginx `auth_basic "..."`). Both the file and the inline `password` accept bcrypt (`$2y$`/`$2a$`/`$2b$`, e.g. `htpasswd -B`), Apache MD5 (`$apr1$`), `{SHA}`, `{SSHA}`, SHA-crypt (`$5$`, `$6$`, e.g. `openssl passwd -6`) and plain text (`{PLAIN}x` or just `x`). Comparisons are constant-time. An unreadable file denies everyone. The hash formats beyond `$apr1$` and plain text come with the `htpasswd` build feature (on by default).

### Named routes, internal redirects and `try_files` fallbacks

- `match_type: named` with `path_prefix: "@fallback"` (nginx `location @fallback`): never matched by URL.
- `internal: true` (nginx `internal`): answers 404 unless reached through an internal redirect.
- `error_redirects` on the vhost or a route (nginx `error_page`): `{ codes: [404, 502], target: "@fallback" | "/50x.html" | "https://...", status: "" | "=" | "200" }`. An empty status keeps the original code (nginx default), `=` uses the target's code, a number forces it. External URLs answer 302 (or the given 3xx). The redirected request is a GET (HEAD stays HEAD) with the original headers and no body. `recursive_error_pages` lets a redirected response be redirected again (up to 10 hops).
- `try_files` whose last item is `@name`, `=code` or a URI (`/index.php?$args`) behaves like nginx: the URI is an internal redirect, not a file lookup.
- `http.x_accel_redirect: true` follows `X-Accel-Redirect` from backends (off by default to keep the request path lean).
- The importer converts `location @name`, `internal`, `error_page` with `=`/`@name`/URLs at server and location level, and `recursive_error_pages`.

### Cache: keys, validity rules and storage (memory, disk, Redis/Dragonfly)

Route `cache:` now also takes `key` (nginx `proxy_cache_key`, variables allowed), `valid_by_status` (nginx `proxy_cache_valid` per code, `any` included), `methods` (`proxy_cache_methods`), `min_uses`, `no_cache` and `bypass` (lists of variables: any non-empty value other than `0` triggers them) and `max_body_bytes`. Validity follows nginx: `X-Accel-Expires`, then `Cache-Control: s-maxage/max-age` (`no-store`, `no-cache`, `private` mean "do not cache"), then `Expires`, then `valid_by_status`, then `valid_secs` for 200/301/302; responses with `Set-Cookie` or `Vary: *` are not stored. `ignore_headers` disables any of those checks.

`http.cache_store` chooses where entries live:

- `kind: memory` (default): in-process table, fastest.
- `kind: disk` (nginx `proxy_cache_path`): files under `path` in nginx's `levels=1:2` layout, written atomically; expired entries are swept every minute and the oldest go first above `max_bytes`. Survives restarts.
- `kind: redis` with `url: redis://[user:]password@host:port/db`: Redis, Dragonfly, KeyDB or Valkey, with pooled connections, `AUTH`, `SELECT` and per-entry TTL; keys are `prefix` + cache key. Several Ferrix instances can share one cache.
