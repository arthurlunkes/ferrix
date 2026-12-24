use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::parser::{parse, Directive, ParseError};
use super::report::{MigrationReport, NoteLevel};
use crate::config::{
    BasicAuthConfig, CacheConfig, FerrixConfig, LimitConnConfig, LoadBalanceAlgorithm,
    NextUpstreamCondition, ProxyNextUpstreamConfig, RateLimitConfig, RateLimitMode, RealIpHeader,
    RouteMatchType, RouteRule, RouteTargetType, Satisfy, StreamConfig, StreamProtocol, TlsConfig,
    UpstreamConfig, UpstreamTarget, VirtualHost,
};

pub struct ImportResult {
    pub config: FerrixConfig,
    pub report: MigrationReport,
}

pub fn import_str(source: &str, file_name: &str) -> Result<ImportResult, ParseError> {
    let directives = parse(source)?;
    let mut converter = Converter::new(file_name, PathBuf::new());
    converter.report.files.push(file_name.to_string());
    converter.run(&directives);
    Ok(ImportResult {
        config: converter.config,
        report: converter.report,
    })
}

pub fn import_file(path: &Path) -> Result<ImportResult, String> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
    let file_name = path.display().to_string();

    let mut directives =
        parse(&source).map_err(|e| format!("syntax error in {}: {}", file_name, e))?;

    let base_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();

    let mut converter = Converter::new(&file_name, base_dir.clone());
    converter.report.files.push(file_name.clone());
    converter.resolve_includes(&mut directives, &base_dir, 0);
    converter.run(&directives);

    Ok(ImportResult {
        config: converter.config,
        report: converter.report,
    })
}

struct Converter {
    config: FerrixConfig,
    report: MigrationReport,
    file: String,

    search_root: PathBuf,

    limit_req_zones: HashMap<String, u32>,
    limit_conn_zones: HashSet<String>,

    synthetic_upstreams: usize,
    route_seq: usize,

    http_headers: HashMap<String, String>,
    http_headers_always: HashMap<String, String>,
    recursive_error_pages: bool,

    log_formats: HashMap<String, String>,

    stream_maps: HashMap<String, HashMap<String, String>>,

    internal_locations: HashMap<String, String>,

    cache_tuning: CacheConfig,

    cache_enabled: bool,
    cache_valid_secs: u64,
    cache_bypass_headers: Vec<String>,
    cache_bypass_cookies: Vec<String>,
    cache_bypass_query: Vec<String>,

    http_cache_baseline: (bool, u64, Vec<String>, Vec<String>, Vec<String>),
}

fn syslog_target(dest: &str) -> crate::config::LogTarget {
    let mut addr = None;
    let mut facility = None;
    let mut tag = None;
    for part in dest.trim_start_matches("syslog:").split(',') {
        match part.split_once('=') {
            Some(("server", v)) => {
                addr = Some(match v.strip_prefix("unix:") {
                    Some(p) => p.to_string(),
                    None if v.contains(':') => v.to_string(),
                    None => format!("{}:514", v),
                })
            }
            Some(("facility", v)) => facility = Some(v.to_string()),
            Some(("tag", v)) => tag = Some(v.to_string()),
            _ => {}
        }
    }
    crate::config::LogTarget::Syslog {
        addr,
        facility,
        tag,
    }
}

impl Converter {
    fn new(file: &str, search_root: PathBuf) -> Self {
        let config = FerrixConfig {
            admin: Default::default(),
            http: Default::default(),
            real_ip: Default::default(),
            upstreams: HashMap::new(),
            vhosts: Vec::new(),
            acme: Default::default(),
            metrics: Default::default(),
            streams: Vec::new(),
            logging: Default::default(),
        };
        Self {
            config,
            report: MigrationReport::default(),
            file: file.to_string(),
            search_root,
            limit_req_zones: HashMap::new(),
            limit_conn_zones: HashSet::new(),
            synthetic_upstreams: 0,
            route_seq: 0,
            http_headers: HashMap::new(),
            http_headers_always: HashMap::new(),
            recursive_error_pages: false,
            log_formats: HashMap::new(),
            stream_maps: HashMap::new(),
            internal_locations: HashMap::new(),
            cache_tuning: CacheConfig::default(),
            cache_enabled: false,
            cache_valid_secs: 60,
            cache_bypass_headers: Vec::new(),
            cache_bypass_cookies: Vec::new(),
            cache_bypass_query: Vec::new(),
            http_cache_baseline: (false, 60, Vec::new(), Vec::new(), Vec::new()),
        }
    }

    fn resolve_includes(&mut self, directives: &mut Vec<Directive>, base: &Path, depth: usize) {
        if depth > 16 {
            return;
        }
        let mut index = 0;
        while index < directives.len() {
            if directives[index].name == "include" {
                let d = directives[index].clone();
                let pattern = d.arg(0).unwrap_or("").to_string();
                let expanded = self.expand_include(&pattern, base, &d, depth);
                directives.splice(index..index + 1, expanded.clone());
                index += expanded.len();
                continue;
            }
            if let Some(block) = directives[index].block.as_mut() {
                let mut inner = std::mem::take(block);
                self.resolve_includes(&mut inner, base, depth + 1);
                *block = inner;
            }
            index += 1;
        }
    }

    fn expand_include(
        &mut self,
        pattern: &str,
        base: &Path,
        d: &Directive,
        depth: usize,
    ) -> Vec<Directive> {
        if let Some(reason) = safe_include_note(pattern) {
            self.report.note(
                NoteLevel::Converted,
                &self.file,
                d.line,
                "include",
                &d.source(),
                reason,
            );
            return Vec::new();
        }

        let mut paths = if is_absolute(pattern) || base == self.search_root {
            Vec::new()
        } else {
            resolve_include_paths(pattern, &self.search_root.clone())
        };
        if paths.is_empty() {
            paths = resolve_include_paths(pattern, base);
        }

        let mut resolved_by_name = false;
        if paths.is_empty() && !pattern.contains('*') && is_absolute(pattern) {
            if let Some(name) = Path::new(pattern).file_name() {
                let matches = find_files_by_name(&self.search_root, name, 0);
                if matches.len() == 1 {
                    paths = matches;
                    resolved_by_name = true;
                }
            }
        }

        if paths.is_empty() {
            self.report.unsupported(
                &self.file,
                d.line,
                "include",
                &d.source(),
                format!(
                    "no file found for '{}'; its content was not migrated",
                    pattern
                ),
            );
            return Vec::new();
        }

        if resolved_by_name {
            self.report.partial(
                &self.file,
                d.line,
                "include",
                &d.source(),
                format!(
                    "path '{}' doesn't exist on this machine; used '{}', found \
                     by name inside the imported folder — check that it is the \
                     right file",
                    pattern,
                    paths[0].display()
                ),
            );
        }

        let mut result = Vec::new();
        for p in paths {
            let display = p.display().to_string();
            match std::fs::read_to_string(&p) {
                Ok(text) => match parse(&text) {
                    Ok(mut inner) => {
                        self.report.files.push(display);
                        let inner_base = p.parent().unwrap_or(base).to_path_buf();
                        self.resolve_includes(&mut inner, &inner_base, depth + 1);
                        result.extend(inner);
                    }
                    Err(e) => self.report.unsupported(
                        &self.file,
                        d.line,
                        "include",
                        &d.source(),
                        format!("syntax error in {}: {}", display, e),
                    ),
                },
                Err(e) => self.report.unsupported(
                    &self.file,
                    d.line,
                    "include",
                    &d.source(),
                    format!("could not read {}: {}", display, e),
                ),
            }
        }
        result
    }

    fn run(&mut self, directives: &[Directive]) {
        self.collect_upstreams_and_zones(directives);
        for d in directives {
            if d.name == "http" {
                if let Some(block) = &d.block {
                    self.collect_upstreams_and_zones(block);
                }
            }
        }

        self.collect_http_cache_scope(directives);
        for d in directives {
            if d.name == "http" {
                if let Some(block) = &d.block {
                    self.collect_http_cache_scope(block);
                }
            }
        }
        self.http_cache_baseline = (
            self.cache_enabled,
            self.cache_valid_secs,
            self.cache_bypass_headers.clone(),
            self.cache_bypass_cookies.clone(),
            self.cache_bypass_query.clone(),
        );

        for d in directives {
            match d.name.as_str() {
                "http" => {
                    if let Some(block) = &d.block {
                        for item in block {
                            self.dispatch_top_level(item);
                        }
                    }
                }
                "events" => {
                    for item in d.block.iter().flatten() {
                        match item.name.as_str() {
                            "worker_connections" => {
                                if let Some(n) = item.arg(0).and_then(|v| v.parse().ok()) {
                                    self.config.http.worker_connections = n;
                                }
                                self.converted(item, "converted to http.worker_connections");
                            }
                            _ => self.converted(
                                item,
                                "Ferrix's async runtime picks the event mechanism by itself",
                            ),
                        }
                    }
                }
                "worker_processes" => {
                    if let Some(n) = d.arg(0).and_then(|v| v.parse::<usize>().ok()) {
                        self.config.http.worker_threads = n.max(1);
                    }
                    self.converted(
                        d,
                        "converted to http.worker_threads (\"auto\" = number of cores)",
                    );
                }
                "worker_rlimit_nofile" => {
                    self.config.http.worker_rlimit_nofile = d.arg(0).and_then(|v| v.parse().ok());
                    self.converted(d, "converted to http.worker_rlimit_nofile");
                }
                "worker_cpu_affinity" => {
                    self.config.http.worker_cpu_affinity = parse_cpu_affinity(&d.args);
                    self.converted(d, "converted to http.worker_cpu_affinity");
                }
                "error_log" => self.convert_error_log(d),
                "worker_shutdown_timeout" => {
                    if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                        self.config.http.shutdown_timeout_ms = v;
                    }
                    self.converted(d, "converted to http.shutdown_timeout_ms");
                }
                "stream" => self.convert_stream(d),
                "load_module" | "pid" | "user" | "daemon" => {
                    self.report.note(
                        NoteLevel::Converted,
                        &self.file,
                        d.line,
                        &d.name,
                        &d.source(),
                        "nginx process detail, no equivalent needed",
                    );
                }
                _ => self.dispatch_top_level(d),
            }
        }

        if self.config.vhosts.is_empty() {
            self.config.vhosts.push(VirtualHost {
                id: "vhost-importado".to_string(),
                name: "Default host (no server found)".to_string(),
                server_names: vec!["*".to_string()],
                listen_port: 8000,
                headers: HashMap::new(),
                headers_always: Default::default(),
                error_redirects: Vec::new(),
                recursive_error_pages: false,
                rate_limit: None,
                limit_conn: None,
                allowed_ips: Vec::new(),
                denied_ips: Vec::new(),
                basic_auth: None,
                satisfy: Satisfy::All,
                tls: None,
                routes: Vec::new(),
                error_pages: Default::default(),
                conditions: Vec::new(),
                rewrites: Vec::new(),
            });
        }

        self.report.vhosts_created = self.config.vhosts.len();
        self.report.upstreams_created = self.config.upstreams.len();
        self.report.routes_created = self.config.vhosts.iter().map(|v| v.routes.len()).sum();

        self.report.files.sort();
        self.report.files.dedup();
    }

    fn collect_upstreams_and_zones(&mut self, block: &[Directive]) {
        for d in block {
            match d.name.as_str() {
                "limit_req_zone" => self.collect_limit_req_zone(d),
                "limit_conn_zone" => self.collect_limit_conn_zone(d),
                "upstream" => self.convert_upstream(d),
                _ => {}
            }
        }
    }

    fn collect_http_cache_scope(&mut self, block: &[Directive]) {
        let mut zone: Option<&Directive> = None;
        let mut valid: Vec<&Directive> = Vec::new();
        let mut bypass: Vec<&Directive> = Vec::new();
        for d in block {
            match d.name.as_str() {
                "proxy_cache" => zone = Some(d),
                "proxy_cache_valid" => valid.push(d),
                "proxy_cache_bypass" => bypass.push(d),
                _ => {}
            }
        }
        self.finalize_cache_scope(zone, &valid, &bypass);
    }

    fn convert_stream(&mut self, d: &Directive) {
        let Some(block) = &d.block else { return };
        for item in block.iter().filter(|i| i.name == "upstream") {
            self.convert_upstream(item);
        }
        for item in block {
            match item.name.as_str() {
                "upstream" => {}
                "map" if item.arg(0) == Some("$ssl_preread_server_name") => {
                    let mut m = HashMap::new();
                    for e in item.block.iter().flatten() {
                        if e.name == "hostnames" {
                            continue;
                        }
                        if let Some(v) = e.arg(0) {
                            m.insert(e.name.trim_start_matches('.').to_string(), v.to_string());
                            if e.name.starts_with('.') {
                                m.insert(format!("*{}", e.name), v.to_string());
                            }
                        }
                    }
                    if let Some(var) = item.arg(1) {
                        self.stream_maps.insert(var.to_string(), m);
                    }
                    self.converted(
                        item,
                        "converted to sni_routes in the stream that uses the variable",
                    );
                }
                "server" => self.convert_stream_server(item),
                "log_format" | "access_log" | "error_log" => self.converted(
                    item,
                    "Ferrix doesn't log each TCP/UDP session; traffic flows normally",
                ),
                _ => self.note_unsupported(item),
            }
        }
    }

    fn convert_stream_server(&mut self, d: &Directive) {
        let Some(block) = &d.block else { return };
        let mut listen: Option<(String, StreamProtocol)> = None;
        let mut pass: Option<String> = None;
        let mut connect_timeout_ms = 5_000;
        let mut idle_timeout_ms = 600_000;
        let mut accept_pp = false;
        let mut send_pp = false;
        let mut extra = StreamConfig::default();
        let mut listen_ssl = false;
        let mut ssl_cert: Option<String> = None;
        let mut ssl_key: Option<String> = None;
        let mut proxy_ssl = false;
        let mut up_tls = crate::config::StreamUpstreamTls {
            verify: false,
            ..Default::default()
        };
        for item in block {
            match item.name.as_str() {
                "listen" => {
                    accept_pp |= item.args.iter().any(|a| a == "proxy_protocol");
                    listen_ssl |= item.args.iter().any(|a| a == "ssl");
                    if let Some(addr) = item.arg(0) {
                        let addr = if addr.contains(':') {
                            addr.to_string()
                        } else {
                            format!("0.0.0.0:{}", addr)
                        };
                        let proto = if item.args.iter().any(|a| a == "udp") {
                            StreamProtocol::Udp
                        } else {
                            StreamProtocol::Tcp
                        };
                        listen = Some((addr, proto));
                    }
                }
                "proxy_pass" => pass = item.arg(0).map(|s| s.to_string()),
                "proxy_connect_timeout" => {
                    if let Some(v) = item.arg(0).and_then(parse_time_ms) {
                        connect_timeout_ms = v;
                    }
                }
                "proxy_timeout" => {
                    if let Some(v) = item.arg(0).and_then(parse_time_ms) {
                        idle_timeout_ms = v;
                    }
                }
                "ssl_preread" => {}
                "preread_timeout" => extra.preread_timeout_ms = item.arg(0).and_then(parse_time_ms),
                "proxy_responses" => {
                    extra.proxy_responses = item.arg(0).and_then(|v| v.parse().ok())
                }
                "proxy_requests" => extra.proxy_requests = item.arg(0).and_then(|v| v.parse().ok()),
                "proxy_half_close" => extra.half_close = item.arg(0) == Some("on"),
                "proxy_protocol" => send_pp = item.arg(0) == Some("on"),
                "allow" => extra.allowed_ips.extend(item.arg(0).map(String::from)),
                "deny" => extra.denied_ips.extend(item.arg(0).map(String::from)),
                "limit_conn" => extra.limit_conn = item.arg(1).and_then(|v| v.parse().ok()),
                "proxy_upload_rate" => {
                    extra.upload_rate = item.arg(0).and_then(parse_size).unwrap_or(0)
                }
                "proxy_download_rate" => {
                    extra.download_rate = item.arg(0).and_then(parse_size).unwrap_or(0)
                }
                "return" => extra.return_text = item.arg(0).map(String::from),
                "pass" => extra.pass = item.arg(0).map(String::from),
                "ssl_certificate" => ssl_cert = item.arg(0).map(String::from),
                "ssl_certificate_key" => ssl_key = item.arg(0).map(String::from),
                "ssl_protocols"
                | "ssl_ciphers"
                | "ssl_session_cache"
                | "ssl_session_timeout"
                | "ssl_prefer_server_ciphers"
                | "ssl_handshake_timeout" => {}
                "proxy_ssl" => proxy_ssl = item.arg(0) == Some("on"),
                "proxy_ssl_verify" => up_tls.verify = item.arg(0) == Some("on"),
                "proxy_ssl_name" => up_tls.settings.server_name = item.arg(0).map(String::from),
                "proxy_ssl_crl" => up_tls.settings.crl = item.arg(0).map(String::from),
                "proxy_ssl_trusted_certificate" => {
                    up_tls.settings.trusted_ca = item.arg(0).map(String::from)
                }
                "proxy_ssl_certificate" => {
                    up_tls.settings.client_cert = item.arg(0).map(String::from)
                }
                "proxy_ssl_certificate_key" => {
                    up_tls.settings.client_key = item.arg(0).map(String::from)
                }
                "proxy_ssl_server_name"
                | "proxy_ssl_protocols"
                | "proxy_ssl_ciphers"
                | "proxy_ssl_session_reuse" => {}
                _ => self.note_unsupported(item),
            }
        }
        if listen_ssl {
            if let (Some(cert_path), Some(key_path)) = (ssl_cert, ssl_key) {
                extra.tls = Some(crate::config::StreamTlsConfig {
                    cert_path,
                    key_path,
                });
            }
        }
        if proxy_ssl {
            extra.upstream_tls = Some(up_tls);
        }
        let no_upstream = extra.return_text.is_some() || extra.pass.is_some();
        let pass = match pass {
            Some(p) => Some(p),
            None if no_upstream => Some(String::new()),
            None => None,
        };
        let (Some((listen, protocol)), Some(pass)) = (listen, pass) else {
            self.report.unsupported(
                &self.file,
                d.line,
                "stream server",
                &d.source(),
                "needs 'listen' and 'proxy_pass' to become a stream",
            );
            return;
        };
        let port = listen.rsplit(':').next().unwrap_or("0").to_string();
        let sni_routes = self.stream_maps.get(&pass).cloned().unwrap_or_default();
        let pass = if sni_routes.is_empty() {
            pass
        } else {
            sni_routes
                .get("default")
                .or_else(|| sni_routes.values().next())
                .cloned()
                .unwrap_or_default()
        };
        let upstream = if no_upstream && pass.is_empty() {
            String::new()
        } else if self.config.upstreams.contains_key(&pass) {
            pass
        } else {
            let name = format!("stream-{}", port);
            self.config.upstreams.insert(
                name.clone(),
                UpstreamConfig {
                    name: name.clone(),
                    algorithm: LoadBalanceAlgorithm::RoundRobin,
                    targets: vec![UpstreamTarget {
                        url: format!("tcp://{}", pass),
                        weight: 1,
                        max_fails: 3,
                        fail_timeout_secs: 10,
                        backup: false,
                        down: false,
                        max_conns: None,
                    }],
                    health_check: None,
                    verify_tls: true,
                    hash_key: None,
                    host_header: None,
                    sticky: None,
                    tls: None,
                },
            );
            name
        };
        self.config.streams.push(StreamConfig {
            id: format!("stream-{}", port),
            listen,
            protocol,
            upstream,
            connect_timeout_ms,
            idle_timeout_ms,
            sni_routes,
            accept_proxy_protocol: accept_pp,
            send_proxy_protocol: send_pp,
            ..extra
        });
        self.converted(d, "converted to a TCP/UDP proxy in streams");
    }

    fn resolve_pass_url(&self, pass: &str) -> Option<String> {
        let rest = pass
            .strip_prefix("http://")
            .or_else(|| pass.strip_prefix("https://"))?;
        let rest = rest.strip_suffix("$request_uri").unwrap_or(rest);
        if rest.contains('$') {
            return None;
        }
        let (host, uri) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        Some(
            match self
                .config
                .upstreams
                .get(host)
                .and_then(|u| u.targets.first())
            {
                Some(t) => format!("{}{}", t.url.trim_end_matches('/'), uri),
                None => pass.to_string(),
            },
        )
    }

    fn convert_rewrite(&mut self, d: &Directive) -> Option<crate::config::RewriteRule> {
        use crate::config::RewriteFlag;
        let (Some(pattern), Some(replacement)) = (d.arg(0), d.arg(1)) else {
            self.note_unsupported(d);
            return None;
        };
        let flag = match d.arg(2) {
            Some("last") => RewriteFlag::Last,
            Some("break") => RewriteFlag::Break,
            Some("redirect") => RewriteFlag::Redirect,
            Some("permanent") => RewriteFlag::Permanent,
            _ => RewriteFlag::None,
        };
        self.converted(d, "converted to a rewrite rule");
        Some(crate::config::RewriteRule {
            pattern: pattern.to_string(),
            replacement: replacement.to_string(),
            flag,
        })
    }

    fn convert_if(&mut self, d: &Directive) -> Option<crate::config::ConditionConfig> {
        let raw = d.args.join(" ");
        let condition = raw
            .trim()
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(raw.trim())
            .trim()
            .to_string();
        let mut c = crate::config::ConditionConfig {
            condition,
            ..Default::default()
        };
        for inner in d.block.iter().flatten() {
            match inner.name.as_str() {
                "set" => {
                    if let (Some(k), Some(v)) = (inner.arg(0), inner.arg(1)) {
                        c.set.push((k.to_string(), v.to_string()));
                    }
                }
                "rewrite" => c.rewrite = self.convert_rewrite(inner),
                "return" => {
                    let first = inner.arg(0).unwrap_or("");
                    if let Ok(code) = first.parse::<u16>() {
                        c.return_code = Some(code);
                        c.return_value = inner.arg(1).map(String::from);
                    } else {
                        c.return_code = Some(302);
                        c.return_value = Some(first.to_string());
                    }
                }
                _ => self.note_unsupported(inner),
            }
        }
        self.converted(d, "converted to a condition (if)");
        Some(c)
    }

    fn convert_variable(&mut self, d: &Directive) {
        use crate::config::{GeoRange, MapEntry, SplitBucket, VariableDef};
        let entries = d.block.as_deref().unwrap_or(&[]);
        let (source, name) = match (d.name.as_str(), d.args.len()) {
            ("geo", 1) => (None, d.arg(0)),
            (_, _) => (d.arg(0).map(String::from), d.arg(1)),
        };
        let Some(name) = name.map(|n| n.trim_start_matches('$').to_string()) else {
            self.note_unsupported(d);
            return;
        };
        let def = match d.name.as_str() {
            "map" => {
                let mut out = Vec::new();
                let mut default = String::new();
                for e in entries {
                    let v = e.arg(0).unwrap_or("").to_string();
                    match e.name.as_str() {
                        "default" => default = v,
                        "hostnames" | "volatile" => {}
                        n => out.push(MapEntry {
                            pattern: n.to_string(),
                            value: v,
                        }),
                    }
                }
                VariableDef::Map {
                    source: source.unwrap_or_default(),
                    entries: out,
                    default,
                }
            }
            "geo" => {
                let mut ranges = Vec::new();
                let mut default = String::new();
                for e in entries {
                    let v = e.arg(0).unwrap_or("").to_string();
                    match e.name.as_str() {
                        "default" => default = v,
                        "ranges" | "proxy" | "proxy_recursive" | "delete" | "include" => {
                            self.note_unsupported(e)
                        }
                        n => ranges.push(GeoRange {
                            network: n.to_string(),
                            value: v,
                        }),
                    }
                }
                VariableDef::Geo {
                    source,
                    ranges,
                    default,
                }
            }
            _ => VariableDef::SplitClients {
                source: source.unwrap_or_default(),
                buckets: entries
                    .iter()
                    .map(|e| SplitBucket {
                        percent: e.name.trim_end_matches('%').parse().unwrap_or(0.0),
                        value: e.arg(0).unwrap_or("").to_string(),
                    })
                    .collect(),
            },
        };
        self.config.http.variables.insert(name, def);
        self.converted(d, "converted to http.variables");
    }

    fn apply_protocol_limit(&mut self, d: &Directive) -> bool {
        let size = d
            .arg(0)
            .and_then(parse_size)
            .map(|v| v.min(u32::MAX as u64) as u32);
        let num = d.arg(0).and_then(|v| v.parse::<u32>().ok());
        let h = &mut self.config.http;
        match d.name.as_str() {
            "http2_max_concurrent_streams" => h.http2.max_concurrent_streams = num,
            "http2_max_header_size" | "http2_max_field_size" => h.http2.max_header_list_size = size,
            "http2_recv_buffer_size" | "http2_body_preread_size" => {
                h.http2.initial_stream_window = size
            }
            "http2_chunk_size" => h.http2.max_frame_size = size,
            "http3_max_concurrent_streams" => h.http3.max_concurrent_streams = num,
            "http3_stream_buffer_size" => h.http3.stream_buffer_size = size,
            "http2_idle_timeout" | "http2_recv_timeout" => {
                if let Some(ms) = d.arg(0).and_then(parse_time_ms) {
                    h.keepalive_timeout_ms = ms;
                }
            }
            "http2_max_requests"
            | "http2_pool_size"
            | "http2_streams_index_size"
            | "http2_push"
            | "http2_push_preload"
            | "http2_max_concurrent_pushes"
            | "http3_hq"
            | "quic_gso"
            | "quic_retry"
            | "quic_host_key"
            | "quic_active_connection_id_limit" => {
                self.converted(d, "protocol internals; Ferrix uses the hyper/quinn default");
                return true;
            }
            _ => return false,
        }
        self.converted(d, "converted to http.http2 / http.http3");
        true
    }

    fn converted(&mut self, d: &Directive, msg: &str) {
        self.report.note(
            NoteLevel::Converted,
            &self.file,
            d.line,
            &d.name,
            &d.source(),
            msg,
        );
    }

    fn dispatch_top_level(&mut self, d: &Directive) {
        match d.name.as_str() {
            "limit_req_zone" | "limit_conn_zone" | "upstream" => {}
            "proxy_cache" | "proxy_cache_valid" | "proxy_cache_bypass" => {}
            "server" => self.convert_server(d),
            n if n.starts_with("http2_") || n.starts_with("http3_") || n.starts_with("quic_") => {
                if !self.apply_protocol_limit(d) {
                    self.note_unsupported(d);
                }
            }
            "default_type" => {
                self.config.http.default_type = d.arg(0).map(String::from);
                self.converted(d, "converted to http.default_type");
            }
            "types" => {
                for e in d.block.iter().flatten() {
                    for ext in &e.args {
                        let known = mime_guess::from_ext(ext).first();
                        if known.as_ref().map(|m| m.essence_str()) != Some(e.name.as_str()) {
                            self.config
                                .http
                                .mime_types
                                .insert(ext.to_ascii_lowercase(), e.name.clone());
                        }
                    }
                }
                self.converted(d, "converted to http.mime_types");
            }
            "recursive_error_pages" => {
                self.recursive_error_pages = d.arg(0) == Some("on");
                self.converted(d, "converted to recursive_error_pages in the hosts");
            }
            "underscores_in_headers" => {
                self.config.http.underscores_in_headers = d.arg(0) == Some("on");
                self.converted(d, "converted to http.underscores_in_headers");
            }
            "ignore_invalid_headers" => {
                self.config.http.ignore_invalid_headers = d.arg(0) != Some("off");
                self.converted(d, "converted to http.ignore_invalid_headers");
            }
            "large_client_header_buffers" => {
                if let Some(size) = d.arg(1).and_then(parse_size) {
                    self.config.http.max_header_line_bytes = size as usize;
                }
                self.converted(d, "the size was converted to http.max_header_line_bytes");
            }
            "map" | "geo" | "split_clients" => self.convert_variable(d),
            "json_set" => match (d.arg(0), d.arg(1), d.arg(2)) {
                (Some(name), Some(source), Some(path)) => {
                    self.config.http.variables.insert(
                        name.trim_start_matches('$').to_string(),
                        crate::config::VariableDef::Json {
                            source: source.to_string(),
                            path: path.to_string(),
                        },
                    );
                    self.converted(d, "converted to a json variable in http.variables");
                }
                _ => self.note_unsupported(d),
            },
            "json_max_depth" => {}
            "geoip_country" | "geoip_city" | "geoip_org" | "geoip2" => {
                let Some(path) = d.arg(0) else { return };
                if path.ends_with(".dat") {
                    self.report.unsupported(
                        &self.file,
                        d.line,
                        &d.name,
                        &d.source(),
                        "Ferrix reads MaxMind .mmdb databases (GeoLite2); \
                         download the .mmdb version and use http.geoip",
                    );
                    return;
                }
                let g = self.config.http.geoip.get_or_insert_with(Default::default);
                let lower = path.to_ascii_lowercase();
                if d.name == "geoip_org" || lower.contains("asn") {
                    g.asn_db = Some(path.to_string());
                } else if d.name == "geoip_city" || lower.contains("city") {
                    g.city_db = Some(path.to_string());
                } else {
                    g.country_db = Some(path.to_string());
                }
                self.converted(
                    d,
                    "converted to http.geoip; use the variables \
                     $geoip_country_code, $geoip_city etc.",
                );
            }
            "proxy_cache_use_stale"
            | "proxy_cache_lock"
            | "proxy_cache_lock_timeout"
            | "proxy_cache_revalidate"
            | "proxy_cache_background_update"
            | "proxy_cache_key"
            | "proxy_cache_methods"
            | "proxy_cache_min_uses"
            | "proxy_no_cache"
            | "proxy_cache_max_range_offset"
            | "proxy_cache_convert_head"
            | "proxy_cache_lock_age" => {
                self.apply_cache_tuning(d);
            }
            "merge_slashes"
            | "absolute_redirect"
            | "port_in_redirect"
            | "server_name_in_redirect" => {
                let on = d.arg(0) == Some("on");
                let h = &mut self.config.http;
                match d.name.as_str() {
                    "merge_slashes" => h.merge_slashes = on,
                    "absolute_redirect" => h.absolute_redirect = on,
                    "port_in_redirect" => h.port_in_redirect = on,
                    _ => h.server_name_in_redirect = on,
                }
                self.converted(d, "converted to a global option in http");
            }
            "log_format" => {
                let args: Vec<&str> = d
                    .args
                    .iter()
                    .skip(1)
                    .map(|s| s.as_str())
                    .filter(|a| !a.starts_with("escape="))
                    .collect();
                if let Some(name) = d.arg(0) {
                    self.log_formats.insert(name.to_string(), args.concat());
                    self.converted(d, "kept for the access_log that uses this name");
                }
            }
            "error_log" => self.convert_error_log(d),
            "ssl_protocols"
            | "ssl_ciphers"
            | "ssl_session_tickets"
            | "ssl_session_ticket_key"
            | "ssl_early_data" => self.apply_tls_setting(d),
            "access_log" => match d.arg(0) {
                Some("off") => self.converted(d, "no log file"),
                Some(path) if path.starts_with("syslog:") => {
                    let name = d.arg(1).unwrap_or("combined");
                    let format = self
                        .log_formats
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| "combined".to_string());
                    self.config.logging.access.format = format;
                    self.config.logging.access.targets.push(syslog_target(path));
                    self.converted(d, "converted to logging.access.targets (syslog)");
                }
                Some(path) if !path.starts_with("syslog:") => {
                    let name = d.arg(1).unwrap_or("combined");
                    let format = if name == "combined" {
                        "combined".to_string()
                    } else if let Some(f) = self.log_formats.get(name) {
                        f.clone()
                    } else {
                        self.report.unsupported(
                            &self.file,
                            d.line,
                            "access_log",
                            &d.source(),
                            format!("log_format '{}' was not defined before", name),
                        );
                        return;
                    };
                    self.config.http.access_log = Some(crate::config::AccessLogConfig {
                        path: path.to_string(),
                        format,
                    });
                    self.converted(d, "converted to http.access_log");
                }
                _ => self.note_unsupported(d),
            },
            "server_tokens" => {
                self.config.http.server_tokens = d.arg(0) != Some("off");
                self.converted(d, "converted to http.server_tokens");
            }
            "gzip" | "brotli" | "zstd" => {
                self.config.http.compression.enabled = d.arg(0) == Some("on");
                self.converted(
                    d,
                    "Ferrix's gzip/brotli/zstd compression, negotiated by Accept-Encoding",
                );
            }
            "gzip_min_length" => {
                if let Some(v) = d.arg(0).and_then(parse_size) {
                    self.config.http.compression.min_length = v;
                }
                self.converted(d, "converted to http.compression.min_length");
            }
            "gzip_comp_level" | "brotli_comp_level" => {
                let level = d.arg(0).and_then(|v| v.parse::<u32>().ok()).unwrap_or(5);
                if d.name == "gzip_comp_level" {
                    self.config.http.compression.gzip_level = Some(level.clamp(1, 9) as u8);
                } else {
                    self.config.http.compression.brotli_level = Some(level.min(11) as u8);
                }
                self.config.http.compression.level = match level {
                    0..=3 => crate::config::CompressionLevel::Fastest,
                    4..=6 => crate::config::CompressionLevel::Default,
                    _ => crate::config::CompressionLevel::Best,
                };
                self.converted(d, "converted to http.compression.level");
            }
            "gzip_types" | "brotli_types" => {
                let types = &mut self.config.http.compression.types;
                for t in &d.args {
                    let t = if t == "*" {
                        "*/*".to_string()
                    } else {
                        t.clone()
                    };
                    if !types.contains(&t) {
                        types.push(t);
                    }
                }
                self.converted(d, "types added to http.compression.types");
            }
            "gzip_vary" | "gzip_proxied" | "gzip_static" | "gzip_disable" | "gzip_http_version"
            | "gzip_buffers" | "brotli_static" => {
                self.converted(
                    d,
                    "Ferrix already handles this automatically when compressing",
                );
            }

            "client_max_body_size" => {
                if let Some(v) = d.arg(0).and_then(parse_size) {
                    self.config.http.client_max_body_size = v;
                }
            }
            "client_header_timeout" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.client_header_timeout_ms = v;
                }
            }
            "client_body_timeout" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.client_body_timeout_ms = v;
                }
            }
            "keepalive_timeout" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.keepalive_timeout_ms = v;
                }
            }
            "keepalive_requests" => {
                if let Some(v) = d.arg(0).and_then(|v| v.parse().ok()) {
                    self.config.http.keepalive_requests = v;
                }
                self.converted(d, "converted to http.keepalive_requests");
            }
            "keepalive_time" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.keepalive_time_ms = v;
                }
                self.converted(d, "converted to http.keepalive_time_ms");
            }
            "max_ranges" => {
                self.config.http.max_ranges = d.arg(0).and_then(|v| v.parse().ok());
                self.converted(d, "converted to http.max_ranges");
            }
            "etag" => {
                self.config.http.etag = d.arg(0) != Some("off");
                self.converted(d, "converted to http.etag");
            }
            "if_modified_since" => {
                use crate::config::IfModifiedSince;
                self.config.http.if_modified_since = match d.arg(0) {
                    Some("off") => IfModifiedSince::Off,
                    Some("before") => IfModifiedSince::Before,
                    _ => IfModifiedSince::Exact,
                };
                self.converted(d, "converted to http.if_modified_since");
            }
            "proxy_connect_timeout" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.proxy_connect_timeout_ms = v;
                }
            }
            "proxy_read_timeout" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.proxy_read_timeout_ms = v;
                }
            }
            "proxy_send_timeout" => {
                if let Some(v) = d.arg(0).and_then(parse_time_ms) {
                    self.config.http.proxy_send_timeout_ms = v;
                }
            }

            "set_real_ip_from" => {
                if let Some(v) = d.arg(0) {
                    self.config.real_ip.trusted_proxies.push(v.to_string());
                }
            }
            "real_ip_header" => {
                self.config.real_ip.header =
                    match d.arg(0).unwrap_or("").to_ascii_lowercase().as_str() {
                        "x-forwarded-for" => RealIpHeader::XForwardedFor,
                        "x-real-ip" => RealIpHeader::XRealIp,
                        other => {
                            self.report.unsupported(
                                &self.file,
                                d.line,
                                "real_ip_header",
                                &d.source(),
                                format!(
                                    "Ferrix only understands X-Forwarded-For \
                                     and X-Real-IP, not '{}'",
                                    other
                                ),
                            );
                            RealIpHeader::None
                        }
                    };
            }
            "real_ip_recursive" => {
                self.config.real_ip.recursive = d.arg(0) == Some("on");
            }

            "add_header" => {
                let mut headers = std::mem::take(&mut self.http_headers);
                let mut always = std::mem::take(&mut self.http_headers_always);
                self.apply_add_header(d, &mut headers, &mut always);
                self.http_headers = headers;
                self.http_headers_always = always;
            }

            "proxy_cache_path" => {
                let store = &mut self.config.http.cache_store;
                store.kind = crate::config::CacheStoreKind::Disk;
                store.path = d.arg(0).map(String::from);
                if let Some(max) = d.args.iter().find_map(|a| a.strip_prefix("max_size=")) {
                    store.max_bytes = parse_size(max).unwrap_or(0);
                }
                self.converted(
                    d,
                    "converted to http.cache_store on disk (all zones share this directory)",
                );
            }

            _ => self.note_unsupported(d),
        }
    }

    fn collect_limit_req_zone(&mut self, d: &Directive) {
        let mut zone_name = None;
        let mut rate = None;
        for arg in &d.args {
            if let Some(v) = arg.strip_prefix("zone=") {
                zone_name = Some(v.split(':').next().unwrap_or(v).to_string());
            } else if let Some(v) = arg.strip_prefix("rate=") {
                rate = parse_rate_per_second(v);
            }
        }
        match (zone_name, rate) {
            (Some(name), Some(r)) => {
                self.limit_req_zones.insert(name, r);
            }
            _ => self.report.unsupported(
                &self.file,
                d.line,
                "limit_req_zone",
                &d.source(),
                "could not read the zone name or the rate",
            ),
        }

        if let Some(key) = d.args.first() {
            if key != "$binary_remote_addr" && key != "$remote_addr" {
                self.report.partial(
                    &self.file,
                    d.line,
                    "limit_req_zone",
                    &d.source(),
                    format!(
                        "the key '{}' was replaced by the client IP; Ferrix \
                         doesn't limit by an arbitrary variable",
                        key
                    ),
                );
            }
        }
    }

    fn collect_limit_conn_zone(&mut self, d: &Directive) {
        for arg in &d.args {
            if let Some(v) = arg.strip_prefix("zone=") {
                self.limit_conn_zones
                    .insert(v.split(':').next().unwrap_or(v).to_string());
            }
        }
    }

    fn convert_upstream(&mut self, d: &Directive) {
        let Some(name) = d.arg(0) else {
            self.report.unsupported(
                &self.file,
                d.line,
                "upstream",
                &d.source(),
                "block without a name",
            );
            return;
        };
        let Some(block) = &d.block else { return };

        let mut targets = Vec::new();
        let mut algorithm = None;
        let mut hash_key: Option<String> = None;
        let mut sticky: Option<crate::config::StickyConfig> = None;
        let mut has_weights = false;

        for item in block {
            match item.name.as_str() {
                "server" => {
                    if let Some(t) = self.parse_upstream_server(item) {
                        if t.weight > 1 {
                            has_weights = true;
                        }
                        targets.push(t);
                    }
                }
                "least_conn" => algorithm = Some(LoadBalanceAlgorithm::LeastConn),
                "least_time" => algorithm = Some(LoadBalanceAlgorithm::LeastTime),
                "ip_hash" => algorithm = Some(LoadBalanceAlgorithm::IpHash),
                "random" => algorithm = Some(LoadBalanceAlgorithm::Random),
                "hash" => {
                    algorithm = Some(LoadBalanceAlgorithm::ConsistentHash);
                    hash_key = item.arg(0).map(|s| s.to_string());
                    self.report.note(
                        NoteLevel::Converted,
                        &self.file,
                        item.line,
                        "hash",
                        &item.source(),
                        "converted to consistent_hash (ketama ring) on the same key",
                    );
                }
                "sticky" if item.arg(0) == Some("cookie") => {
                    let mut sc = crate::config::StickyConfig {
                        cookie: item.arg(1).unwrap_or("route").to_string(),
                        ..Default::default()
                    };
                    for a in item.args.iter().skip(2) {
                        if let Some(p) = a.strip_prefix("path=") {
                            sc.path = Some(p.to_string());
                        } else if let Some(e) = a.strip_prefix("expires=") {
                            sc.max_age_secs = parse_time_ms(e).map(|ms| ms / 1000);
                        }
                    }
                    sticky = Some(sc);
                    self.converted(item, "converted to upstream.sticky (cookie)");
                }
                "keepalive" => self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    item.line,
                    "keepalive",
                    &item.source(),
                    "Ferrix reuses backend connections automatically",
                ),
                _ => self.note_unsupported(item),
            }
        }

        if targets.is_empty() {
            self.report.unsupported(
                &self.file,
                d.line,
                "upstream",
                &d.source(),
                format!("pool '{}' has no usable server", name),
            );
            return;
        }

        let algorithm = algorithm.unwrap_or(if has_weights {
            LoadBalanceAlgorithm::WeightedRoundRobin
        } else {
            LoadBalanceAlgorithm::RoundRobin
        });

        self.config.upstreams.insert(
            name.to_string(),
            UpstreamConfig {
                name: name.to_string(),
                algorithm,
                targets,
                health_check: None,
                verify_tls: true,
                hash_key,
                host_header: None,
                sticky,
                tls: None,
            },
        );
    }

    fn parse_upstream_server(&mut self, d: &Directive) -> Option<UpstreamTarget> {
        let addr = d.arg(0)?;
        let mut target = UpstreamTarget {
            url: normalize_upstream_url(addr),
            weight: 1,
            max_fails: 3,
            fail_timeout_secs: 10,
            backup: false,
            down: false,
            max_conns: None,
        };

        for arg in d.args.iter().skip(1) {
            if let Some(v) = arg.strip_prefix("weight=") {
                target.weight = v.parse().unwrap_or(1);
            } else if let Some(v) = arg.strip_prefix("max_fails=") {
                target.max_fails = v.parse().unwrap_or(3);
            } else if let Some(v) = arg.strip_prefix("fail_timeout=") {
                target.fail_timeout_secs = parse_time_ms(v).map(|ms| ms / 1000).unwrap_or(10);
            } else if let Some(v) = arg.strip_prefix("max_conns=") {
                target.max_conns = v.parse().ok();
            } else if arg == "backup" {
                target.backup = true;
            } else if arg == "down" {
                target.down = true;
            } else if arg.starts_with("slow_start=") {
                self.report.unsupported(
                    &self.file,
                    d.line,
                    "slow_start",
                    &d.source(),
                    "Ferrix has no gradual recovery of a server",
                );
            } else if arg == "resolve" {
                self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    d.line,
                    "resolve",
                    &d.source(),
                    "Ferrix resolves the name on each connection",
                );
            }
        }

        if target.max_fails == 0 {
            target.max_fails = u32::MAX;
        }

        Some(target)
    }

    fn convert_server(&mut self, d: &Directive) {
        let tuning_outside = self.cache_tuning.clone();
        self.convert_server_inner(d);
        self.cache_tuning = tuning_outside;
    }

    fn convert_server_inner(&mut self, d: &Directive) {
        let Some(block) = &d.block else { return };

        (
            self.cache_enabled,
            self.cache_valid_secs,
            self.cache_bypass_headers,
            self.cache_bypass_cookies,
            self.cache_bypass_query,
        ) = self.http_cache_baseline.clone();

        let index = self.config.vhosts.len();
        let mut vhost = VirtualHost {
            id: format!("vhost-{}", index + 1),
            name: String::new(),
            server_names: Vec::new(),
            listen_port: 80,
            headers: self.http_headers.clone(),
            headers_always: self.http_headers_always.clone(),
            error_redirects: Vec::new(),
            recursive_error_pages: self.recursive_error_pages,
            rate_limit: None,
            limit_conn: None,
            allowed_ips: Vec::new(),
            denied_ips: Vec::new(),
            basic_auth: None,
            satisfy: Satisfy::All,
            tls: None,
            routes: Vec::new(),
            error_pages: Default::default(),
            conditions: Vec::new(),
            rewrites: Vec::new(),
        };

        let mut server_root: Option<String> = None;
        let mut auth_realm: Option<String> = None;
        let mut server_return: Option<&Directive> = None;
        let mut saw_ssl_listen = false;
        let mut ssl_cert: Option<String> = None;
        let mut ssl_key: Option<String> = None;
        let mut client_verify = crate::config::ClientVerify::Off;
        let mut client_ca: Option<String> = None;
        let mut ocsp_file: Option<String> = None;
        let mut key_password_file: Option<String> = None;
        let mut crl: Option<String> = None;
        let mut reject_handshake = false;

        let mut server_gzip: Option<bool> = None;
        let mut error_pages: Vec<&Directive> = Vec::new();
        let mut certbot_redirect: Option<RouteRule> = None;
        let mut cache_zone: Option<&Directive> = None;
        let mut cache_valid: Vec<&Directive> = Vec::new();
        let mut cache_bypass: Vec<&Directive> = Vec::new();

        for item in block {
            match item.name.as_str() {
                "listen" => saw_ssl_listen |= self.apply_listen(item, &mut vhost),
                "ssl_certificate" => ssl_cert = item.arg(0).map(|s| s.to_string()),
                "ssl_certificate_key" => ssl_key = item.arg(0).map(|s| s.to_string()),
                "ssl_verify_client" => {
                    client_verify = match item.arg(0) {
                        Some("on") => crate::config::ClientVerify::On,
                        Some("optional") | Some("optional_no_ca") => {
                            crate::config::ClientVerify::Optional
                        }
                        _ => crate::config::ClientVerify::Off,
                    };
                    self.converted(item, "converted to tls.verify_client");
                }
                "ssl_stapling_file" => ocsp_file = item.arg(0).map(String::from),
                "ssl_password_file" => {
                    key_password_file = item.arg(0).map(String::from);
                    self.converted(item, "converted to tls.key_password_file");
                }
                "ssl_crl" => {
                    crl = item.arg(0).map(String::from);
                    self.converted(item, "converted to tls.crl");
                }
                "ssl_reject_handshake" => {
                    reject_handshake = item.arg(0) == Some("on");
                    self.converted(item, "converted to tls.reject_handshake");
                }
                "ssl_protocols"
                | "ssl_ciphers"
                | "ssl_session_tickets"
                | "ssl_session_ticket_key"
                | "ssl_early_data" => self.apply_tls_setting(item),
                "ssl_stapling" | "ssl_stapling_verify" => self.converted(
                    item,
                    "Ferrix staples the OCSP response from tls.ocsp_file \
                     (ssl_stapling_file); it doesn't fetch it from the \
                     responder by itself",
                ),
                "ssl_client_certificate" | "ssl_trusted_certificate" => {
                    if item.name == "ssl_client_certificate" || client_ca.is_none() {
                        client_ca = item.arg(0).map(String::from);
                    }
                }
                "if" => {
                    certbot_redirect = self.try_convert_certbot_https_redirect(item);
                    if certbot_redirect.is_none() {
                        if let Some(c) = self.convert_if(item) {
                            vhost.conditions.push(c);
                        }
                    }
                }
                "rewrite" => {
                    if let Some(r) = self.convert_rewrite(item) {
                        vhost.rewrites.push(r);
                    }
                }
                "set" => {
                    if let (Some(k), Some(v)) = (item.arg(0), item.arg(1)) {
                        vhost.conditions.push(crate::config::ConditionConfig {
                            condition: "1".into(),
                            set: vec![(k.to_string(), v.to_string())],
                            ..Default::default()
                        });
                        self.converted(item, "converted to a set in the vhost");
                    }
                }
                "proxy_cache_use_stale"
                | "proxy_cache_lock"
                | "proxy_cache_lock_timeout"
                | "proxy_cache_revalidate"
                | "proxy_cache_background_update"
                | "proxy_cache_key"
                | "proxy_cache_methods"
                | "proxy_cache_min_uses"
                | "proxy_no_cache"
                | "proxy_cache_max_range_offset"
                | "proxy_cache_convert_head"
                | "proxy_cache_lock_age" => {
                    self.apply_cache_tuning(item);
                }
                n if (n.starts_with("http2_")
                    || n.starts_with("http3_")
                    || n.starts_with("quic_"))
                    && self.apply_protocol_limit(item) => {}
                "server_name" => {
                    vhost.server_names.extend(item.args.iter().cloned());
                }
                "root" => server_root = item.arg(0).map(|s| s.to_string()),
                "location" => {}
                "allow" => {
                    if let Some(v) = item.arg(0) {
                        vhost.allowed_ips.push(v.to_string());
                    }
                }
                "deny" => {
                    if let Some(v) = item.arg(0) {
                        vhost.denied_ips.push(v.to_string());
                    }
                }
                "satisfy" => {
                    vhost.satisfy = if item.arg(0) == Some("any") {
                        Satisfy::Any
                    } else {
                        Satisfy::All
                    };
                }
                "auth_basic" => {
                    if item.arg(0) != Some("off") {
                        auth_realm = Some(item.arg(0).unwrap_or("Restrito").to_string());
                    }
                }
                "auth_basic_user_file" => {
                    vhost.basic_auth =
                        Some(self.placeholder_basic_auth(item, auth_realm.as_deref()));
                }
                "add_header" => {
                    self.apply_add_header(item, &mut vhost.headers, &mut vhost.headers_always)
                }
                "limit_req" => {
                    vhost.rate_limit = self.parse_limit_req(item);
                }
                "limit_conn" => {
                    vhost.limit_conn = self.parse_limit_conn(item);
                }
                "return" => server_return = Some(item),
                "http2" => {
                    if item.arg(0) != Some("off") {
                        self.report.note(
                            NoteLevel::Converted,
                            &self.file,
                            item.line,
                            "http2",
                            &item.source(),
                            "HTTP/2 turns on by itself over ALPN whenever TLS \
                             is configured in this vhost — there is no separate \
                             flag (and none is needed)",
                        );
                    }
                }
                "index" => self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    item.line,
                    "index",
                    &item.source(),
                    "Ferrix serves index.html in directories automatically",
                ),
                "proxy_cache" => cache_zone = Some(item),
                "proxy_cache_valid" => cache_valid.push(item),
                "proxy_cache_bypass" => cache_bypass.push(item),
                "gzip" | "brotli" => {
                    server_gzip = Some(item.arg(0) == Some("on"));
                    self.converted(item, "compression turned on for this host's routes");
                }
                "error_page" => error_pages.push(item),
                _ => self.note_unsupported(item),
            }
        }

        for item in error_pages {
            if let Some(rule) = parse_error_redirect(item) {
                vhost.error_redirects.push(rule);
                self.converted(item, "converted to error_redirects (internal redirect)");
                continue;
            }
            let Some(uri) = item.args.last().filter(|u| u.starts_with('/')) else {
                self.note_unsupported(item);
                continue;
            };
            let Some(root) = &server_root else {
                self.report.partial(
                    &self.file,
                    item.line,
                    "error_page",
                    &item.source(),
                    "without a 'root' in the server the file can't be found; \
                     configure error_pages by hand",
                );
                continue;
            };
            let path = format!(
                "{}/{}",
                root.trim_end_matches('/'),
                uri.trim_start_matches('/')
            );
            for code in &item.args[..item.args.len() - 1] {
                if code.parse::<u16>().is_ok() {
                    vhost.error_pages.insert(code.clone(), path.clone());
                }
            }
            self.converted(item, "converted to the host's error_pages");
        }

        self.finalize_cache_scope(cache_zone, &cache_valid, &cache_bypass);
        let server_cache_state = (
            self.cache_enabled,
            self.cache_valid_secs,
            self.cache_bypass_headers.clone(),
            self.cache_bypass_cookies.clone(),
            self.cache_bypass_query.clone(),
        );

        if vhost.server_names.is_empty() {
            vhost.server_names.push("*".to_string());
        }
        vhost.name = format!(
            "{} (port {})",
            vhost.server_names.join(", "),
            vhost.listen_port
        );

        match (ssl_cert, ssl_key) {
            (Some(cert_path), Some(key_path)) => {
                vhost.tls = Some(TlsConfig {
                    cert_path,
                    key_path,
                    acme: false,
                    verify_client: client_verify,
                    client_ca: client_ca.clone(),
                    ocsp_file: ocsp_file.clone(),
                    key_password_file: key_password_file.clone(),
                    crl: crl.clone(),
                    reject_handshake,
                });
                if saw_ssl_listen {
                    self.report.note(
                        NoteLevel::Converted,
                        &self.file,
                        d.line,
                        "listen ssl",
                        &d.source(),
                        "TLS enabled with the certificate found — HTTP/2 turns \
                         on by itself over ALPN",
                    );
                }
            }
            (cert, _key) if saw_ssl_listen => {
                let missing = if cert.is_none() {
                    "ssl_certificate"
                } else {
                    "ssl_certificate_key"
                };
                self.report.partial(
                    &self.file,
                    d.line,
                    "listen ssl",
                    &d.source(),
                    format!(
                        "'{}' is missing — the port was migrated, but without \
                         TLS the traffic will be HTTP",
                        missing
                    ),
                );
            }
            _ => {}
        }

        self.internal_locations = block
            .iter()
            .filter(|l| l.name == "location")
            .filter_map(|l| {
                let path = l.args.last()?.clone();
                let pass = l
                    .block
                    .iter()
                    .flatten()
                    .find(|d| d.name == "proxy_pass")?
                    .arg(0)?;
                Some((path, self.resolve_pass_url(pass)?))
            })
            .collect();

        for item in block {
            if item.name == "location" {
                let is_internal = item.block.iter().flatten().any(|d| d.name == "internal");
                if is_internal
                    && item
                        .args
                        .last()
                        .is_some_and(|p| self.internal_locations.contains_key(p))
                {
                    self.converted(
                        item,
                        "internal location: used by auth_request/mirror, it \
                         doesn't become a public route",
                    );
                    continue;
                }
                (
                    self.cache_enabled,
                    self.cache_valid_secs,
                    self.cache_bypass_headers,
                    self.cache_bypass_cookies,
                    self.cache_bypass_query,
                ) = server_cache_state.clone();

                let tuning = self.cache_tuning.clone();
                for d in item.block.iter().flatten() {
                    if d.name.starts_with("proxy_cache_") || d.name == "proxy_no_cache" {
                        self.apply_cache_tuning(d);
                    }
                }
                if let Some(route) = self.convert_location(item, server_root.as_deref()) {
                    vhost.routes.push(route);
                }
                self.cache_tuning = tuning;
            }
        }

        if let Some(route) = certbot_redirect {
            vhost.routes.push(route);
        } else if let Some(item) = server_return {
            if let Some(mut route) = self.convert_return(item) {
                route.path_prefix = "/".to_string();
                route.match_type = RouteMatchType::PrefixLiteral;
                vhost.routes.push(route);
            }
        }

        if vhost.routes.is_empty() {
            if let Some(root) = &server_root {
                vhost.routes.push(RouteRule {
                    id: self.next_route_id(),
                    path_prefix: "/".to_string(),
                    match_type: RouteMatchType::PrefixLiteral,
                    target_type: RouteTargetType::StaticFiles,
                    static_root: Some(root.clone()),
                    websocket_enabled: false,
                    ..Default::default()
                });
            }
        }

        if let Some(on) = server_gzip {
            for r in &mut vhost.routes {
                r.compression.get_or_insert(on);
            }
        }

        self.config.vhosts.push(vhost);
    }

    fn apply_listen(&mut self, d: &Directive, vhost: &mut VirtualHost) -> bool {
        if let Some(first) = d.arg(0) {
            if let Some(port) = parse_listen_port(first) {
                vhost.listen_port = port;
            }
        }
        let mut saw_ssl = false;
        for arg in &d.args {
            match arg.as_str() {
                "ssl" => saw_ssl = true,
                "proxy_protocol" => {
                    self.config.http.proxy_protocol = true;
                    self.report.note(
                        NoteLevel::Converted,
                        &self.file,
                        d.line,
                        "listen proxy_protocol",
                        &d.source(),
                        "converted to http.proxy_protocol (applies to every \
                         HTTP port of Ferrix)",
                    );
                }
                "quic" | "http3" => self.report.unsupported(
                    &self.file,
                    d.line,
                    "listen quic",
                    &d.source(),
                    "not converted: build Ferrix with `--features http3` and \
                     add http3 to http.protocols",
                ),
                "udp" => self.report.unsupported(
                    &self.file,
                    d.line,
                    "listen udp",
                    &d.source(),
                    "UDP is only available in streams",
                ),
                "http2" => self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    d.line,
                    "listen http2",
                    &d.source(),
                    "HTTP/2 turns on by itself over ALPN whenever TLS is \
                     configured — this flag isn't needed",
                ),
                _ => {}
            }
        }
        saw_ssl
    }

    fn try_convert_certbot_https_redirect(
        &mut self,
        if_directive: &Directive,
    ) -> Option<RouteRule> {
        if if_directive.args.len() != 3
            || if_directive.args[0] != "($host"
            || if_directive.args[1] != "="
        {
            return None;
        }

        let block = if_directive.block.as_ref()?;
        let [inner] = block.as_slice() else {
            return None;
        };
        if inner.name != "return" {
            return None;
        }

        let mut route = self.convert_return(inner)?;
        self.report.note(
            NoteLevel::Converted,
            &self.file,
            if_directive.line,
            "if",
            &if_directive.source(),
            "simplified condition: this server already answers only for this \
             host, so the redirect becomes unconditional — the fallback 'return \
             404' is no longer needed",
        );
        route.path_prefix = "/".to_string();
        route.match_type = RouteMatchType::PrefixLiteral;
        Some(route)
    }

    fn apply_tls_setting(&mut self, d: &Directive) {
        let tls = &mut self.config.http.tls;
        match d.name.as_str() {
            "ssl_protocols" => {
                let kept: Vec<String> = d
                    .args
                    .iter()
                    .filter(|a| crate::tls::settings::protocol_version(a).is_some())
                    .cloned()
                    .collect();
                if kept.is_empty() {
                    return self.note_unsupported(d);
                }
                tls.protocols = kept;
                self.converted(
                    d,
                    "converted to http.tls.protocols (only TLSv1.2 and TLSv1.3 exist)",
                );
            }
            "ssl_ciphers" => {
                let mut kept: Vec<String> = Vec::new();
                for c in d.arg(0).unwrap_or("").split(':') {
                    if let Some(name) = crate::tls::settings::canonical_cipher(c) {
                        if !kept.iter().any(|k| k == name) {
                            kept.push(name.to_string());
                        }
                    }
                }
                if kept.is_empty() {
                    return self.converted(
                        d,
                        "no cipher in the list exists in Ferrix; the default \
                         ciphers (modern AEAD) are kept",
                    );
                }
                tls.ciphers = kept;
                self.converted(
                    d,
                    "converted to http.tls.ciphers (only the supported AEAD ciphers)",
                );
            }
            "ssl_session_tickets" => {
                tls.session_tickets = d.arg(0) != Some("off");
                self.converted(d, "converted to http.tls.session_tickets");
            }
            "ssl_session_ticket_key" => {
                tls.session_ticket_key = d.arg(0).map(String::from);
                self.converted(d, "converted to http.tls.session_ticket_key");
            }
            _ => {
                tls.early_data = d.arg(0) == Some("on");
                self.converted(
                    d,
                    "converted to http.tls.early_data (0-RTT over HTTP/3 only)",
                );
            }
        }
    }

    fn convert_error_log(&mut self, d: &Directive) {
        let Some(dest) = d.arg(0) else {
            return self.note_unsupported(d);
        };
        let target = if dest == "stderr" {
            crate::config::LogTarget::Stderr
        } else if dest == "/dev/null" {
            crate::config::LogTarget::Off
        } else if dest.starts_with("syslog:") {
            syslog_target(dest)
        } else if dest.starts_with("memory:") {
            return self.converted(
                d,
                "Ferrix already keeps recent events in memory (/api/logs)",
            );
        } else {
            crate::config::LogTarget::File {
                path: dest.to_string(),
                max_bytes: 0,
                keep: 0,
            }
        };
        let err = &mut self.config.logging.error;
        if let Some(level) = d.arg(1) {
            let level = match level {
                "crit" | "alert" | "emerg" => "error",
                "notice" => "info",
                l => l,
            };
            err.level = Some(level.to_string());
        }
        let targets = err.targets.get_or_insert_with(Vec::new);
        if !targets.contains(&target) {
            targets.push(target);
        }
        self.converted(d, "converted to logging.error");
    }

    fn apply_access_log(&mut self, d: &Directive, route: &mut RouteRule) {
        if d.arg(0) == Some("off") {
            route.access_log = false;
            self.report.note(
                NoteLevel::Converted,
                &self.file,
                d.line,
                "access_log",
                &d.source(),
                "this route no longer shows up in the log buffer or the live \
                 stream — the aggregate metrics (RPS, status counts) still \
                 count it",
            );
        } else {
            self.report.unsupported(
                &self.file,
                d.line,
                "access_log",
                &d.source(),
                "not converted here; set the log file and format in \
                 http.access_log or logging.access",
            );
        }
    }

    fn apply_expires(&mut self, d: &Directive, route: &mut RouteRule) {
        let Some(value) = d.arg(0) else { return };

        if value == "off" {
            return;
        }

        let computed = if value == "-1" || value == "epoch" {
            "no-cache".to_string()
        } else if let Some(ms) = parse_time_ms(value) {
            format!("max-age={}", ms / 1000)
        } else {
            self.report.unsupported(
                &self.file,
                d.line,
                "expires",
                &d.source(),
                format!(
                    "couldn't understand the value '{}' (known: 'off', '-1', \
                     'epoch' and durations such as '7d')",
                    value
                ),
            );
            return;
        };

        match route.add_headers.get("Cache-Control").cloned() {
            None => {
                route
                    .add_headers
                    .insert("Cache-Control".to_string(), computed);
                self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    d.line,
                    "expires",
                    &d.source(),
                    "converted to add_header Cache-Control",
                );
            }
            Some(existing) => {
                let lower = existing.to_ascii_lowercase();
                if lower.contains("max-age")
                    || lower.contains("no-cache")
                    || lower.contains("no-store")
                {
                    self.report.partial(
                        &self.file,
                        d.line,
                        "expires",
                        &d.source(),
                        format!(
                            "this route already has 'add_header Cache-Control: \
                             {}'; expires was ignored so that two Cache-Control \
                             headers aren't sent (the original nginx would send \
                             both, and the client picks which one to obey)",
                            existing
                        ),
                    );
                } else {
                    let merged = format!("{}, {}", existing, computed);
                    route
                        .add_headers
                        .insert("Cache-Control".to_string(), merged);
                    self.report.note(
                        NoteLevel::Converted,
                        &self.file,
                        d.line,
                        "expires",
                        &d.source(),
                        "merged into the existing add_header Cache-Control, \
                         which had no duration of its own",
                    );
                }
            }
        }
    }

    fn apply_add_header(
        &mut self,
        item: &Directive,
        target: &mut HashMap<String, String>,
        always_target: &mut HashMap<String, String>,
    ) {
        let target = if item.arg(2) == Some("always") {
            always_target
        } else {
            target
        };
        let (Some(k), Some(v)) = (item.arg(0), item.arg(1)) else {
            return;
        };
        if k.eq_ignore_ascii_case("x-cache-status") && v == "$upstream_cache_status" {
            self.report.note(
                NoteLevel::Converted,
                &self.file,
                item.line,
                "add_header",
                &item.source(),
                "Ferrix already sends X-Cache-Status (HIT/MISS) by itself on \
                 every cached route; this add_header doesn't need to be \
                 repeated",
            );
            return;
        }
        target.insert(k.to_string(), v.to_string());
    }

    fn finalize_cache_scope(
        &mut self,
        zone_item: Option<&Directive>,
        valid_items: &[&Directive],
        bypass_items: &[&Directive],
    ) {
        if let Some(item) = zone_item {
            self.cache_enabled = item.arg(0).is_some_and(|z| z != "off");
            if self.cache_enabled {
                self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    item.line,
                    "proxy_cache",
                    &item.source(),
                    "in-memory cache turned on from here — Ferrix uses a single \
                     table shared by all routes, without zones or disk",
                );
            }
        }

        if let Some(chosen) = valid_items
            .iter()
            .find(|it| it.args.iter().any(|a| a == "200"))
            .or_else(|| {
                valid_items
                    .iter()
                    .find(|it| it.args.iter().any(|a| a == "any"))
            })
            .or_else(|| valid_items.first())
        {
            match chosen.args.last().and_then(|s| parse_time_ms(s)) {
                Some(ms) => self.cache_valid_secs = (ms / 1000).max(1),
                None => self.report.partial(
                    &self.file,
                    chosen.line,
                    "proxy_cache_valid",
                    &chosen.source(),
                    format!(
                        "couldn't understand the duration; using Ferrix's default of {}s",
                        self.cache_valid_secs
                    ),
                ),
            }
            let mut by_status = HashMap::new();
            for item in valid_items {
                let Some(ms) = item.args.last().and_then(|v| parse_time_ms(v)) else {
                    continue;
                };
                let codes = &item.args[..item.args.len().saturating_sub(1)];
                let codes: Vec<String> = if codes.is_empty() {
                    vec!["200".into(), "301".into(), "302".into()]
                } else {
                    codes.to_vec()
                };
                for c in codes {
                    by_status.insert(c, (ms / 1000).max(1));
                }
            }
            self.cache_tuning.valid_by_status = by_status;
        }

        if !bypass_items.is_empty() {
            let mut headers = Vec::new();
            let mut cookies = Vec::new();
            let mut query = Vec::new();
            for item in bypass_items {
                let mut all_recognized = true;
                for arg in &item.args {
                    if let Some(name) = arg.strip_prefix("$http_") {
                        headers.push(name.replace('_', "-"));
                    } else if let Some(name) = arg.strip_prefix("$cookie_") {
                        cookies.push(name.to_string());
                    } else if let Some(name) = arg.strip_prefix("$arg_") {
                        query.push(name.to_string());
                    } else {
                        all_recognized = false;
                        self.cache_tuning.bypass.push(arg.clone());
                    }
                }
                let _ = all_recognized;
            }
            self.cache_bypass_headers = headers;
            self.cache_bypass_cookies = cookies;
            self.cache_bypass_query = query;
        }

        if !self.cache_enabled {
            for item in valid_items {
                self.report.unsupported(
                    &self.file,
                    item.line,
                    "proxy_cache_valid",
                    &item.source(),
                    "without an active 'proxy_cache' (here or in http/server), \
                     there is no cache to validate",
                );
            }
            for item in bypass_items {
                self.report.unsupported(
                    &self.file,
                    item.line,
                    "proxy_cache_bypass",
                    &item.source(),
                    "without an active 'proxy_cache' (here or in http/server), \
                     there is no cache to bypass",
                );
            }
        }
    }

    fn effective_cache_config(&self) -> Option<CacheConfig> {
        self.cache_enabled.then(|| CacheConfig {
            valid_secs: self.cache_valid_secs,
            bypass_headers: self.cache_bypass_headers.clone(),
            bypass_cookies: self.cache_bypass_cookies.clone(),
            bypass_query_params: self.cache_bypass_query.clone(),
            ignore_headers: self.cache_tuning.ignore_headers.clone(),
            key: self.cache_tuning.key.clone(),
            valid_by_status: self.cache_tuning.valid_by_status.clone(),
            methods: self.cache_tuning.methods.clone(),
            min_uses: self.cache_tuning.min_uses,
            no_cache: self.cache_tuning.no_cache.clone(),
            bypass: self.cache_tuning.bypass.clone(),
            max_body_bytes: self.cache_tuning.max_body_bytes,
            use_stale: self.cache_tuning.use_stale.clone(),
            stale_keep_secs: self.cache_tuning.stale_keep_secs,
            lock: self.cache_tuning.lock,
            lock_timeout_ms: self.cache_tuning.lock_timeout_ms,
            revalidate: self.cache_tuning.revalidate,
            background_update: self.cache_tuning.background_update,
        })
    }

    fn apply_cache_tuning(&mut self, d: &Directive) -> bool {
        let on = d.arg(0) == Some("on");
        let t = &mut self.cache_tuning;
        match d.name.as_str() {
            "proxy_cache_use_stale" => {
                t.use_stale = d.args.iter().filter(|a| *a != "off").cloned().collect()
            }
            "proxy_cache_lock" => t.lock = on,
            "proxy_cache_lock_timeout" => t.lock_timeout_ms = d.arg(0).and_then(parse_time_ms),
            "proxy_cache_revalidate" => t.revalidate = on,
            "proxy_cache_background_update" => t.background_update = on,
            "proxy_cache_key" => t.key = d.arg(0).map(String::from),
            "proxy_cache_methods" => {
                t.methods = d.args.iter().map(|m| m.to_ascii_uppercase()).collect()
            }
            "proxy_cache_min_uses" => {
                t.min_uses = d.arg(0).and_then(|v| v.parse().ok()).unwrap_or(1)
            }
            "proxy_no_cache" => t.no_cache.extend(d.args.iter().cloned()),
            "proxy_cache_max_range_offset"
            | "proxy_cache_convert_head"
            | "proxy_cache_lock_age" => {}
            _ => return false,
        }
        self.converted(d, "converted to an option of the route's cache");
        true
    }

    fn convert_location(&mut self, d: &Directive, server_root: Option<&str>) -> Option<RouteRule> {
        let (match_type, pattern) = parse_location_args(&d.args)?;

        let match_type = if pattern.starts_with('@') {
            RouteMatchType::Named
        } else {
            match_type
        };

        let mut route = RouteRule {
            id: self.next_route_id(),
            path_prefix: pattern,
            match_type,
            websocket_enabled: false,
            ..Default::default()
        };

        let Some(block) = &d.block else {
            route.target_type = RouteTargetType::StaticFiles;
            route.static_root = server_root.map(|s| s.to_string());
            return route.static_root.is_some().then_some(route);
        };

        let mut upstream_tls = crate::config::UpstreamTlsConfig::default();
        let mut upstream_verify: Option<bool> = None;
        let mut has_target = false;
        let mut auth_realm: Option<String> = None;

        let mut expires: Option<&Directive> = None;

        let mut cache_zone: Option<&Directive> = None;

        let mut cache_valid: Vec<&Directive> = Vec::new();
        let mut cache_bypass: Vec<&Directive> = Vec::new();

        for item in block {
            match item.name.as_str() {
                "proxy_pass" => {
                    if self.apply_proxy_pass(item, &mut route) {
                        has_target = true;
                    }
                }
                "auth_request" => match item.arg(0) {
                    Some("off") => route.auth_request = None,
                    Some(path) => match self.internal_locations.get(path) {
                        Some(url) => {
                            route.auth_request = Some(crate::config::AuthRequestConfig {
                                url: url.clone(),
                                ..Default::default()
                            });
                            self.converted(item, "converted to route.auth_request");
                        }
                        None => self.report.unsupported(
                            &self.file,
                            item.line,
                            "auth_request",
                            &item.source(),
                            "the authentication location has no proxy_pass that \
                             Ferrix can follow",
                        ),
                    },
                    None => self.note_unsupported(item),
                },
                "auth_request_set" => {
                    if let Some(h) = item.arg(1).and_then(|v| v.strip_prefix("$upstream_http_")) {
                        route
                            .auth_request
                            .get_or_insert_with(Default::default)
                            .set_headers
                            .push(h.replace('_', "-"));
                    }
                }
                "mirror" => match item.arg(0) {
                    Some("off") | None => {}
                    Some(path) => match self.internal_locations.get(path) {
                        Some(url) => {
                            let base = url
                                .split('$')
                                .next()
                                .unwrap_or(url)
                                .trim_end_matches('/')
                                .to_string();
                            route.mirror.push(base);
                            self.converted(item, "converted to route.mirror");
                        }
                        None => self.report.unsupported(
                            &self.file,
                            item.line,
                            "mirror",
                            &item.source(),
                            "the mirror location has no proxy_pass that Ferrix can follow",
                        ),
                    },
                },
                "mirror_request_body" => route.mirror_request_body = item.arg(0) != Some("off"),
                "limit_rate" | "limit_rate_after" => {
                    if let Some(v) = item.arg(0).and_then(parse_size) {
                        if item.name == "limit_rate" {
                            route.limit_rate = v;
                        } else {
                            route.limit_rate_after = v;
                        }
                    }
                }
                "proxy_cache_use_stale"
                | "proxy_cache_lock"
                | "proxy_cache_lock_timeout"
                | "proxy_cache_revalidate"
                | "proxy_cache_background_update"
                | "proxy_cache_key"
                | "proxy_cache_methods"
                | "proxy_cache_min_uses"
                | "proxy_no_cache"
                | "proxy_cache_max_range_offset"
                | "proxy_cache_convert_head"
                | "proxy_cache_lock_age" => {}
                "proxy_ssl_certificate" => upstream_tls.client_cert = item.arg(0).map(String::from),
                "proxy_ssl_certificate_key" => {
                    upstream_tls.client_key = item.arg(0).map(String::from)
                }
                "proxy_ssl_trusted_certificate" => {
                    upstream_tls.trusted_ca = item.arg(0).map(String::from)
                }
                "proxy_ssl_name" => upstream_tls.server_name = item.arg(0).map(String::from),
                "proxy_ssl_crl" => upstream_tls.crl = item.arg(0).map(String::from),
                "proxy_ssl_verify" => upstream_verify = Some(item.arg(0) == Some("on")),
                "proxy_ssl_server_name" | "proxy_ssl_session_reuse" | "proxy_ssl_protocols" => {}
                "internal" => route.internal = true,
                "error_page" => match parse_error_redirect(item).or_else(|| {
                    let target = item.args.last()?;
                    let codes: Vec<u16> = item.args.iter().filter_map(|a| a.parse().ok()).collect();
                    (!codes.is_empty()).then(|| crate::config::ErrorRedirect {
                        codes,
                        target: target.clone(),
                        status: Some(String::new()),
                    })
                }) {
                    Some(rule) => route.error_redirects.push(rule),
                    None => self.note_unsupported(item),
                },
                "proxy_hide_header" => route
                    .proxy_hide_headers
                    .extend(item.arg(0).map(String::from)),
                "proxy_pass_header" => route
                    .proxy_pass_headers
                    .extend(item.arg(0).map(String::from)),
                "proxy_method" => route.proxy_method = item.arg(0).map(String::from),
                "proxy_set_body" => route.proxy_set_body = item.arg(0).map(String::from),
                "proxy_pass_request_headers" => {
                    route.proxy_pass_request_headers = item.arg(0) != Some("off")
                }
                "proxy_pass_request_body" => {
                    route.proxy_pass_request_body = item.arg(0) != Some("off")
                }
                "proxy_ignore_headers" => {
                    self.cache_tuning.ignore_headers = item.args.clone();
                    if let Some(c) = route.cache.as_mut() {
                        c.ignore_headers = item.args.clone();
                    }
                }
                "proxy_intercept_errors" => {
                    route.proxy_intercept_errors = item.arg(0) == Some("on")
                }
                "limit_except" => {
                    let allow = item
                        .block
                        .iter()
                        .flatten()
                        .filter(|d| d.name == "allow")
                        .filter_map(|d| d.arg(0).map(String::from))
                        .collect();
                    for d in item.block.iter().flatten() {
                        if !matches!(d.name.as_str(), "allow" | "deny") {
                            self.note_unsupported(d);
                        }
                    }
                    route.limit_except = Some(crate::config::LimitExceptConfig {
                        methods: item.args.iter().map(|m| m.to_ascii_uppercase()).collect(),
                        allow,
                    });
                    self.converted(
                        item,
                        "converted to route.limit_except (other methods get 403)",
                    );
                }
                "proxy_redirect" => match (item.arg(0), item.arg(1)) {
                    (Some("off"), _) => route.proxy_redirect.clear(),
                    (Some("default"), _) => {
                        route.proxy_redirect.push(["default".into(), String::new()])
                    }
                    (Some(from), Some(to)) => route.proxy_redirect.push([from.into(), to.into()]),
                    _ => self.note_unsupported(item),
                },
                "proxy_cookie_path" | "proxy_cookie_domain" => match (item.arg(0), item.arg(1)) {
                    (Some("off"), _) => {}
                    (Some(from), Some(to)) => {
                        let list = if item.name == "proxy_cookie_path" {
                            &mut route.proxy_cookie_path
                        } else {
                            &mut route.proxy_cookie_domain
                        };
                        list.push([from.into(), to.into()]);
                    }
                    _ => self.note_unsupported(item),
                },
                "proxy_cookie_flags" => {
                    if let Some(name) = item.arg(0).filter(|n| *n != "off") {
                        route
                            .proxy_cookie_flags
                            .push([name.into(), item.args[1..].join(" ")]);
                    }
                }
                "fastcgi_pass" | "scgi_pass" | "uwsgi_pass" => {
                    use crate::config::CgiProtocol;
                    let protocol = match item.name.as_str() {
                        "scgi_pass" => CgiProtocol::Scgi,
                        "uwsgi_pass" => CgiProtocol::Uwsgi,
                        _ => CgiProtocol::Fastcgi,
                    };
                    let pass = item
                        .arg(0)
                        .unwrap_or("")
                        .trim_start_matches("uwsgi://")
                        .to_string();
                    let c = route.cgi.get_or_insert_with(Default::default);
                    c.protocol = protocol;
                    c.pass = pass;
                    has_target = true;
                    self.converted(item, "converted to target_type: cgi");
                }
                "fastcgi_param" | "scgi_param" | "uwsgi_param" => {
                    if let (Some(k), Some(v)) = (item.arg(0), item.arg(1)) {
                        route
                            .cgi
                            .get_or_insert_with(Default::default)
                            .params
                            .insert(k.to_string(), v.to_string());
                    }
                }
                "fastcgi_index" => {
                    route.cgi.get_or_insert_with(Default::default).index =
                        item.arg(0).map(String::from);
                }
                "image_filter" => {
                    use crate::config::ImageOp;
                    let f = route.image_filter.get_or_insert_with(Default::default);
                    let dim = |s: Option<&str>| s.and_then(|v| v.parse().ok()).unwrap_or(0);
                    match item.arg(0) {
                        Some("test") => f.op = ImageOp::Test,
                        Some("size") => f.op = ImageOp::Size,
                        Some("resize") => {
                            f.op = ImageOp::Resize;
                            f.width = dim(item.arg(1));
                            f.height = dim(item.arg(2));
                        }
                        Some("crop") => {
                            f.op = ImageOp::Crop;
                            f.width = dim(item.arg(1));
                            f.height = dim(item.arg(2));
                        }
                        Some("rotate") => {
                            if f.op == ImageOp::Resize && f.width == 0 && f.height == 0 {
                                f.op = ImageOp::Rotate;
                            }
                            f.rotate = dim(item.arg(1)) as u16;
                        }
                        _ => {}
                    }
                    self.converted(
                        item,
                        "converted to route.image_filter (needs the image-filter feature)",
                    );
                }
                "image_filter_jpeg_quality" => {
                    if let Some(q) = item.arg(0).and_then(|v| v.parse().ok()) {
                        route
                            .image_filter
                            .get_or_insert_with(Default::default)
                            .jpeg_quality = q;
                    }
                }
                "image_filter_buffer" => {
                    if let Some(b) = item.arg(0).and_then(parse_size) {
                        route
                            .image_filter
                            .get_or_insert_with(Default::default)
                            .buffer_bytes = b;
                    }
                }
                "ssi" => route.ssi = item.arg(0) == Some("on"),
                "ssi_silent_errors" => route.ssi_silent_errors = item.arg(0) == Some("on"),
                "ssi_last_modified" => route.ssi_last_modified = item.arg(0) == Some("on"),
                "autoindex_format" => {
                    use crate::config::AutoindexFormat;
                    route.autoindex_format = match item.arg(0) {
                        Some("json") | Some("jsonp") => AutoindexFormat::Json,
                        Some("xml") => AutoindexFormat::Xml,
                        _ => AutoindexFormat::Html,
                    };
                }
                "autoindex_exact_size" => route.autoindex_exact_size = item.arg(0) != Some("off"),
                "autoindex_localtime" => route.autoindex_localtime = item.arg(0) == Some("on"),
                "disable_symlinks" => {
                    route.disable_symlinks = item.arg(0).is_some_and(|v| v != "off");
                    self.converted(item, "converted to disable_symlinks: true");
                }
                "proxy_store" => match item.arg(0) {
                    Some("off") | None => {}
                    Some("on") => route.proxy_store = route.static_root.clone(),
                    Some(path) if !path.contains('$') => route.proxy_store = Some(path.to_string()),
                    Some(_) => self.note_unsupported(item),
                },
                "auth_delay" => {
                    let ms = item.arg(0).and_then(parse_time_ms).unwrap_or(0);
                    match route.basic_auth.as_mut() {
                        Some(b) => b.delay_ms = ms,
                        None => self.note_unsupported(item),
                    }
                }
                "limit_req_dry_run" => {
                    if let Some(r) = route.rate_limit.as_mut() {
                        r.dry_run = item.arg(0) == Some("on");
                    }
                }
                "limit_conn_dry_run" => {
                    if let Some(r) = route.limit_conn.as_mut() {
                        r.dry_run = item.arg(0) == Some("on");
                    }
                }
                "image_filter_sharpen" => {
                    route
                        .image_filter
                        .get_or_insert_with(Default::default)
                        .sharpen = item.arg(0).and_then(|v| v.parse().ok()).unwrap_or(0);
                }
                "image_filter_transparency" => {
                    route
                        .image_filter
                        .get_or_insert_with(Default::default)
                        .transparency = item.arg(0) != Some("off");
                }
                "ssi_types" => route.ssi_types = item.args.clone(),
                "empty_gif" => {
                    route.empty_gif = true;
                    route.target_type = RouteTargetType::Return;
                    route.redirect_code = Some(200);
                    has_target = true;
                }
                "random_index" => route.random_index = item.arg(0) == Some("on"),
                "userid" => {
                    if item.arg(0) == Some("on") {
                        route.userid.get_or_insert_with(Default::default);
                    } else {
                        route.userid = None;
                    }
                }
                "userid_name" | "userid_domain" | "userid_path" | "userid_expires"
                | "userid_flags" => {
                    let u = route.userid.get_or_insert_with(Default::default);
                    let v = item.args.join(" ");
                    match item.name.as_str() {
                        "userid_name" => u.name = Some(v),
                        "userid_domain" => u.domain = Some(v).filter(|d| d != "none"),
                        "userid_path" => u.path = Some(v),
                        "userid_flags" => u.flags = Some(v).filter(|f| f != "off"),
                        _ => {
                            u.expires_secs = match v.as_str() {
                                "max" => Some(10 * 365 * 86_400),
                                "off" => None,
                                t => parse_time_ms(t).map(|ms| ms / 1000),
                            }
                        }
                    }
                }
                "userid_service" | "userid_p3p" | "userid_mark" => {}
                "add_before_body" => route.add_before_body = item.arg(0).map(String::from),
                "add_after_body" => route.add_after_body = item.arg(0).map(String::from),
                "addition_types" => route.addition_types = item.args.clone(),
                "gunzip" => route.gunzip = item.arg(0) == Some("on"),
                "charset" => route.charset = item.arg(0).filter(|c| *c != "off").map(String::from),
                "source_charset" => route.source_charset = item.arg(0).map(String::from),
                "override_charset" => route.override_charset = item.arg(0) == Some("on"),
                "charset_types" => route.charset_types = item.args.clone(),
                "charset_map" => self.report.unsupported(
                    &self.file,
                    item.line,
                    "charset_map",
                    &item.source(),
                    "Ferrix uses the standard WHATWG tables (encoding_rs); \
                     custom maps don't exist",
                ),
                "memcached_pass" => {
                    let m = route.memcached.get_or_insert_with(Default::default);
                    m.pass = item.arg(0).unwrap_or("").to_string();
                    route.target_type = RouteTargetType::Memcached;
                    has_target = true;
                    self.converted(item, "converted to target_type: memcached (miss = 404)");
                }
                "memcached_gzip_flag" => {
                    route
                        .memcached
                        .get_or_insert_with(Default::default)
                        .gzip_flag = item.arg(0).and_then(|v| v.parse().ok());
                }
                "memcached_connect_timeout" | "memcached_read_timeout" => {
                    let v = item.arg(0).and_then(parse_time_ms);
                    if item.name == "memcached_connect_timeout" {
                        route.proxy_connect_timeout_ms = v;
                    } else {
                        route.proxy_read_timeout_ms = v;
                    }
                }
                "memcached_buffer_size"
                | "memcached_send_timeout"
                | "memcached_bind"
                | "memcached_socket_keepalive" => {}
                "tunnel_pass" => {
                    route.tunnel.get_or_insert_with(Default::default).pass =
                        item.arg(0).map(String::from);
                    route.target_type = RouteTargetType::Return;
                    route.redirect_code = Some(405);
                    has_target = true;
                    self.converted(
                        item,
                        "converted to route.tunnel (CONNECT); other methods get 405",
                    );
                }
                "tunnel_connect_timeout" => {
                    route.proxy_connect_timeout_ms = item.arg(0).and_then(parse_time_ms)
                }
                "tunnel_read_timeout" => {
                    route
                        .tunnel
                        .get_or_insert_with(Default::default)
                        .idle_timeout_ms = item.arg(0).and_then(parse_time_ms)
                }
                "tunnel_send_timeout"
                | "tunnel_buffer_size"
                | "tunnel_bind"
                | "tunnel_socket_keepalive"
                | "tunnel_next_upstream"
                | "tunnel_next_upstream_tries"
                | "tunnel_next_upstream_timeout" => {}
                "flv" => {
                    route.flv = true;
                    self.converted(item, "converted to route.flv");
                }
                "dav_methods" => {
                    let methods: Vec<String> = item
                        .args
                        .iter()
                        .filter(|a| *a != "off")
                        .map(|a| a.to_ascii_uppercase())
                        .collect();
                    if !methods.is_empty() {
                        route.dav.get_or_insert_with(Default::default).methods = methods;
                    }
                }
                "create_full_put_path" => {
                    route
                        .dav
                        .get_or_insert_with(Default::default)
                        .create_full_put_path = item.arg(0) == Some("on");
                }
                "dav_access" => {
                    let mut mode = 0u32;
                    for a in &item.args {
                        let (who, perm) = a.split_once(':').unwrap_or(("", ""));
                        let bits = perm.chars().fold(0, |b, c| match c {
                            'r' => b | 4,
                            'w' => b | 2,
                            _ => b,
                        });
                        mode |= match who {
                            "user" => bits << 6,
                            "group" => bits << 3,
                            "all" => bits | (bits << 3),
                            _ => 0,
                        };
                    }
                    route.dav.get_or_insert_with(Default::default).access = Some(mode);
                }
                "fastcgi_split_path_info" => self.converted(
                    item,
                    "Ferrix splits SCRIPT_NAME/PATH_INFO at .php/, .py/ and .cgi/",
                ),
                "grpc_pass" => {
                    let raw = item.arg(0).unwrap_or("");
                    let tls = raw.starts_with("grpcs://");
                    let as_http = format!(
                        "{}{}",
                        if tls { "https://" } else { "http://" },
                        raw.trim_start_matches("grpcs://")
                            .trim_start_matches("grpc://")
                    );
                    let mut d = item.clone();
                    d.args = vec![as_http];
                    if self.apply_proxy_pass(&d, &mut route) {
                        route.grpc = true;
                        route.websocket_enabled = false;
                        if tls {
                            if let Some(up) = route
                                .upstream_name
                                .as_ref()
                                .and_then(|n| self.config.upstreams.get_mut(n))
                            {
                                for t in &mut up.targets {
                                    if let Some(r) = t.url.strip_prefix("http://") {
                                        t.url = format!("https://{r}");
                                    }
                                }
                            }
                        }
                        has_target = true;
                    }
                }
                "root" => {
                    route.target_type = RouteTargetType::StaticFiles;
                    route.static_root = item.arg(0).map(|s| s.to_string());
                    has_target = true;
                }
                "alias" => {
                    route.target_type = RouteTargetType::StaticFiles;
                    route.static_root = item.arg(0).map(|s| s.to_string());
                    route.strip_prefix = true;
                    has_target = true;
                }
                "try_files" => {
                    route.try_files = Some(item.args.join(" "));
                    if route.target_type != RouteTargetType::ProxyUpstream {
                        route.target_type = RouteTargetType::StaticFiles;
                    }
                }
                "if" => {
                    if let Some(c) = self.convert_if(item) {
                        route.conditions.push(c);
                    }
                }
                "rewrite" => {
                    if let Some(r) = self.convert_rewrite(item) {
                        route.rewrites.push(r);
                    }
                }
                "set" => {
                    if let (Some(k), Some(v)) = (item.arg(0), item.arg(1)) {
                        if k == "$memcached_key" {
                            route.memcached.get_or_insert_with(Default::default).key =
                                Some(v.to_string());
                        } else {
                            route.set.push((k.to_string(), v.to_string()));
                        }
                        self.converted(item, "converted to route.set");
                    }
                }
                "secure_link" => {
                    let a = item.arg(0).unwrap_or("");
                    let mut parts = a.split(',').map(|p| p.trim().trim_start_matches("$arg_"));
                    let sl = route.secure_link.get_or_insert_with(Default::default);
                    sl.hash_arg = parts.next().filter(|s| !s.is_empty()).map(String::from);
                    sl.expires_arg = parts.next().filter(|s| !s.is_empty()).map(String::from);
                }
                "secure_link_md5" => {
                    route.secure_link.get_or_insert_with(Default::default).md5 =
                        item.arg(0).unwrap_or("").to_string();
                }
                "sub_filter" => {
                    if let (Some(from), Some(to)) = (item.arg(0), item.arg(1)) {
                        route
                            .sub_filter
                            .get_or_insert_with(|| crate::config::SubFilterConfig {
                                once: true,
                                ..Default::default()
                            })
                            .replacements
                            .push([from.to_string(), to.to_string()]);
                    }
                }
                "sub_filter_once" => {
                    if let Some(sf) = route.sub_filter.as_mut() {
                        sf.once = item.arg(0) != Some("off");
                    }
                }
                "sub_filter_types" => {
                    if let Some(sf) = route.sub_filter.as_mut() {
                        sf.types = item.args.clone();
                    }
                }
                "valid_referers" => {
                    route.valid_referers = item.args.clone();
                }
                "autoindex" => {
                    route.autoindex = item.arg(0) == Some("on");
                }
                "return" => {
                    if let Some(r) = self.convert_return(item) {
                        route.target_type = r.target_type;
                        route.redirect_url = r.redirect_url;
                        route.redirect_code = r.redirect_code;
                        route.return_body = r.return_body;
                        has_target = true;
                    }
                }
                "proxy_set_header" => {
                    if let (Some(k), Some(v)) = (item.arg(0), item.arg(1)) {
                        let asks_upgrade = k.eq_ignore_ascii_case("upgrade") && !v.is_empty();
                        let connection_upgrades = k.eq_ignore_ascii_case("connection")
                            && v.to_ascii_lowercase().contains("upgrade");

                        if asks_upgrade || connection_upgrades {
                            route.websocket_enabled = true;
                        } else {
                            route.proxy_set_headers.insert(k.to_string(), v.to_string());
                        }
                    }
                }
                "add_header" => self.apply_add_header(
                    item,
                    &mut route.add_headers,
                    &mut route.add_headers_always,
                ),
                "allow" => {
                    if let Some(v) = item.arg(0) {
                        route.allowed_ips.push(v.to_string());
                    }
                }
                "deny" => {
                    if let Some(v) = item.arg(0) {
                        route.denied_ips.push(v.to_string());
                    }
                }
                "satisfy" => {
                    route.satisfy = if item.arg(0) == Some("any") {
                        Satisfy::Any
                    } else {
                        Satisfy::All
                    };
                }
                "auth_basic" => {
                    if item.arg(0) != Some("off") {
                        auth_realm = Some(item.arg(0).unwrap_or("Restrito").to_string());
                    }
                }
                "auth_basic_user_file" => {
                    route.basic_auth =
                        Some(self.placeholder_basic_auth(item, auth_realm.as_deref()));
                }
                "limit_req" => route.rate_limit = self.parse_limit_req(item),
                "limit_conn" => route.limit_conn = self.parse_limit_conn(item),
                "proxy_connect_timeout" => {
                    route.proxy_connect_timeout_ms = item.arg(0).and_then(parse_time_ms);
                }
                "proxy_read_timeout" => {
                    route.proxy_read_timeout_ms = item.arg(0).and_then(parse_time_ms);
                }
                "proxy_send_timeout" => {
                    route.proxy_send_timeout_ms = item.arg(0).and_then(parse_time_ms);
                }
                "proxy_next_upstream" => {
                    route.proxy_next_upstream = Some(self.parse_next_upstream(item));
                }
                "proxy_next_upstream_tries" => {
                    let cfg = route
                        .proxy_next_upstream
                        .get_or_insert_with(Default::default);
                    cfg.tries = item.arg(0).and_then(|v| v.parse().ok());
                }
                "proxy_next_upstream_timeout" => {
                    let cfg = route
                        .proxy_next_upstream
                        .get_or_insert_with(Default::default);
                    cfg.timeout_ms = item.arg(0).and_then(parse_time_ms);
                }
                "proxy_http_version" | "proxy_buffering" | "proxy_request_buffering" => {
                    self.report.note(
                        NoteLevel::Converted,
                        &self.file,
                        item.line,
                        &item.name,
                        &item.source(),
                        "Ferrix already uses HTTP/1.1 and streams the response",
                    );
                }
                "access_log" => self.apply_access_log(item, &mut route),
                "expires" => expires = Some(item),
                "proxy_cache" => cache_zone = Some(item),
                "proxy_cache_valid" => cache_valid.push(item),
                "proxy_cache_bypass" => cache_bypass.push(item),
                _ => self.note_unsupported(item),
            }
        }

        if upstream_tls != crate::config::UpstreamTlsConfig::default() || upstream_verify.is_some()
        {
            if let Some(up) = route
                .upstream_name
                .as_ref()
                .and_then(|n| self.config.upstreams.get_mut(n))
            {
                if let Some(v) = upstream_verify {
                    up.verify_tls = v;
                }
                if upstream_tls != crate::config::UpstreamTlsConfig::default() {
                    up.tls = Some(upstream_tls);
                }
                self.converted(d, "proxy_ssl_* converted to upstreams.<name>.tls");
            }
        }

        if route.cgi.as_ref().is_some_and(|c| !c.pass.is_empty()) {
            route.target_type = RouteTargetType::Cgi;
            if route.static_root.is_none() {
                route.static_root = server_root.map(|s| s.to_string());
            }
        } else if !has_target {
            if let Some(root) = server_root {
                route.target_type = RouteTargetType::StaticFiles;
                route.static_root = Some(root.to_string());
            } else if route.try_files.is_some() {
                self.report.unsupported(
                    &self.file,
                    d.line,
                    "location",
                    &d.source(),
                    "the location has try_files but no root; set the directory \
                     in the dashboard",
                );
                return None;
            } else {
                self.report.unsupported(
                    &self.file,
                    d.line,
                    "location",
                    &d.source(),
                    "the location has no proxy_pass, root, alias or return; \
                     nothing to migrate",
                );
                return None;
            }
        }

        if let Some(item) = expires {
            self.apply_expires(item, &mut route);
        }

        self.finalize_cache_scope(cache_zone, &cache_valid, &cache_bypass);
        route.cache = self.effective_cache_config();

        Some(route)
    }

    fn apply_proxy_pass(&mut self, d: &Directive, route: &mut RouteRule) -> bool {
        let Some(raw) = d.arg(0) else { return false };

        if let Some(var) = raw
            .strip_prefix("http://")
            .or_else(|| raw.strip_prefix("https://"))
            .filter(|v| {
                v.starts_with('$')
                    && v[1..]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        {
            route.target_type = RouteTargetType::ProxyUpstream;
            route.upstream_name = Some(var.to_string());
            self.converted(d, "upstream chosen at runtime by the variable");
            return true;
        }
        if raw.contains('$') {
            self.report.unsupported(
                &self.file,
                d.line,
                "proxy_pass",
                &d.source(),
                "the target is set by a variable at runtime; choose the \
                 upstream in the dashboard",
            );
            return false;
        }

        let without_scheme = raw
            .strip_prefix("http://")
            .or_else(|| raw.strip_prefix("https://"));
        let Some(rest) = without_scheme else {
            self.report.unsupported(
                &self.file,
                d.line,
                "proxy_pass",
                &d.source(),
                format!("unsupported scheme in '{}'; use http or https", raw),
            );
            return false;
        };

        route.strip_prefix = rest.contains('/');
        let host_part = rest.split('/').next().unwrap_or(rest);

        if let Some(path) = rest.strip_prefix(host_part) {
            if path.len() > 1 {
                self.report.partial(
                    &self.file,
                    d.line,
                    "proxy_pass",
                    &d.source(),
                    format!(
                        "the path '{}' of the target was dropped; Ferrix only \
                         replaces the prefix",
                        path
                    ),
                );
            }
        }

        route.target_type = RouteTargetType::ProxyUpstream;

        if self.config.upstreams.contains_key(host_part) {
            route.upstream_name = Some(host_part.to_string());
            return true;
        }

        let scheme = if raw.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let name = self.synthesize_upstream(host_part, scheme);
        route.upstream_name = Some(name);
        true
    }

    fn synthesize_upstream(&mut self, host: &str, scheme: &str) -> String {
        let base: String = host
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '_' })
            .collect();

        let mut name = format!("upstream_{}", base);
        if self.config.upstreams.contains_key(&name) {
            self.synthetic_upstreams += 1;
            name = format!("upstream_{}_{}", base, self.synthetic_upstreams);
        }

        self.config.upstreams.insert(
            name.clone(),
            UpstreamConfig {
                name: name.clone(),
                algorithm: LoadBalanceAlgorithm::RoundRobin,
                targets: vec![UpstreamTarget {
                    url: format!("{}://{}", scheme, host),
                    weight: 1,
                    max_fails: 3,
                    fail_timeout_secs: 10,
                    backup: false,
                    down: false,
                    max_conns: None,
                }],
                health_check: None,
                verify_tls: true,
                hash_key: None,
                host_header: Some(host.to_string()),
                sticky: None,
                tls: None,
            },
        );
        name
    }

    fn convert_return(&mut self, d: &Directive) -> Option<RouteRule> {
        let first = d.arg(0)?;

        if first.starts_with("http://") || first.starts_with("https://") {
            return Some(RouteRule {
                id: self.next_route_id(),
                target_type: RouteTargetType::Redirect,
                redirect_url: Some(first.to_string()),
                redirect_code: Some(302),
                ..Default::default()
            });
        }

        let code: u16 = first.parse().ok()?;
        let target = d.arg(1);

        if (300..400).contains(&code) {
            let Some(url) = target else {
                self.report.unsupported(
                    &self.file,
                    d.line,
                    "return",
                    &d.source(),
                    "redirect without a target URL",
                );
                return None;
            };
            if let Some(unknown) = first_unsupported_variable(url) {
                self.report.unsupported(
                    &self.file,
                    d.line,
                    "return",
                    &d.source(),
                    format!(
                        "the target uses the variable '{}', which Ferrix \
                         doesn't expand in a redirect",
                        unknown
                    ),
                );
                return None;
            }
            return Some(RouteRule {
                id: self.next_route_id(),
                target_type: RouteTargetType::Redirect,
                redirect_url: Some(url.to_string()),
                redirect_code: Some(code),
                ..Default::default()
            });
        }

        Some(RouteRule {
            id: self.next_route_id(),
            target_type: RouteTargetType::Return,
            redirect_code: Some(code),
            return_body: target.map(|t| t.to_string()),
            ..Default::default()
        })
    }

    fn parse_limit_req(&mut self, d: &Directive) -> Option<RateLimitConfig> {
        let mut zone = None;
        let mut burst = 0;
        let mut mode = RateLimitMode::Queue;
        let mut delay = None;

        for arg in &d.args {
            if let Some(v) = arg.strip_prefix("zone=") {
                zone = Some(v.split(':').next().unwrap_or(v).to_string());
            } else if let Some(v) = arg.strip_prefix("burst=") {
                burst = v.parse().unwrap_or(0);
            } else if arg == "nodelay" {
                mode = RateLimitMode::NoDelay;
            } else if let Some(v) = arg.strip_prefix("delay=") {
                mode = RateLimitMode::Delay;
                delay = v.parse().ok();
            }
        }

        let zone = zone?;
        let Some(&rate) = self.limit_req_zones.get(&zone) else {
            self.report.unsupported(
                &self.file,
                d.line,
                "limit_req",
                &d.source(),
                format!("zone '{}' was not declared in any limit_req_zone", zone),
            );
            return None;
        };

        Some(RateLimitConfig {
            requests_per_second: rate,
            burst,
            mode,
            delay,
            status: 429,
            retry_after: None,
            dry_run: false,
        })
    }

    fn parse_limit_conn(&mut self, d: &Directive) -> Option<LimitConnConfig> {
        let zone = d.arg(0)?;
        let max: u32 = d.arg(1)?.parse().ok()?;

        if !self.limit_conn_zones.contains(zone) {
            self.report.partial(
                &self.file,
                d.line,
                "limit_conn",
                &d.source(),
                format!(
                    "zone '{}' was not declared; the limit applies per client IP",
                    zone
                ),
            );
        }

        Some(LimitConnConfig {
            max_connections: max,
            status: 429,
            dry_run: false,
        })
    }

    fn parse_next_upstream(&mut self, d: &Directive) -> ProxyNextUpstreamConfig {
        let mut conditions = Vec::new();

        for arg in &d.args {
            match arg.as_str() {
                "off" => {
                    return ProxyNextUpstreamConfig {
                        conditions: Vec::new(),
                        tries: None,
                        timeout_ms: None,
                    }
                }
                "error" => conditions.push(NextUpstreamCondition::Error),
                "timeout" => conditions.push(NextUpstreamCondition::Timeout),
                "http_500" => conditions.push(NextUpstreamCondition::Http500),
                "http_502" => conditions.push(NextUpstreamCondition::Http502),
                "http_503" => conditions.push(NextUpstreamCondition::Http503),
                "http_504" => conditions.push(NextUpstreamCondition::Http504),
                "http_403" => conditions.push(NextUpstreamCondition::Http403),
                "http_404" => conditions.push(NextUpstreamCondition::Http404),
                other => self.report.partial(
                    &self.file,
                    d.line,
                    "proxy_next_upstream",
                    &d.source(),
                    format!(
                        "the condition '{}' doesn't exist in Ferrix and was ignored",
                        other
                    ),
                ),
            }
        }

        ProxyNextUpstreamConfig {
            conditions,
            tries: None,
            timeout_ms: None,
        }
    }

    fn placeholder_basic_auth(&mut self, d: &Directive, realm: Option<&str>) -> BasicAuthConfig {
        self.converted(
            d,
            "converted to basic_auth.user_file (bcrypt, apr1, SHA, SHA-crypt \
             and plain text; read again when it changes)",
        );
        BasicAuthConfig {
            user_file: d.arg(0).map(String::from),
            realm: realm.map(String::from),
            ..Default::default()
        }
    }

    fn next_route_id(&mut self) -> String {
        self.route_seq += 1;
        format!("route-{}", self.route_seq)
    }

    fn note_unsupported(&mut self, d: &Directive) {
        if d.name == "include" {
            if let Some(reason) = d.arg(0).and_then(safe_include_note) {
                self.report.note(
                    NoteLevel::Converted,
                    &self.file,
                    d.line,
                    "include",
                    &d.source(),
                    reason,
                );
                return;
            }
        }

        const RUSTLS_PERMANENT_DEFAULTS: [&str; 5] = [
            "ssl_prefer_server_ciphers",
            "ssl_ecdh_curve",
            "ssl_dhparam",
            "ssl_session_cache",
            "ssl_session_timeout",
        ];
        if RUSTLS_PERMANENT_DEFAULTS.contains(&d.name.as_str()) {
            self.report.ignored(
                &self.file,
                d.line,
                &d.name,
                &d.source(),
                reason_for(&d.name),
            );
            return;
        }
        self.report.unsupported(
            &self.file,
            d.line,
            &d.name,
            &d.source(),
            reason_for(&d.name),
        );
    }
}

fn parse_cpu_affinity(args: &[String]) -> crate::config::CpuAffinity {
    use crate::config::CpuAffinity;
    match args.first().map(String::as_str) {
        Some("auto") | None => CpuAffinity::Auto,
        Some(_) => {
            let cores: Vec<usize> = args
                .iter()
                .filter_map(|mask| mask.bytes().rev().position(|b| b == b'1'))
                .collect();
            if cores.is_empty() {
                CpuAffinity::Auto
            } else {
                CpuAffinity::Cores(cores)
            }
        }
    }
}

fn safe_include_note(pattern: &str) -> Option<&'static str> {
    if pattern.ends_with("mime.types") {
        Some("Ferrix detects MIME types automatically")
    } else if pattern.ends_with("options-ssl-nginx.conf") {
        Some(
            "this is Certbot's TLS snippet — rustls already applies safe \
             protocols and ciphers by default, without this setting",
        )
    } else {
        None
    }
}

fn reason_for(name: &str) -> String {
    let reason = match name {
        n if n.starts_with("gzip") || n.starts_with("brotli") => {
            "this compression variant has no equivalent; use http.compression"
        }
        "ssl_protocols"
        | "ssl_ciphers"
        | "ssl_prefer_server_ciphers"
        | "ssl_ecdh_curve"
        | "ssl_dhparam"
        | "ssl_session_cache"
        | "ssl_session_timeout"
        | "ssl_session_tickets" => {
            "rustls (Ferrix's TLS library) already picks safe protocols, \
             ciphers and parameters; what can be tuned by hand is in http.tls \
             (protocols, ciphers, session tickets)"
        }
        n if n.starts_with("ssl_client_certificate")
            || n.starts_with("ssl_verify_client")
            || n.starts_with("ssl_verify_depth")
            || n.starts_with("ssl_trusted_certificate")
            || n.starts_with("ssl_stapling")
            || n.starts_with("ssl_crl") =>
        {
            "not converted here; client certificates, CRLs and OCSP stapling \
             are set per virtual host in tls (verify_client, client_ca, crl, \
             ocsp_file)"
        }
        n if n.starts_with("ssl_") => "TLS setting without an equivalent in Ferrix",
        "http3" => {
            "not converted: build Ferrix with `--features http3` and add http3 to http.protocols"
        }
        n if n.starts_with("otel_") => "Ferrix has no OpenTelemetry tracing",
        n if n.starts_with("js_") => "Ferrix has no njs (JavaScript inside the server)",
        n if n.starts_with("modsecurity") => "Ferrix has no WAF",
        n if n.starts_with("open_file_cache") => "Ferrix keeps no file descriptor cache",

        "include" => {
            "not followed when pasting text on the screen; run 'ferrix import \
             --from file.conf' on the machine that has the files, which \
             resolves the includes automatically"
        }
        "stub_status" => "use /api/metrics and the Ferrix dashboard",
        "access_log" | "error_log" | "log_format" => {
            "Ferrix records requests in memory; see /api/logs and the Live Requests screen"
        }
        "resolver" => "Ferrix resolves backend names on each connection",
        "expires" => "use add_header Cache-Control for the same effect",
        "sendfile" | "tcp_nopush" | "tcp_nodelay" | "send_timeout" => {
            "delivery detail that Ferrix handles internally"
        }
        "default_type" => "Ferrix detects the file type automatically",
        "proxy_hide_header" | "proxy_ignore_headers" | "proxy_pass_request_body" => {
            "not converted here; set proxy_hide_headers, proxy_pass_headers or \
             proxy_pass_request_body on the route"
        }
        "limit_req_status" | "limit_conn_status" | "limit_req_log_level" => {
            "Ferrix answers 429; the importer can't set another code yet"
        }
        "client_body_buffer_size" | "large_client_header_buffers" => {
            "buffer tuning that Ferrix manages by itself"
        }
        _ => "no equivalent in Ferrix",
    };
    reason.to_string()
}

fn parse_location_args(args: &[String]) -> Option<(RouteMatchType, String)> {
    match args.len() {
        0 => None,
        1 => Some((RouteMatchType::PrefixLiteral, args[0].clone())),
        _ => {
            let modifier = args[0].as_str();
            let pattern = args[1].clone();
            let match_type = match modifier {
                "=" => RouteMatchType::Exact,
                "~" => RouteMatchType::Regex,
                "~*" => RouteMatchType::RegexCaseInsensitive,
                "^~" => RouteMatchType::PrefixPriority,
                _ => return Some((RouteMatchType::PrefixLiteral, args[0].clone())),
            };
            Some((match_type, pattern))
        }
    }
}

fn parse_listen_port(arg: &str) -> Option<u16> {
    if let Ok(port) = arg.parse::<u16>() {
        return Some(port);
    }
    arg.rsplit_once(':').and_then(|(_, p)| p.parse().ok())
}

const SUPPORTED_REDIRECT_VARIABLES: [&str; 3] = ["scheme", "host", "request_uri"];

fn first_unsupported_variable(target: &str) -> Option<String> {
    let mut rest = target;
    while let Some(dollar_at) = rest.find('$') {
        rest = &rest[dollar_at + 1..];
        let name_len = rest
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        let name = &rest[..name_len];
        if !SUPPORTED_REDIRECT_VARIABLES.contains(&name) {
            return Some(format!("${}", name));
        }
        rest = &rest[name_len..];
    }
    None
}

fn normalize_upstream_url(addr: &str) -> String {
    if addr.starts_with("http://") || addr.starts_with("https://") {
        addr.to_string()
    } else {
        format!("http://{}", addr)
    }
}

fn parse_error_redirect(d: &Directive) -> Option<crate::config::ErrorRedirect> {
    let target = d.args.last()?.clone();
    let mut codes = Vec::new();
    let mut status = None;
    for a in &d.args[..d.args.len() - 1] {
        if let Some(s) = a.strip_prefix('=') {
            status = Some(if s.is_empty() {
                "=".to_string()
            } else {
                s.to_string()
            });
        } else if let Ok(c) = a.parse::<u16>() {
            codes.push(c);
        }
    }
    let internal = status.is_some()
        || target.starts_with('@')
        || target.starts_with("http://")
        || target.starts_with("https://");
    (internal && !codes.is_empty()).then_some(crate::config::ErrorRedirect {
        codes,
        target,
        status: status.or(Some(String::new())),
    })
}

pub fn parse_time_ms(value: &str) -> Option<u64> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    let (number, unit) = split_number_unit(v);
    let n: f64 = number.parse().ok()?;

    let ms = match unit {
        "ms" => n,
        "s" | "" => n * 1000.0,
        "m" => n * 60_000.0,
        "h" => n * 3_600_000.0,
        "d" => n * 86_400_000.0,
        _ => return None,
    };
    Some(ms.round() as u64)
}

pub fn parse_size(value: &str) -> Option<u64> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    let (number, unit) = split_number_unit(v);
    let n: f64 = number.parse().ok()?;

    let bytes = match unit.to_ascii_lowercase().as_str() {
        "" => n,
        "k" => n * 1024.0,
        "m" => n * 1024.0 * 1024.0,
        "g" => n * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(bytes.round() as u64)
}

pub fn parse_rate_per_second(value: &str) -> Option<u32> {
    let v = value.trim();
    let (number, rest) = split_number_unit(v);
    let n: f64 = number.parse().ok()?;

    let per_second = match rest {
        "r/s" => n,

        "r/m" => (n / 60.0).max(1.0),
        _ => return None,
    };
    Some(per_second.round().max(1.0) as u32)
}

fn split_number_unit(v: &str) -> (&str, &str) {
    let idx = v
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(v.len());
    (&v[..idx], &v[idx..])
}

fn find_files_by_name(root: &Path, name: &std::ffi::OsStr, depth: usize) -> Vec<PathBuf> {
    if depth > 12 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(find_files_by_name(&path, name, depth + 1));
        } else if path.file_name() == Some(name) {
            found.push(path);
        }
    }
    found
}

/// nginx paths such as `/etc/nginx/mime.types` have no drive letter, so Windows alone
/// wouldn't call them absolute.
fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || Path::new(path).is_absolute()
}

fn resolve_include_paths(pattern: &str, base: &Path) -> Vec<PathBuf> {
    let joined = if is_absolute(pattern) {
        PathBuf::from(pattern)
    } else {
        base.join(pattern)
    };

    let text = joined.to_string_lossy().to_string();
    if !text.contains('*') {
        return if joined.is_file() {
            vec![joined]
        } else {
            Vec::new()
        };
    }

    let Some(parent) = joined.parent() else {
        return Vec::new();
    };
    let Some(file_pattern) = joined.file_name().map(|f| f.to_string_lossy().to_string()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };

    let (prefix, suffix) = match file_pattern.split_once('*') {
        Some((p, s)) => (p.to_string(), s.to_string()),
        None => return Vec::new(),
    };

    let mut found: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            let name = p
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            name.starts_with(&prefix)
                && name.ends_with(&suffix)
                && name.len() >= prefix.len() + suffix.len()
        })
        .collect();

    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(src: &str) -> ImportResult {
        import_str(src, "teste.conf").expect("deve parsear")
    }

    fn first_route(r: &ImportResult) -> &RouteRule {
        &r.config.vhosts[0].routes[0]
    }

    #[test]
    fn time_units_are_parsed() {
        assert_eq!(parse_time_ms("10s"), Some(10_000));
        assert_eq!(parse_time_ms("100ms"), Some(100));
        assert_eq!(parse_time_ms("1m"), Some(60_000));
        assert_eq!(parse_time_ms("1h"), Some(3_600_000));

        assert_eq!(parse_time_ms("30"), Some(30_000));
        assert_eq!(parse_time_ms("lixo"), None);
    }

    #[test]
    fn size_units_are_parsed() {
        assert_eq!(parse_size("1k"), Some(1024));
        assert_eq!(parse_size("10m"), Some(10 * 1024 * 1024));
        assert_eq!(parse_size("1g"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size("512"), Some(512));
        assert_eq!(parse_size("1M"), Some(1024 * 1024));
    }

    #[test]
    fn rates_are_normalised_to_per_second() {
        assert_eq!(parse_rate_per_second("5r/s"), Some(5));
        assert_eq!(parse_rate_per_second("120r/m"), Some(2));

        assert_eq!(parse_rate_per_second("30r/m"), Some(1));
        assert_eq!(parse_rate_per_second("5"), None);
    }

    #[test]
    fn listen_ports_are_extracted() {
        assert_eq!(parse_listen_port("80"), Some(80));
        assert_eq!(parse_listen_port("127.0.0.1:8000"), Some(8000));
        assert_eq!(parse_listen_port("[::]:8080"), Some(8080));
    }

    #[test]
    fn location_modifiers_map_to_match_types() {
        let f = |args: Vec<&str>| {
            parse_location_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
        };
        assert_eq!(f(vec!["/api"]).0, RouteMatchType::PrefixLiteral);
        assert_eq!(f(vec!["=", "/exato"]).0, RouteMatchType::Exact);
        assert_eq!(f(vec!["~", r"\.png$"]).0, RouteMatchType::Regex);
        assert_eq!(
            f(vec!["~*", r"\.png$"]).0,
            RouteMatchType::RegexCaseInsensitive
        );
        assert_eq!(f(vec!["^~", "/assets"]).0, RouteMatchType::PrefixPriority);
    }

    #[test]
    fn upstream_with_options_is_converted() {
        let r = convert(
            r#"http {
                upstream backend {
                    least_conn;
                    server app1:3000 weight=3 max_fails=2 fail_timeout=15s;
                    server app2:3000 backup;
                    server app3:3000 down;
                }
                server { listen 80; location / { proxy_pass http://backend; } }
            }"#,
        );

        let u = &r.config.upstreams["backend"];
        assert_eq!(u.algorithm, LoadBalanceAlgorithm::LeastConn);
        assert_eq!(u.targets.len(), 3);
        assert_eq!(u.targets[0].url, "http://app1:3000");
        assert_eq!(u.targets[0].weight, 3);
        assert_eq!(u.targets[0].max_fails, 2);
        assert_eq!(u.targets[0].fail_timeout_secs, 15);
        assert!(u.targets[1].backup);
        assert!(u.targets[2].down);
    }

    #[test]
    fn weights_without_an_algorithm_imply_weighted_round_robin() {
        let r = convert(
            r#"http {
                upstream p { server a:3000 weight=3; server b:3000; }
                server { listen 80; location / { proxy_pass http://p; } }
            }"#,
        );
        assert_eq!(
            r.config.upstreams["p"].algorithm,
            LoadBalanceAlgorithm::WeightedRoundRobin
        );
    }

    #[test]
    fn ip_hash_is_recognised() {
        let r = convert(
            r#"http {
                upstream p { ip_hash; server a:3000; }
                server { listen 80; location / { proxy_pass http://p; } }
            }"#,
        );
        assert_eq!(
            r.config.upstreams["p"].algorithm,
            LoadBalanceAlgorithm::IpHash
        );
    }

    #[test]
    fn hash_by_variable_becomes_consistent_hash() {
        let r = convert(
            r#"http {
                upstream p { hash $request_uri consistent; server a:3000; }
                server { listen 80; location / { proxy_pass http://p; } }
            }"#,
        );
        assert_eq!(
            r.config.upstreams["p"].algorithm,
            LoadBalanceAlgorithm::ConsistentHash
        );
        assert_eq!(
            r.config.upstreams["p"].hash_key.as_deref(),
            Some("$request_uri")
        );
    }

    #[test]
    fn max_fails_zero_becomes_effectively_unlimited() {
        let r = convert(
            r#"http {
                upstream p { server a:3000 max_fails=0; }
                server { listen 80; location / { proxy_pass http://p; } }
            }"#,
        );
        assert_eq!(r.config.upstreams["p"].targets[0].max_fails, u32::MAX);
    }

    #[test]
    fn proxy_pass_to_a_bare_host_creates_an_upstream() {
        let r = convert(
            r#"http { server { listen 80; location / { proxy_pass http://127.0.0.1:3000; } } }"#,
        );
        assert_eq!(r.config.upstreams.len(), 1);
        let (_name, u) = r.config.upstreams.iter().next().unwrap();
        assert_eq!(u.targets[0].url, "http://127.0.0.1:3000");
        assert!(first_route(&r).upstream_name.is_some());
    }

    #[test]
    fn server_names_and_port_are_migrated() {
        let r = convert(
            r#"http { server {
                listen 8080;
                server_name a.com www.a.com;
                location / { proxy_pass http://b:3000; }
            } }"#,
        );
        let v = &r.config.vhosts[0];
        assert_eq!(v.listen_port, 8080);
        assert_eq!(v.server_names, vec!["a.com", "www.a.com"]);
    }

    #[test]
    fn trailing_slash_in_proxy_pass_enables_strip_prefix() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location /api/ { proxy_pass http://b/; } }
            }"#,
        );
        assert!(first_route(&r).strip_prefix);
    }

    #[test]
    fn proxy_pass_without_trailing_slash_keeps_the_path() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location /api { proxy_pass http://b; } }
            }"#,
        );
        assert!(!first_route(&r).strip_prefix);
    }

    #[test]
    fn root_becomes_a_static_route() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / { root /var/www; try_files $uri $uri/ /index.html; }
            } }"#,
        );
        let route = first_route(&r);
        assert_eq!(route.target_type, RouteTargetType::StaticFiles);
        assert_eq!(route.static_root.as_deref(), Some("/var/www"));
        assert_eq!(route.try_files.as_deref(), Some("$uri $uri/ /index.html"));
    }

    #[test]
    fn alias_strips_the_matched_prefix() {
        let r = convert(r#"http { server { listen 80; location /x/ { alias /srv/x/; } } }"#);
        let route = first_route(&r);
        assert_eq!(route.static_root.as_deref(), Some("/srv/x/"));
        assert!(route.strip_prefix);
    }

    #[test]
    fn server_level_root_is_inherited_by_bare_locations() {
        let r = convert(
            r#"http { server {
                listen 80;
                root /usr/share/nginx/html;
                location /assets/ { }
            } }"#,
        );
        assert_eq!(
            first_route(&r).static_root.as_deref(),
            Some("/usr/share/nginx/html")
        );
    }

    #[test]
    fn return_with_a_url_becomes_a_redirect() {
        let r = convert(
            r#"http { server { listen 80; location /docs { return 301 https://exemplo.com; } } }"#,
        );
        let route = first_route(&r);
        assert_eq!(route.target_type, RouteTargetType::Redirect);
        assert_eq!(route.redirect_code, Some(301));
        assert_eq!(route.redirect_url.as_deref(), Some("https://exemplo.com"));
    }

    #[test]
    fn return_with_supported_variables_is_converted() {
        let r = convert(r#"http { server { listen 80; return 301 https://$host$request_uri; } }"#);
        let route = first_route(&r);
        assert_eq!(route.target_type, RouteTargetType::Redirect);
        assert_eq!(
            route.redirect_url.as_deref(),
            Some("https://$host$request_uri")
        );
        assert!(!r.report.notes.iter().any(|n| n.directive == "return"));
    }

    #[test]
    fn return_with_an_unsupported_variable_is_reported_not_guessed() {
        let r = convert(r#"http { server { listen 80; return 301 https://$host/$arg_next; } }"#);
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "return" && n.reason.contains("$arg_next")));
    }

    #[test]
    fn return_with_a_body_becomes_a_return_route() {
        let r =
            convert(r#"http { server { listen 80; location /ok { return 200 "tudo certo"; } } }"#);
        let route = first_route(&r);
        assert_eq!(route.target_type, RouteTargetType::Return);
        assert_eq!(route.redirect_code, Some(200));
        assert_eq!(route.return_body.as_deref(), Some("tudo certo"));
    }

    #[test]
    fn error_log_and_syslog_access_log_are_converted() {
        let r = convert(
            r#"error_log /var/log/nginx/error.log warn;
            http {
                error_log syslog:server=10.0.0.5,facility=local3,tag=web notice;
                access_log syslog:server=unix:/dev/log;
                server { listen 80; location / { root /srv; } }
            }"#,
        );
        let e = &r.config.logging.error;
        assert_eq!(e.level.as_deref(), Some("info"));
        let t = e.targets.as_ref().unwrap();
        assert_eq!(
            t[0],
            crate::config::LogTarget::File {
                path: "/var/log/nginx/error.log".into(),
                max_bytes: 0,
                keep: 0
            }
        );
        assert_eq!(
            t[1],
            crate::config::LogTarget::Syslog {
                addr: Some("10.0.0.5:514".into()),
                facility: Some("local3".into()),
                tag: Some("web".into())
            }
        );
        assert!(matches!(
            &r.config.logging.access.targets[0],
            crate::config::LogTarget::Syslog { addr: Some(a), .. } if a == "/dev/log"
        ));
    }

    #[test]
    fn http_access_log_with_a_named_format_is_converted() {
        let r = convert(
            r#"http {
                log_format main '$remote_addr ' '"$request" $status';
                access_log /var/log/ferrix/access.log main;
                server { listen 80; location / { root /srv; } }
            }"#,
        );
        let al = r.config.http.access_log.as_ref().unwrap();
        assert_eq!(al.path, "/var/log/ferrix/access.log");
        assert_eq!(al.format, "$remote_addr \"$request\" $status");
    }

    #[test]
    fn stream_ssl_preread_map_becomes_sni_routes() {
        let r = convert(
            r#"stream {
                upstream a { server 10.0.0.1:443; }
                upstream b { server 10.0.0.2:443; }
                map $ssl_preread_server_name $up { api.ex.com a; default b; }
                server { listen 443; ssl_preread on; proxy_pass $up; }
            }"#,
        );
        let s = &r.config.streams[0];
        assert_eq!(s.upstream, "b");
        assert_eq!(s.sni_routes.get("api.ex.com").unwrap(), "a");
    }

    #[test]
    fn map_if_set_and_rewrite_are_converted() {
        let r = convert(
            r#"http {
                map $http_user_agent $bot { default 0; ~*bot 1; }
                geo $lan { default no; 10.0.0.0/8 yes; }
                split_clients "${remote_addr}" $ab { 20% a; * b; }
                server {
                    listen 80;
                    rewrite ^/old/(.*)$ /new/$1 permanent;
                    location / {
                        if ($bot) { return 403; }
                        set $x 1;
                        rewrite ^/a/(.*)$ /b/$1 last;
                        root /srv;
                    }
                }
            }"#,
        );
        let vars = &r.config.http.variables;
        assert!(matches!(
            vars.get("bot"),
            Some(crate::config::VariableDef::Map { .. })
        ));
        assert!(matches!(
            vars.get("lan"),
            Some(crate::config::VariableDef::Geo { .. })
        ));
        assert!(matches!(
            vars.get("ab"),
            Some(crate::config::VariableDef::SplitClients { .. })
        ));
        let v = &r.config.vhosts[0];
        assert_eq!(v.rewrites[0].flag, crate::config::RewriteFlag::Permanent);
        let route = first_route(&r);
        assert_eq!(route.conditions[0].condition, "$bot");
        assert_eq!(route.conditions[0].return_code, Some(403));
        assert_eq!(route.set[0], ("$x".to_string(), "1".to_string()));
        assert_eq!(route.rewrites[0].replacement, "/b/$1");
    }

    #[test]
    fn grpc_pass_becomes_a_grpc_route() {
        let r = convert(
            r#"http {
                upstream g { server 10.0.0.5:50051; }
                server { listen 80 http2; location /pkg. { grpc_pass grpcs://g; } }
            }"#,
        );
        let route = first_route(&r);
        assert!(route.grpc);
        assert_eq!(route.upstream_name.as_deref(), Some("g"));
        assert!(r.config.upstreams["g"].targets[0]
            .url
            .starts_with("https://"));
    }

    #[test]
    fn php_fpm_location_becomes_a_fastcgi_route() {
        let r = convert(
            r#"http { server { listen 80; root /var/www;
                location ~ \.php$ {
                    fastcgi_pass unix:/run/php/php-fpm.sock;
                    fastcgi_index index.php;
                    fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;
                }
            } }"#,
        );
        let route = r.config.vhosts[0]
            .routes
            .iter()
            .find(|r| r.target_type == RouteTargetType::Cgi)
            .unwrap();
        let c = route.cgi.as_ref().unwrap();
        assert_eq!(c.pass, "unix:/run/php/php-fpm.sock");
        assert_eq!(route.static_root.as_deref(), Some("/var/www"));
        assert!(c.params.contains_key("SCRIPT_FILENAME"));
    }

    #[test]
    fn limit_except_and_intercept_errors_are_converted() {
        let r = convert(
            r#"http { upstream b { server 10.0.0.1; } server { listen 80; location / {
                proxy_pass http://b; proxy_intercept_errors on;
                limit_except GET { allow 10.0.0.0/8; deny all; }
            } } }"#,
        );
        let route = first_route(&r);
        assert!(route.proxy_intercept_errors);
        let le = route.limit_except.as_ref().unwrap();
        assert_eq!(le.methods, vec!["GET"]);
        assert_eq!(le.allow, vec!["10.0.0.0/8"]);
    }

    #[test]
    fn auth_request_and_mirror_follow_internal_locations() {
        let r = convert(
            r#"http {
                upstream auth { server 10.0.0.9:9000; }
                upstream app { server 10.0.0.1; }
                server { listen 80;
                    location = /_auth { internal; proxy_pass http://auth/check; }
                    location = /_mirror { internal; proxy_pass http://10.0.0.7:8080$request_uri; }
                    location / {
                        auth_request /_auth;
                        auth_request_set $user $upstream_http_x_user;
                        mirror /_mirror;
                        proxy_pass http://app;
                    }
                }
            }"#,
        );
        let routes = &r.config.vhosts[0].routes;
        assert_eq!(routes.len(), 1, "internal locations are not public routes");
        let ar = routes[0].auth_request.as_ref().unwrap();
        assert_eq!(ar.url, "http://10.0.0.9:9000/check");
        assert_eq!(ar.set_headers, vec!["x-user"]);
        assert_eq!(routes[0].mirror, vec!["http://10.0.0.7:8080"]);
    }

    #[test]
    fn websocket_headers_enable_the_tunnel() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location /ws {
                    proxy_pass http://b;
                    proxy_set_header Upgrade $http_upgrade;
                    proxy_set_header Connection "upgrade";
                } }
            }"#,
        );
        assert!(first_route(&r).websocket_enabled);

        assert!(!first_route(&r).proxy_set_headers.contains_key("Upgrade"));
    }

    #[test]
    fn clearing_connection_header_does_not_enable_websocket() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location /api {
                    proxy_pass http://b;
                    proxy_set_header Connection '';
                } }
            }"#,
        );
        let route = first_route(&r);
        assert!(!route.websocket_enabled);

        assert_eq!(
            route
                .proxy_set_headers
                .get("Connection")
                .map(|s| s.as_str()),
            Some("")
        );
    }

    #[test]
    fn proxy_set_header_is_carried_over() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location / {
                    proxy_pass http://b;
                    proxy_set_header Host $host;
                    proxy_set_header X-Real-IP $remote_addr;
                } }
            }"#,
        );
        let h = &first_route(&r).proxy_set_headers;
        assert_eq!(h.get("Host").map(|s| s.as_str()), Some("$host"));
        assert_eq!(h.get("X-Real-IP").map(|s| s.as_str()), Some("$remote_addr"));
    }

    #[test]
    fn timeouts_are_migrated_per_location() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location / {
                    proxy_pass http://b;
                    proxy_read_timeout 3s;
                    proxy_connect_timeout 2s;
                } }
            }"#,
        );
        let route = first_route(&r);
        assert_eq!(route.proxy_read_timeout_ms, Some(3000));
        assert_eq!(route.proxy_connect_timeout_ms, Some(2000));
    }

    #[test]
    fn http_level_settings_are_migrated() {
        let r = convert(
            r#"http {
                client_max_body_size 20m;
                client_header_timeout 10s;
                keepalive_timeout 15s;
                server { listen 80; location / { proxy_pass http://a:1; } }
            }"#,
        );
        assert_eq!(r.config.http.client_max_body_size, 20 * 1024 * 1024);
        assert_eq!(r.config.http.client_header_timeout_ms, 10_000);
        assert_eq!(r.config.http.keepalive_timeout_ms, 15_000);
    }

    #[test]
    fn real_ip_directives_are_migrated() {
        let r = convert(
            r#"http {
                set_real_ip_from 10.0.0.0/8;
                set_real_ip_from 172.16.0.0/12;
                real_ip_header X-Forwarded-For;
                real_ip_recursive on;
                server { listen 80; location / { proxy_pass http://a:1; } }
            }"#,
        );
        assert_eq!(r.config.real_ip.trusted_proxies.len(), 2);
        assert_eq!(r.config.real_ip.header, RealIpHeader::XForwardedFor);
        assert!(r.config.real_ip.recursive);
    }

    #[test]
    fn limit_req_resolves_its_zone_rate() {
        let r = convert(
            r#"http {
                limit_req_zone $binary_remote_addr zone=basico:10m rate=5r/s;
                upstream b { server app:3000; }
                server { listen 80; location /x {
                    limit_req zone=basico burst=10 nodelay;
                    proxy_pass http://b;
                } }
            }"#,
        );
        let rl = first_route(&r).rate_limit.as_ref().unwrap();
        assert_eq!(rl.requests_per_second, 5);
        assert_eq!(rl.burst, 10);
        assert_eq!(rl.mode, RateLimitMode::NoDelay);
    }

    #[test]
    fn limit_req_without_nodelay_queues_like_nginx() {
        let r = convert(
            r#"http {
                limit_req_zone $binary_remote_addr zone=z:10m rate=5r/s;
                upstream b { server app:3000; }
                server { listen 80; location /x { limit_req zone=z burst=10; proxy_pass http://b; } }
            }"#,
        );
        assert_eq!(
            first_route(&r).rate_limit.as_ref().unwrap().mode,
            RateLimitMode::Queue
        );
    }

    #[test]
    fn limit_req_with_delay_keeps_the_free_allowance() {
        let r = convert(
            r#"http {
                limit_req_zone $binary_remote_addr zone=z:10m rate=5r/s;
                upstream b { server app:3000; }
                server { listen 80; location /x { limit_req zone=z burst=10 delay=5; proxy_pass http://b; } }
            }"#,
        );
        let rl = first_route(&r).rate_limit.as_ref().unwrap();
        assert_eq!(rl.mode, RateLimitMode::Delay);
        assert_eq!(rl.delay, Some(5));
    }

    #[test]
    fn limit_req_with_an_unknown_zone_is_reported() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; location /x { limit_req zone=fantasma; proxy_pass http://b; } }
            }"#,
        );
        assert!(first_route(&r).rate_limit.is_none());
        assert!(r.report.notes.iter().any(|n| n.directive == "limit_req"));
    }

    #[test]
    fn limit_conn_is_migrated() {
        let r = convert(
            r#"http {
                limit_conn_zone $binary_remote_addr zone=c:10m;
                upstream b { server app:3000; }
                server { listen 80; location /x { limit_conn c 2; proxy_pass http://b; } }
            }"#,
        );
        assert_eq!(
            first_route(&r).limit_conn.as_ref().unwrap().max_connections,
            2
        );
    }

    #[test]
    fn allow_and_deny_are_migrated_per_location() {
        let r = convert(
            r#"http { server {
                listen 80;
                root /www;
                location /interno/ {
                    deny 172.31.0.1;
                    allow 172.31.0.0/16;
                    deny all;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert_eq!(route.allowed_ips, vec!["172.31.0.0/16"]);
        assert_eq!(route.denied_ips, vec!["172.31.0.1", "all"]);
    }

    #[test]
    fn satisfy_any_is_migrated() {
        let r = convert(
            r#"http { server {
                listen 80;
                root /www;
                location /ou/ { satisfy any; allow 10.0.0.0/8; deny all; }
            } }"#,
        );
        assert_eq!(first_route(&r).satisfy, Satisfy::Any);
    }

    #[test]
    fn htpasswd_file_is_used_with_its_realm() {
        let r = convert(
            r#"http { server {
                listen 80;
                root /www;
                location /admin/ {
                    auth_basic "Area administrativa";
                    auth_basic_user_file /etc/nginx/htpasswd;
                }
            } }"#,
        );
        let auth = first_route(&r)
            .basic_auth
            .as_ref()
            .expect("route stays protected");
        assert_eq!(auth.user_file.as_deref(), Some("/etc/nginx/htpasswd"));
        assert_eq!(auth.realm.as_deref(), Some("Area administrativa"));
    }

    #[test]
    fn unsupported_directives_are_reported_with_their_line() {
        let r = convert(
            r#"http {
                gzip on;
                server {
                    listen 80;
                    location / { proxy_pass http://a:1; js_content handler.main; }
                }
            }"#,
        );
        let names = r.report.unsupported_directives();
        assert!(!names.contains(&"gzip".to_string()));
        assert!(r.config.http.compression.enabled);
        assert!(names.contains(&"js_content".to_string()));
    }

    #[test]
    fn stream_block_becomes_tcp_and_udp_streams() {
        let r = convert(
            r#"stream {
                upstream dns { server 10.0.0.1:53; }
                server { listen 5432; proxy_pass db:5432; proxy_timeout 30s; }
                server { listen 53 udp; proxy_pass dns; }
            }"#,
        );
        assert_eq!(r.config.streams.len(), 2);
        let tcp = &r.config.streams[0];
        assert_eq!(tcp.listen, "0.0.0.0:5432");
        assert_eq!(tcp.protocol, StreamProtocol::Tcp);
        assert_eq!(tcp.idle_timeout_ms, 30_000);
        assert_eq!(
            r.config.upstreams[&tcp.upstream].targets[0].url,
            "tcp://db:5432"
        );
        let udp = &r.config.streams[1];
        assert_eq!(udp.protocol, StreamProtocol::Udp);
        assert_eq!(udp.upstream, "dns");
    }

    #[test]
    fn worker_directives_are_migrated() {
        let r = convert(
            r#"worker_processes 2;
            worker_rlimit_nofile 65535;
            worker_cpu_affinity 0001 0100;
            events { worker_connections 2048; }
            http { server_tokens off; server { listen 80; root /www; } }"#,
        );
        let h = &r.config.http;
        assert_eq!(h.worker_threads, 2);
        assert_eq!(h.worker_rlimit_nofile, Some(65535));
        assert_eq!(h.worker_connections, 2048);
        assert_eq!(
            h.worker_cpu_affinity,
            crate::config::CpuAffinity::Cores(vec![0, 2])
        );
        assert!(!h.server_tokens);
    }

    #[test]
    fn counts_are_reported() {
        let r = convert(
            r#"http {
                upstream b { server app:3000; }
                server { listen 80; server_name a.com;
                    location / { proxy_pass http://b; }
                    location /x { proxy_pass http://b; }
                }
            }"#,
        );
        assert_eq!(r.report.vhosts_created, 1);
        assert_eq!(r.report.routes_created, 2);
        assert_eq!(r.report.upstreams_created, 1);
    }

    #[test]
    fn relative_include_inside_an_included_file_resolves_from_the_config_root() {
        let dir = std::env::temp_dir().join(format!("ferrix-inc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("sites")).unwrap();
        std::fs::create_dir_all(dir.join("snippets")).unwrap();
        std::fs::write(
            dir.join("nginx.conf"),
            "events {} http { include sites/*.conf; }",
        )
        .unwrap();
        std::fs::write(
            dir.join("sites/a.conf"),
            "server { listen 80; location / { include snippets/p.conf; } }",
        )
        .unwrap();
        std::fs::write(dir.join("snippets/p.conf"), "return 204;").unwrap();
        let result = import_file(&dir.join("nginx.conf")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result.config.vhosts[0].routes[0].redirect_code, Some(204));
    }

    #[test]
    fn included_snippet_used_by_many_locations_is_listed_once() {
        let path = Path::new("tests/fixtures/nginx/13-loadbalance_avancado/nginx.conf");
        let result = import_file(path).expect("fixture deveria importar");

        let snippet_occurrences = result
            .report
            .files
            .iter()
            .filter(|f| f.replace('\\', "/").ends_with("snippets/proxy.conf"))
            .count();
        assert_eq!(
            snippet_occurrences, 1,
            "arquivos lidos: {:?}",
            result.report.files
        );
    }

    #[test]
    fn absolute_include_not_found_locally_resolves_by_filename_within_the_import_tree() {
        let path = Path::new("tests/fixtures/nginx/3-timeouts/nginx.conf");
        let result = import_file(path).expect("fixture deveria importar");

        let found_host_header = result
            .config
            .vhosts
            .iter()
            .flat_map(|v| &v.routes)
            .any(|r| r.proxy_set_headers.get("Host").map(|v| v.as_str()) == Some("$host"));
        assert!(
            found_host_header,
            "o snippet incluído por caminho absoluto não foi encontrado"
        );

        assert!(result
            .report
            .notes
            .iter()
            .any(|n| n.directive == "include" && n.reason.contains("found by name")));
    }

    #[test]
    fn a_config_with_no_server_still_produces_a_valid_shape() {
        let r = convert(r#"http { gzip on; }"#);
        assert_eq!(r.config.vhosts.len(), 1);
    }

    #[test]
    fn multiple_servers_become_multiple_vhosts() {
        let r = convert(
            r#"http {
                server { listen 80; server_name a.com; location / { proxy_pass http://x:1; } }
                server { listen 80; server_name b.com; location / { proxy_pass http://y:1; } }
            }"#,
        );
        assert_eq!(r.config.vhosts.len(), 2);
        assert_eq!(r.config.vhosts[0].server_names, vec!["a.com"]);
        assert_eq!(r.config.vhosts[1].server_names, vec!["b.com"]);
    }

    #[test]
    fn bare_server_and_upstream_without_an_http_wrapper_are_converted() {
        let r = convert(
            r#"
            upstream backend_x {
                server 127.0.0.1:5070;
            }

            server {
                listen 443 ssl;
                server_name x.exemplo.com;
                location / {
                    proxy_pass http://backend_x;
                }
            }
            "#,
        );

        assert_eq!(r.report.vhosts_created, 1);
        assert_eq!(r.report.upstreams_created, 1);
        assert!(r.config.upstreams.contains_key("backend_x"));
        assert_eq!(first_route(&r).upstream_name.as_deref(), Some("backend_x"));

        let unsupported = r.report.unsupported_directives();
        assert!(!unsupported.contains(&"server".to_string()));
        assert!(!unsupported.contains(&"upstream".to_string()));
    }

    #[test]
    fn a_server_before_its_upstream_still_links_to_the_real_pool() {
        let r = convert(
            r#"
            server {
                listen 80;
                location / { proxy_pass http://backend_y; }
            }

            upstream backend_y {
                server 10.0.0.1:3000;
                server 10.0.0.2:3000;
            }
            "#,
        );

        assert_eq!(r.config.upstreams["backend_y"].targets.len(), 2);
        assert_eq!(first_route(&r).upstream_name.as_deref(), Some("backend_y"));

        assert_eq!(r.config.upstreams.len(), 1);
    }

    #[test]
    fn multiple_bare_servers_produce_multiple_vhosts() {
        let r = convert(
            r#"
            upstream api_pool { server 127.0.0.1:4000; }

            server {
                listen 443 ssl;
                server_name app.exemplo.com;
                root /var/www/app;
            }

            server {
                listen 4070 ssl;
                server_name app.exemplo.com;
                location / { proxy_pass http://api_pool; }
            }
            "#,
        );

        assert_eq!(r.config.vhosts.len(), 2);
        assert_eq!(r.report.upstreams_created, 1);
    }

    #[test]
    fn route_ids_are_unique_across_vhosts() {
        let r = convert(
            r#"http {
                server { listen 80; server_name a.com; location / { proxy_pass http://x:1; } }
                server { listen 80; server_name b.com; location / { proxy_pass http://y:1; } }
            }"#,
        );
        let a = &r.config.vhosts[0].routes[0].id;
        let b = &r.config.vhosts[1].routes[0].id;
        assert_ne!(a, b);
    }

    #[test]
    fn listen_ssl_without_a_key_stays_partial() {
        let r = convert(
            r#"http { server {
                listen 443 ssl;
                server_name a.com;
                ssl_certificate /c.pem;
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        assert_eq!(r.config.vhosts[0].listen_port, 443);
        assert!(r.config.vhosts[0].tls.is_none());
        let note = r
            .report
            .notes
            .iter()
            .find(|n| n.directive == "listen ssl")
            .expect("deveria haver uma nota sobre listen ssl");
        assert_eq!(note.level, NoteLevel::Partial);
        assert!(note.reason.contains("ssl_certificate_key"));
    }

    #[test]
    fn listen_ssl_with_cert_and_key_enables_tls() {
        let r = convert(
            r#"http { server {
                listen 443 ssl;
                server_name a.com;
                ssl_certificate /etc/certs/fullchain.pem;
                ssl_certificate_key /etc/certs/privkey.pem;
                location / { proxy_pass http://x:1; }
            } }"#,
        );

        let tls = r.config.vhosts[0]
            .tls
            .as_ref()
            .expect("TLS deveria estar habilitado");
        assert_eq!(tls.cert_path, "/etc/certs/fullchain.pem");
        assert_eq!(tls.key_path, "/etc/certs/privkey.pem");

        let note = r
            .report
            .notes
            .iter()
            .find(|n| n.directive == "listen ssl")
            .expect("deveria haver uma nota sobre listen ssl");
        assert_eq!(note.level, NoteLevel::Converted);
    }

    #[test]
    fn certbot_https_redirect_idiom_becomes_an_unconditional_redirect() {
        let r = convert(
            r#"http { server {
                listen 80;
                server_name urussanga.certasistemas.com.br;

                if ($host = urussanga.certasistemas.com.br) {
                    return 301 https://$host$request_uri;
                }

                return 404;
            } }"#,
        );

        let route = first_route(&r);
        assert_eq!(route.target_type, RouteTargetType::Redirect);
        assert_eq!(route.redirect_code, Some(301));
        assert_eq!(
            route.redirect_url.as_deref(),
            Some("https://$host$request_uri")
        );

        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "if" && n.level == NoteLevel::Converted));
        assert!(!r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "return" && n.level == NoteLevel::Unsupported));
    }

    #[test]
    fn an_if_that_does_not_match_the_certbot_idiom_stays_unsupported() {
        let r = convert(
            r#"http { server {
                listen 80;
                if ($request_method = POST) {
                    return 405;
                }
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        assert!(r.report.notes.iter().any(|n| n.directive == "if"));
    }

    #[test]
    fn access_log_off_in_a_location_disables_the_route_log() {
        let r = convert(
            r#"http { server {
                listen 80;
                location /health {
                    access_log off;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert!(!route.access_log);
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "access_log" && n.level == NoteLevel::Converted));
    }

    #[test]
    fn access_log_with_a_custom_path_stays_unsupported() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    access_log /var/log/custom.log;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert!(route.access_log);
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "access_log" && n.level == NoteLevel::Unsupported));
    }

    #[test]
    fn expires_duration_becomes_cache_control_max_age() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    expires 30d;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert_eq!(
            route.add_headers.get("Cache-Control").map(String::as_str),
            Some("max-age=2592000")
        );
    }

    #[test]
    fn expires_minus_one_becomes_no_cache() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    expires -1;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert_eq!(
            route.add_headers.get("Cache-Control").map(String::as_str),
            Some("no-cache")
        );
    }

    #[test]
    fn expires_off_leaves_no_cache_control_header() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    expires off;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert!(!route.add_headers.contains_key("Cache-Control"));
    }

    #[test]
    fn expires_merges_into_an_add_header_with_no_duration_of_its_own() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    add_header Cache-Control "public";
                    expires 7d;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert_eq!(
            route.add_headers.get("Cache-Control").map(String::as_str),
            Some("public, max-age=604800")
        );
    }

    #[test]
    fn expires_defers_to_an_add_header_that_already_has_a_duration() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    expires -1;
                    add_header Cache-Control "no-cache, no-store, must-revalidate";
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert_eq!(
            route.add_headers.get("Cache-Control").map(String::as_str),
            Some("no-cache, no-store, must-revalidate")
        );
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "expires" && n.level == NoteLevel::Partial));
    }

    #[test]
    fn bare_http2_directive_is_converted_not_unsupported() {
        let r = convert(
            r#"http { server {
                listen 443 ssl;
                ssl_certificate /a.pem;
                ssl_certificate_key /a.key;
                http2 on;
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        assert!(!r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "http2" && n.level == NoteLevel::Unsupported));
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "http2" && n.level == NoteLevel::Converted));
    }

    #[test]
    fn listen_http2_flag_is_converted_not_silently_dropped() {
        let r = convert(
            r#"http { server {
                listen 443 ssl http2;
                ssl_certificate /a.pem;
                ssl_certificate_key /a.key;
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "listen http2" && n.level == NoteLevel::Converted));
    }

    #[test]
    fn options_ssl_nginx_conf_include_is_converted_without_needing_the_file() {
        let r = convert(
            r#"http { server {
                listen 443 ssl;
                include /etc/letsencrypt/options-ssl-nginx.conf;
                ssl_certificate /a.pem;
                ssl_certificate_key /a.key;
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "include" && n.level == NoteLevel::Converted));
    }

    #[test]
    fn tls_settings_are_converted() {
        let r = convert(
            r#"http {
                ssl_protocols TLSv1 TLSv1.2 TLSv1.3;
                ssl_session_tickets off;
                server {
                listen 443 ssl;
                ssl_certificate /a.pem;
                ssl_certificate_key /a.key;
                ssl_password_file /a.pass;
                ssl_crl /a.crl;
                ssl_ciphers ECDHE-RSA-AES256-GCM-SHA384:DES-CBC3-SHA:!aNULL;
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        let tls = &r.config.http.tls;
        assert_eq!(tls.protocols, vec!["TLSv1.2", "TLSv1.3"]);
        assert_eq!(tls.ciphers, vec!["TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384"]);
        assert!(!tls.session_tickets);
        let v = r.config.vhosts[0].tls.as_ref().unwrap();
        assert_eq!(v.key_password_file.as_deref(), Some("/a.pass"));
        assert_eq!(v.crl.as_deref(), Some("/a.crl"));
    }

    #[test]
    fn proxy_cache_enables_route_cache_with_the_declared_duration() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    proxy_cache conteudo;
                    proxy_cache_valid 200 30s;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        let cfg = route.cache.as_ref().expect("cache deveria estar ligado");
        assert_eq!(cfg.valid_secs, 30);
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "proxy_cache" && n.level == NoteLevel::Converted));
    }

    #[test]
    fn proxy_cache_valid_without_proxy_cache_stays_unsupported() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    proxy_cache_valid 200 30s;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert!(route.cache.is_none());
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "proxy_cache_valid" && n.level == NoteLevel::Unsupported));
    }

    #[test]
    fn multiple_proxy_cache_valid_become_per_status_validity() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    proxy_cache conteudo;
                    proxy_cache_valid 200 30s;
                    proxy_cache_valid 404 10s;
                    proxy_cache_valid any 5s;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        let c = route.cache.as_ref().unwrap();
        assert_eq!(c.valid_secs, 30);
        assert_eq!(c.valid_by_status.get("200"), Some(&30));
        assert_eq!(c.valid_by_status.get("404"), Some(&10));
        assert_eq!(c.valid_by_status.get("any"), Some(&5));
    }

    #[test]
    fn proxy_cache_bypass_maps_http_cookie_and_arg_variables() {
        let r = convert(
            r#"http { server {
                listen 80;
                location / {
                    proxy_cache conteudo;
                    proxy_cache_bypass $http_x_purge_cache $cookie_sessao $arg_nocache;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        let cfg = route.cache.as_ref().unwrap();
        assert_eq!(cfg.bypass_headers, vec!["x-purge-cache".to_string()]);
        assert_eq!(cfg.bypass_cookies, vec!["sessao".to_string()]);
        assert_eq!(cfg.bypass_query_params, vec!["nocache".to_string()]);
    }

    #[test]
    fn proxy_cache_path_at_http_level_is_converted() {
        let r = convert(
            r#"http {
                proxy_cache_path /var/cache/nginx keys_zone=conteudo:10m;
                server {
                    listen 80;
                    location / { proxy_pass http://x:1; }
                }
            }"#,
        );
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "proxy_cache_path" && n.level == NoteLevel::Converted));
    }

    #[test]
    fn proxy_cache_at_server_level_is_inherited_by_a_location_with_only_bypass() {
        let r = convert(
            r#"http { server {
                listen 80;
                proxy_cache conteudo;
                proxy_cache_valid 200 30s;
                location /api/ {
                    proxy_cache_bypass $http_upgrade;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        let cfg = route
            .cache
            .as_ref()
            .expect("deveria herdar o cache do server");
        assert_eq!(cfg.valid_secs, 30);
        assert_eq!(cfg.bypass_headers, vec!["upgrade".to_string()]);
        assert!(!r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "proxy_cache_bypass" && n.level == NoteLevel::Unsupported));
    }

    #[test]
    fn proxy_cache_at_http_level_is_inherited_by_every_server() {
        let r = convert(
            r#"http {
                proxy_cache conteudo;
                proxy_cache_valid 200 45s;
                server {
                    listen 80;
                    location / { proxy_pass http://x:1; }
                }
                server {
                    listen 81;
                    location / { proxy_pass http://y:1; }
                }
            }"#,
        );
        assert_eq!(r.config.vhosts.len(), 2);
        for vhost in &r.config.vhosts {
            let cfg = vhost.routes[0]
                .cache
                .as_ref()
                .expect("os dois vhosts deveriam herdar o cache do http");
            assert_eq!(cfg.valid_secs, 45);
        }
    }

    #[test]
    fn one_location_bypass_override_does_not_leak_into_the_next_sibling() {
        let r = convert(
            r#"http { server {
                listen 80;
                proxy_cache conteudo;

                location /a {
                    proxy_cache_bypass $cookie_sessao;
                    proxy_pass http://x:1;
                }
                location /b {
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let vhost = &r.config.vhosts[0];
        let route_a = vhost.routes.iter().find(|r| r.path_prefix == "/a").unwrap();
        let route_b = vhost.routes.iter().find(|r| r.path_prefix == "/b").unwrap();

        assert_eq!(
            route_a.cache.as_ref().unwrap().bypass_cookies,
            vec!["sessao".to_string()]
        );
        assert!(route_b.cache.as_ref().unwrap().bypass_cookies.is_empty());
    }

    #[test]
    fn proxy_cache_off_in_a_location_disables_an_inherited_cache() {
        let r = convert(
            r#"http { server {
                listen 80;
                proxy_cache conteudo;

                location /sem-cache {
                    proxy_cache off;
                    proxy_pass http://x:1;
                }
            } }"#,
        );
        let route = first_route(&r);
        assert!(route.cache.is_none());
    }

    #[test]
    fn add_header_x_cache_status_upstream_variable_is_not_stored_literally() {
        let r = convert(
            r#"http { server {
                listen 80;
                add_header X-Cache-Status $upstream_cache_status always;
                location / { proxy_pass http://x:1; }
            } }"#,
        );
        assert!(!r.config.vhosts[0].headers.contains_key("X-Cache-Status"));
        assert!(r
            .report
            .notes
            .iter()
            .any(|n| n.directive == "add_header" && n.level == NoteLevel::Converted));
    }
}
