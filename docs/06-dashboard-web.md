# 06. Web Dashboard Guide (React UI)

**Ferrix** comes equipped with a comprehensive graphical dashboard built with **React 19**, **Vite**, and styled with **Tailwind CSS** in a modern dark theme.

The dashboard is a static React build served by Ferrix itself from `admin.dashboard_dir`, on the admin port, so production needs no Node.js or separate web server environments to run the web UI.

Access the dashboard by navigating to:
👉 **`http://localhost:8081/?token=<admin token>`** (the `admin.listen` address; `8080` in the Docker "full" image)

The dashboard uses the same authentication as the `/api/*` and `/metrics` endpoints on the admin port. In `token` mode the `token` query parameter is validated once and exchanged for a short-lived `HttpOnly` cookie so the dashboard's scripts and styles load; the dashboard keeps the token for API calls and removes it from the address bar. In `basic` mode the browser prompts for the credentials. In `none` mode (allowed only on a loopback listener) the token is not required.

Every dashboard page is sent with `Content-Security-Policy`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`. Keep the admin port reachable only from trusted networks: bind it to `127.0.0.1`, or put it behind a firewall or VPN. The Docker "full" image listens on `0.0.0.0:8080`, so publish that port only where you need it.

Enable it with:

```yaml
metrics:
  enabled: true
admin:
  auth:
    mode: token
    token: replace-with-a-long-random-token
  dashboard_dir: /usr/share/ferrix/dashboard   # or frontend/dist in a checkout
```

---

## 🧭 Top Navigation Bar (Navbar)

At the top of every view, the navigation bar displays:

- **Logo and Version**: Visual Ferrix branding and current running binary version.
- **Navigation Tabs**:
  - `Dashboard`: High-level operational overview and telemetry graphs.
  - `Virtual Hosts`: Manage site configs, domains, and route rules.
  - `Live Requests`: Live streaming and inspection of HTTP/WebSocket traffic.
  - `Upstreams`: Backend pool health checks and load balancing.
  - `Config Editor`: JSON configuration editor with validation and instant hot-reload.
  - `Import Nginx`: Convert Nginx `.conf` files directly into Ferrix configurations.
- **SSE Connection Status**:
  - A pulsing green indicator confirms that Server-Sent Events are active and streaming real-time metrics.
- **Uptime & Ports**:
  - Displays the active proxy port and process uptime.

---

## 📈 1. Dashboard View

The primary dashboard provides immediate operational visibility into proxy infrastructure:

1. **KPI Metric Cards**:
   - **Total Requests**: Cumulative requests served and active concurrent open connections.
   - **Throughput (RPS)**: Rolling requests per second.
   - **Avg Latency**: Average response time in milliseconds along with p95 latency.
   - **Error Rate**: Percentage of 4xx/5xx responses relative to total volume.
2. **Real-time Area Chart**:
   - Renders second-by-second throughput curves (RPS in green) and response latencies (in blue).
3. **HTTP Status Distribution**:
   - Donut chart categorizing responses into 2xx (Success), 3xx (Redirect), 4xx (Client Error), and 5xx (Server Error).
4. **Recent Activity Feed**:
   - Compact table listing the last 6 completed requests.

---

## ⚡ 2. Live Requests (Real-Time Inspection)

The Live Requests screen provides deep observability and debugging capabilities for incoming traffic:

- **Instant Event Stream**: Every request handled by Ferrix streams live into the view without reloading.
- **Status Code Filters**:
  - Quick filters for `2xx` (Success), `3xx` (Redirects), `4xx` (Client errors), or `5xx` (Server errors).
- **HTTP Method Filters**:
  - Filter by `GET`, `POST`, `PUT`, `DELETE`, or `WS` (WebSocket).
- **Live Search**:
  - Search by request path, client IP, host, or upstream backend.
- **Stream Controls**:
  - **"Pause Stream"**: Freezes scrolling to inspect a specific request without incoming events displacing the table.
  - **"Resume Stream"**: Resumes real-time streaming.
  - **"Clear"**: Flushes the local view history.

### 🔍 Request Details Modal

Clicking on any row opens a comprehensive inspection modal displaying:

- HTTP status code and method;
- Exact response time in milliseconds;
- Transferred payload size (bytes);
- Connection type (HTTP/1.1 or WebSocket);
- Client IP address and `Host` header;
- Upstream target address that processed the request;
- Full `User-Agent` string;
- Detailed error messages (for responses >= 400).

---

## 🌐 3. Virtual Hosts View

Manage domains and routing topologies through an intuitive graphical editor:

- **Site List**: View all configured domains, listen ports, and route definitions.
- **Create / Edit Virtual Host**:
  - Configure hostnames (e.g. `app.mydomain.com`, `api.mydomain.com`, or wildcard `*`).
  - Attach multiple routes with prefix patterns (e.g. `/`, `/api`, `/assets`).
  - Select route target types:
    - **Proxy Upstream**: Select load-balanced backend pools and toggle WebSocket tunneling.
    - **Static Files**: Serve local disk folders and configure `try_files` SPA fallbacks.
    - **Redirect**: Set up permanent (301) or temporary (302) redirections.
  - Changes take effect immediately via zero-downtime **Hot-Reload**.

---

## 🖥️ 4. Upstreams View

Monitor availability and performance across backend server targets:

- **Upstream Pools Overview**: Inspect cluster nodes, healthy counts, and active balancing algorithms.
- **Per-Target Health Monitoring**:
  - Visual indicators for healthy (**Healthy**) vs failing (**Unhealthy**) nodes.
  - Response latency measured by background health checks in milliseconds.
  - Consecutive failure counters and configured error thresholds.
- **Health Check Configuration**:
  - Configure probe endpoints (e.g. `/health`), probe intervals, and expected HTTP status codes.

---

## 📝 5. Config Editor View

For engineers who prefer editing configurations in code:

- **Syntax-Highlighted Editor**: Full `ferrix.yaml` with line numbers and linting.
- **"Validate & Hot-Reload"**: Validates JSON syntax and atomically updates the running server.
- **Export & Import**:
  - Download active configuration backups (`Export JSON`).
  - Upload previously saved configurations (`Import JSON`).
- **"Reset"**: Reverts uncommitted changes back to current active memory state.

## nginx modules in the panel

- **Virtual Hosts → route → "nginx modules"**: rewrite phase (`if`/`set`/`rewrite`), gRPC, `auth_request`, `valid_referers`, `secure_link`, `mirror`, `sub_filter`, SSI, `image_filter`, and for static routes `autoindex`, FLV and WebDAV; the access-log switch per route.
- **Route target**: besides proxy/static/redirect, *Fixed response* (`return 200 "ok"`) and *FastCGI / SCGI / uwsgi*.
- **Virtual Hosts → Rewrite tab**: server-level `if` and `rewrite`.
- **Upstreams**: sticky cookie and consistent hash (hash key).
- **Server** page: access log to a file, variables (`map` / `geo` / `split_clients`) and TCP/UDP streams with SNI routing (`ssl_preread`).
- **Route → "nginx modules"** also covers backend response rewrites (`proxy_redirect`, `proxy_cookie_*`, `proxy_intercept_errors`), the response cache with stale/lock/revalidate, `limit_except`, `limit_rate`, addition/charset/gunzip, `userid`, CONNECT tunnels, `empty_gif` and `random_index`; the *memcached* target.
- **Virtual Hosts → TLS tab**: certificate or Let's Encrypt, client certificates (`ssl_verify_client`) and OCSP stapling file; **Error pages** tab.
- **Upstreams**: backend TLS (`proxy_ssl_*`) and `least_time`.
- **Server** page: PROXY protocol, URL/redirect normalization, GeoIP databases, HTTP/2 and HTTP/3 limits, `json` variables, and stream TLS, `proxy_ssl`, allow/deny, limits, rates, `return` and `pass`.
