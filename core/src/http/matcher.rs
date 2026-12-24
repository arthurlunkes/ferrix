use axum::http::{HeaderName, HeaderValue};
use regex_lite::Regex;
use std::sync::Arc;

use crate::config::{
    validate::compile_route_regex, FerrixConfig, LoadBalanceAlgorithm, RouteMatchType, RouteRule,
    VirtualHost,
};
use crate::http::fs_path::{caseless_eq, caseless_prefix_len, CASELESS};
use crate::http::proxy::{UpstreamAddr, UpstreamId};
use crate::http::realip::RealIpResolver;
use crate::http::upstream::hash::HashRing;
use crate::net::cidr::IpMatcher;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMatchReason {
    Exact,

    PrefixPriority,

    Regex,

    LongestPrefix,
}

impl RouteMatchReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            RouteMatchReason::Exact => "match exato",
            RouteMatchReason::PrefixPriority => "prefixo prioritário (^~)",
            RouteMatchReason::Regex => "expressão regular",
            RouteMatchReason::LongestPrefix => "prefixo mais longo",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RouteMatch {
    pub route_index: usize,
    pub reason: RouteMatchReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VHostMatchReason {
    Exact,
    WildcardPrefix,
    WildcardSuffix,
    Regex,
    CatchAll,

    Fallback,
}

impl VHostMatchReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            VHostMatchReason::Exact => "nome exato",
            VHostMatchReason::WildcardPrefix => "curinga *.dominio",
            VHostMatchReason::WildcardSuffix => "curinga nome.*",
            VHostMatchReason::Regex => "expressão regular",
            VHostMatchReason::CatchAll => "curinga total",
            VHostMatchReason::Fallback => "fallback para o primeiro host",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VHostMatch {
    pub vhost_index: usize,
    pub reason: VHostMatchReason,
}

#[derive(Debug, Clone)]
enum ServerNamePattern {
    Exact(String),

    WildcardPrefix(String),

    WildcardSuffix(String),
    Regex(Regex),

    CatchAll,
}

impl ServerNamePattern {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        if s == "*" || s == "_" {
            return Some(ServerNamePattern::CatchAll);
        }
        if let Some(pattern) = s.strip_prefix('~') {
            return Regex::new(pattern).ok().map(ServerNamePattern::Regex);
        }
        if let Some(rest) = s.strip_prefix("*.") {
            return Some(ServerNamePattern::WildcardPrefix(format!(
                ".{}",
                rest.to_ascii_lowercase()
            )));
        }
        if let Some(rest) = s.strip_suffix(".*") {
            return Some(ServerNamePattern::WildcardSuffix(format!(
                "{}.",
                rest.to_ascii_lowercase()
            )));
        }
        Some(ServerNamePattern::Exact(s.to_ascii_lowercase()))
    }
}

fn compile_response_headers(
    vhost: &VirtualHost,
    route: &RouteRule,
) -> Vec<(HeaderName, HeaderValue, bool)> {
    let mut merged: Vec<(HeaderName, HeaderValue, bool)> = Vec::new();
    let all = vhost
        .headers
        .iter()
        .map(|kv| (kv, false))
        .chain(vhost.headers_always.iter().map(|kv| (kv, true)))
        .chain(route.add_headers.iter().map(|kv| (kv, false)))
        .chain(route.add_headers_always.iter().map(|kv| (kv, true)));
    for ((k, v), always) in all {
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) else {
            continue;
        };
        match merged.iter_mut().find(|(n, _, _)| *n == name) {
            Some(slot) => {
                slot.1 = value;
                slot.2 = always;
            }
            None => merged.push((name, value, always)),
        }
    }
    merged
}

#[derive(Debug)]
struct CompiledRoute {
    match_type: RouteMatchType,

    pattern: String,
    regex: Option<Regex>,
    allowed_ips: IpMatcher,
    denied_ips: IpMatcher,

    response_headers: Vec<(HeaderName, HeaderValue, bool)>,
    plain_proxy: bool,
    caseless: bool,
}

impl CompiledRoute {
    fn build(vhost: &VirtualHost, route: &RouteRule, caseless: bool) -> Self {
        let regex = if route.match_type.is_regex() {
            let kind = if caseless {
                RouteMatchType::RegexCaseInsensitive
            } else {
                route.match_type
            };
            compile_route_regex(kind, &route.path_prefix).ok()
        } else {
            None
        };
        Self {
            match_type: route.match_type,
            pattern: normalize_prefix(&route.path_prefix),
            regex,
            allowed_ips: IpMatcher::compile(&route.allowed_ips).0,
            denied_ips: IpMatcher::compile(&route.denied_ips).0,
            response_headers: compile_response_headers(vhost, route),
            plain_proxy: false,
            caseless,
        }
    }

    fn matched_len(&self, path: &str) -> Option<usize> {
        if path.starts_with(&self.pattern) {
            Some(self.pattern.len())
        } else if self.caseless {
            caseless_prefix_len(path, &self.pattern)
        } else {
            None
        }
    }

    fn prefix_matches(&self, path: &str) -> bool {
        match self.match_type {
            RouteMatchType::PrefixLiteral | RouteMatchType::PrefixPriority => {
                self.matched_len(path).is_some()
            }

            RouteMatchType::Prefix => self.matched_len(path).is_some_and(|n| {
                self.pattern == "/" || matches!(path.as_bytes().get(n), None | Some(b'/'))
            }),
            _ => false,
        }
    }
}

fn is_plain_proxy(config: &FerrixConfig, vhost: &VirtualHost, route: &RouteRule) -> bool {
    let http = &config.http;
    route.target_type == crate::config::RouteTargetType::ProxyUpstream
        && route
            .upstream_name
            .as_ref()
            .and_then(|n| config.upstreams.get(n))
            .is_some_and(|u| {
                u.algorithm != LoadBalanceAlgorithm::ConsistentHash && u.sticky.is_none()
            })
        && vhost.allowed_ips.is_empty()
        && vhost.conditions.is_empty()
        && vhost.error_redirects.is_empty()
        && !config.http.x_accel_redirect
        && vhost.rewrites.is_empty()
        && vhost.denied_ips.is_empty()
        && vhost.basic_auth.is_none()
        && vhost.limit_conn.is_none()
        && vhost.rate_limit.is_none()
        && vhost.headers.is_empty()
        && vhost.error_pages.is_empty()
        && route.allowed_ips.is_empty()
        && route.denied_ips.is_empty()
        && route.basic_auth.is_none()
        && route.limit_conn.is_none()
        && route.rate_limit.is_none()
        && route.add_headers.is_empty()
        && route.add_headers_always.is_empty()
        && vhost.headers_always.is_empty()
        && route.proxy_set_headers.is_empty()
        && route.cache.is_none()
        && route.cors.is_none()
        && !route.compression.unwrap_or(http.compression.enabled)
        && !http.request_id
        && http.access_log.is_none()
        && config.logging.access.targets.is_empty()
        && !route_needs_full_path(route)
}

fn route_needs_full_path(route: &RouteRule) -> bool {
    !route.valid_referers.is_empty()
        || route.auth_request.is_some()
        || !route.mirror.is_empty()
        || route.secure_link.is_some()
        || route.sub_filter.is_some()
        || !route.set.is_empty()
        || !route.conditions.is_empty()
        || !route.rewrites.is_empty()
        || route.grpc
        || route.ssi
        || route.image_filter.is_some()
        || route
            .upstream_name
            .as_deref()
            .is_some_and(|n| n.starts_with('$'))
        || crate::http::filters::upstream_headers::needed(route)
        || route.proxy_intercept_errors
        || route.limit_except.is_some()
        || route.limit_rate > 0
        || route.empty_gif
        || route.userid.is_some()
        || route.add_before_body.is_some()
        || route.add_after_body.is_some()
        || route.gunzip
        || route.charset.is_some()
        || !route.proxy_hide_headers.is_empty()
        || !route.proxy_pass_headers.is_empty()
        || route.proxy_method.is_some()
        || route.proxy_set_body.is_some()
        || !route.proxy_pass_request_headers
        || !route.proxy_pass_request_body
        || route.internal
        || route.proxy_store.is_some()
        || route.post_action.is_some()
        || !route.error_redirects.is_empty()
}

#[derive(Debug)]
struct CompiledVHost {
    listen_port: u16,
    server_names: Vec<ServerNamePattern>,
    routes: Vec<CompiledRoute>,
    allowed_ips: IpMatcher,
    denied_ips: IpMatcher,
    has_rewrite_phase: bool,
    internal_redirects: bool,
}

#[derive(Debug)]
pub struct CompiledConfig {
    pub config: Arc<FerrixConfig>,
    pub real_ip: RealIpResolver,
    vhosts: Vec<CompiledVHost>,
    rings: crate::fasthash::FastMap<String, HashRing>,
    target_addrs: crate::fasthash::FastMap<String, Vec<Option<UpstreamAddr>>>,
    pub server_header: HeaderValue,
    pub buffers_body_for_vars: bool,
}

impl CompiledConfig {
    pub fn build(config: Arc<FerrixConfig>) -> Self {
        Self::build_for(config, CASELESS)
    }

    fn build_for(config: Arc<FerrixConfig>, caseless: bool) -> Self {
        let vhosts: Vec<CompiledVHost> = config
            .vhosts
            .iter()
            .map(|v: &VirtualHost| CompiledVHost {
                listen_port: v.listen_port,
                server_names: v
                    .server_names
                    .iter()
                    .filter_map(|n| ServerNamePattern::parse(n))
                    .collect(),
                routes: v
                    .routes
                    .iter()
                    .map(|r| CompiledRoute::build(v, r, caseless))
                    .collect(),
                allowed_ips: IpMatcher::compile(&v.allowed_ips).0,
                denied_ips: IpMatcher::compile(&v.denied_ips).0,
                internal_redirects: config.http.x_accel_redirect
                    || !v.error_redirects.is_empty()
                    || v.routes.iter().any(|r| {
                        !r.error_redirects.is_empty()
                            || r.try_files.as_deref().is_some_and(|t| {
                                t.split_whitespace()
                                    .last()
                                    .is_some_and(|l| l.starts_with('@') || l.starts_with('/'))
                            })
                    }),
                has_rewrite_phase: !v.conditions.is_empty()
                    || !v.rewrites.is_empty()
                    || v.routes.iter().any(|r| {
                        !r.conditions.is_empty() || !r.rewrites.is_empty() || !r.set.is_empty()
                    }),
            })
            .collect();

        let mut vhosts = vhosts;
        for (cv, v) in vhosts.iter_mut().zip(&config.vhosts) {
            for (cr, r) in cv.routes.iter_mut().zip(&v.routes) {
                cr.plain_proxy = is_plain_proxy(&config, v, r);
            }
        }

        let real_ip = RealIpResolver::new(&config.real_ip);
        let rings = config
            .upstreams
            .iter()
            .filter(|(_, u)| u.algorithm == LoadBalanceAlgorithm::ConsistentHash)
            .map(|(name, u)| (name.clone(), HashRing::build(u)))
            .collect();
        let target_addrs = config
            .upstreams
            .iter()
            .map(|(name, u)| {
                let values = u
                    .targets
                    .iter()
                    .map(|t| {
                        let target = HeaderValue::from_str(&t.url).ok()?;
                        let pool = name.clone();
                        Some(UpstreamAddr(Arc::new(UpstreamId { pool, target })))
                    })
                    .collect();
                (name.clone(), values)
            })
            .collect();
        let server_header = if config.http.server_tokens {
            HeaderValue::from_static(concat!("ferrix/", env!("CARGO_PKG_VERSION")))
        } else {
            HeaderValue::from_static("ferrix")
        };
        let buffers_body_for_vars = config.http.variables.values().any(|v| {
            matches!(v, crate::config::VariableDef::Json { source, .. } if source.contains("$request_body"))
        });
        Self {
            config,
            real_ip,
            vhosts,
            rings,
            target_addrs,
            server_header,
            buffers_body_for_vars,
        }
    }

    pub fn plain_proxy(&self, vhost_index: usize, route_index: usize) -> bool {
        self.vhosts
            .get(vhost_index)
            .and_then(|v| v.routes.get(route_index))
            .is_some_and(|r| r.plain_proxy)
    }

    pub fn target_addr(&self, upstream: &str, index: usize) -> Option<&UpstreamAddr> {
        self.target_addrs.get(upstream)?.get(index)?.as_ref()
    }

    pub fn hash_ring(&self, upstream: &str) -> Option<&HashRing> {
        self.rings.get(upstream)
    }

    pub fn has_rewrite_phase(&self, vhost_index: usize) -> bool {
        self.vhosts
            .get(vhost_index)
            .is_some_and(|v| v.has_rewrite_phase)
    }

    pub fn vhost_acl(&self, vhost_index: usize) -> Option<(&IpMatcher, &IpMatcher)> {
        self.vhosts
            .get(vhost_index)
            .map(|v| (&v.allowed_ips, &v.denied_ips))
    }

    pub fn route_acl(
        &self,
        vhost_index: usize,
        route_index: usize,
    ) -> Option<(&IpMatcher, &IpMatcher)> {
        self.vhosts
            .get(vhost_index)?
            .routes
            .get(route_index)
            .map(|r| (&r.allowed_ips, &r.denied_ips))
    }

    pub fn route_response_headers(
        &self,
        vhost_index: usize,
        route_index: usize,
    ) -> &[(HeaderName, HeaderValue, bool)] {
        self.vhosts
            .get(vhost_index)
            .and_then(|v| v.routes.get(route_index))
            .map(|r| r.response_headers.as_slice())
            .unwrap_or(&[])
    }

    pub fn find_vhost(&self, host: &str, port: u16) -> Option<VHostMatch> {
        if self.vhosts.is_empty() {
            return None;
        }
        let trimmed = host.trim().trim_end_matches('.');
        let lowered;
        let host: &str = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            lowered = trimmed.to_ascii_lowercase();
            &lowered
        } else {
            trimmed
        };

        let port_is_meaningful = self.vhosts.iter().any(|v| v.listen_port == port);
        let candidates = (0..self.vhosts.len())
            .filter(|&i| !port_is_meaningful || self.vhosts[i].listen_port == port);

        let mut best_wildcard_prefix: Option<(usize, usize)> = None;
        let mut best_wildcard_suffix: Option<(usize, usize)> = None;
        let mut first_regex: Option<usize> = None;
        let mut catch_all: Option<usize> = None;

        for i in candidates.clone() {
            for pattern in &self.vhosts[i].server_names {
                match pattern {
                    ServerNamePattern::Exact(name) => {
                        if name == host {
                            return Some(VHostMatch {
                                vhost_index: i,
                                reason: VHostMatchReason::Exact,
                            });
                        }
                    }
                    ServerNamePattern::WildcardPrefix(suffix) => {
                        if host.len() > suffix.len() && host.ends_with(suffix.as_str()) {
                            let len = suffix.len();
                            if best_wildcard_prefix.is_none_or(|(best, _)| len > best) {
                                best_wildcard_prefix = Some((len, i));
                            }
                        }
                    }
                    ServerNamePattern::WildcardSuffix(prefix) => {
                        if host.len() > prefix.len() && host.starts_with(prefix.as_str()) {
                            let len = prefix.len();
                            if best_wildcard_suffix.is_none_or(|(best, _)| len > best) {
                                best_wildcard_suffix = Some((len, i));
                            }
                        }
                    }
                    ServerNamePattern::Regex(re) => {
                        if first_regex.is_none() && re.is_match(host) {
                            first_regex = Some(i);
                        }
                    }
                    ServerNamePattern::CatchAll => {
                        if catch_all.is_none() {
                            catch_all = Some(i);
                        }
                    }
                }
            }
        }

        if let Some((_, i)) = best_wildcard_prefix {
            return Some(VHostMatch {
                vhost_index: i,
                reason: VHostMatchReason::WildcardPrefix,
            });
        }
        if let Some((_, i)) = best_wildcard_suffix {
            return Some(VHostMatch {
                vhost_index: i,
                reason: VHostMatchReason::WildcardSuffix,
            });
        }
        if let Some(i) = first_regex {
            return Some(VHostMatch {
                vhost_index: i,
                reason: VHostMatchReason::Regex,
            });
        }
        if let Some(i) = catch_all {
            return Some(VHostMatch {
                vhost_index: i,
                reason: VHostMatchReason::CatchAll,
            });
        }

        let mut candidates = candidates;
        candidates.next().map(|i| VHostMatch {
            vhost_index: i,
            reason: VHostMatchReason::Fallback,
        })
    }

    pub fn named_route(&self, vhost_index: usize, name: &str) -> Option<usize> {
        self.config
            .vhosts
            .get(vhost_index)?
            .routes
            .iter()
            .position(|r| r.match_type == RouteMatchType::Named && r.path_prefix == name)
    }

    pub fn has_internal_redirects(&self, vhost_index: usize) -> bool {
        self.vhosts
            .get(vhost_index)
            .is_some_and(|v| v.internal_redirects)
    }

    pub fn match_route(&self, vhost_index: usize, path: &str) -> Option<RouteMatch> {
        let vhost = self.vhosts.get(vhost_index)?;

        let mut best_prefix: Option<(usize, usize, bool)> = None;
        let mut best_same_case = false;
        let mut exact_other_case = None;

        for (i, route) in vhost.routes.iter().enumerate() {
            match route.match_type {
                RouteMatchType::Exact => {
                    if path == route.pattern {
                        return Some(RouteMatch {
                            route_index: i,
                            reason: RouteMatchReason::Exact,
                        });
                    }
                    if route.caseless
                        && exact_other_case.is_none()
                        && caseless_eq(path, &route.pattern)
                    {
                        exact_other_case = Some(RouteMatch {
                            route_index: i,
                            reason: RouteMatchReason::Exact,
                        });
                    }
                }
                RouteMatchType::Prefix
                | RouteMatchType::PrefixLiteral
                | RouteMatchType::PrefixPriority => {
                    if route.prefix_matches(path) {
                        let len = route.pattern.len();
                        let same_case = path.starts_with(&route.pattern);

                        if best_prefix.is_none_or(|(best, _, _)| {
                            len > best || (len == best && same_case && !best_same_case)
                        }) {
                            best_same_case = same_case;
                            best_prefix =
                                Some((len, i, route.match_type == RouteMatchType::PrefixPriority));
                        }
                    }
                }
                RouteMatchType::Regex
                | RouteMatchType::RegexCaseInsensitive
                | RouteMatchType::Named => {}
            }
        }

        if exact_other_case.is_some() {
            return exact_other_case;
        }

        if let Some((_, i, true)) = best_prefix {
            return Some(RouteMatch {
                route_index: i,
                reason: RouteMatchReason::PrefixPriority,
            });
        }

        for (i, route) in vhost.routes.iter().enumerate() {
            if let Some(re) = &route.regex {
                if re.is_match(path) {
                    return Some(RouteMatch {
                        route_index: i,
                        reason: RouteMatchReason::Regex,
                    });
                }
            }
        }

        best_prefix.map(|(_, i, _)| RouteMatch {
            route_index: i,
            reason: RouteMatchReason::LongestPrefix,
        })
    }
}

fn normalize_prefix(pattern: &str) -> String {
    if pattern == "/" {
        return pattern.to_string();
    }
    let trimmed = pattern.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;

    fn route(id: &str, pattern: &str, match_type: RouteMatchType) -> RouteRule {
        RouteRule {
            id: id.to_string(),
            path_prefix: pattern.to_string(),
            match_type,
            upstream_name: Some("b".to_string()),
            ..Default::default()
        }
    }

    fn vhost(id: &str, names: &[&str], routes: Vec<RouteRule>) -> VirtualHost {
        VirtualHost {
            id: id.to_string(),
            name: id.to_string(),
            server_names: names.iter().map(|s| s.to_string()).collect(),
            listen_port: 8000,
            headers: Default::default(),
            headers_always: Default::default(),
            error_redirects: Vec::new(),
            recursive_error_pages: false,
            rate_limit: None,
            limit_conn: None,
            allowed_ips: vec![],
            denied_ips: vec![],
            basic_auth: None,
            satisfy: Satisfy::All,
            tls: None,
            routes,
            error_pages: Default::default(),
            conditions: Vec::new(),
            rewrites: Vec::new(),
        }
    }

    fn compiled(vhosts: Vec<VirtualHost>) -> CompiledConfig {
        let cfg = FerrixConfig {
            vhosts,
            ..Default::default()
        };
        CompiledConfig::build(Arc::new(cfg))
    }

    fn matched_id<'a>(cfg: &'a CompiledConfig, vhost_index: usize, path: &str) -> Option<&'a str> {
        cfg.match_route(vhost_index, path).map(|m| {
            cfg.config.vhosts[vhost_index].routes[m.route_index]
                .id
                .as_str()
        })
    }

    #[test]
    fn caseless_file_systems_match_routes_in_any_case() {
        let routes = || {
            vec![
                route("root", "/", RouteMatchType::Prefix),
                route("private", "/private", RouteMatchType::Prefix),
                route("exact", "/Exact", RouteMatchType::Exact),
                route("regex", r"\.php$", RouteMatchType::Regex),
                route("api", "/api", RouteMatchType::Prefix),
                route("API", "/API", RouteMatchType::Prefix),
            ]
        };
        let build = |caseless| {
            let cfg = FerrixConfig {
                vhosts: vec![vhost("v", &["*"], routes())],
                ..Default::default()
            };
            CompiledConfig::build_for(Arc::new(cfg), caseless)
        };
        let any = build(true);
        assert_eq!(matched_id(&any, 0, "/PRIVATE/x"), Some("private"));
        assert_eq!(matched_id(&any, 0, "/PRIVATEER"), Some("root"));
        assert_eq!(matched_id(&any, 0, "/exact"), Some("exact"));
        assert_eq!(matched_id(&any, 0, "/a.PHP"), Some("regex"));
        assert_eq!(matched_id(&any, 0, "/api/x"), Some("api"));
        assert_eq!(matched_id(&any, 0, "/API/x"), Some("API"));
        let same = build(false);
        assert_eq!(matched_id(&same, 0, "/PRIVATE/x"), Some("root"));
        assert_eq!(matched_id(&same, 0, "/exact"), Some("root"));
        assert_eq!(matched_id(&same, 0, "/a.PHP"), Some("root"));
    }

    #[test]
    fn access_log_targets_disable_the_raw_fast_path() {
        let mut r = route("r", "/", RouteMatchType::Prefix);
        r.upstream_name = Some("default_backend".into());
        r.websocket_enabled = false;
        let mut cfg = FerrixConfig {
            vhosts: vec![vhost("v", &["*"], vec![r])],
            ..Default::default()
        };
        assert!(CompiledConfig::build(Arc::new(cfg.clone())).plain_proxy(0, 0));
        cfg.logging.access.targets = vec![crate::config::LogTarget::Stdout];
        assert!(!CompiledConfig::build(Arc::new(cfg)).plain_proxy(0, 0));
    }

    #[test]
    fn route_features_disable_the_raw_fast_path() {
        let plain = |r: RouteRule| {
            let mut r = r;
            r.upstream_name = Some("default_backend".into());
            r.websocket_enabled = false;
            compiled(vec![vhost("v", &["*"], vec![r])]).plain_proxy(0, 0)
        };
        let base = route("r", "/", RouteMatchType::Prefix);
        assert!(plain(base.clone()), "a bare proxy route uses the fast path");
        let mut r = base.clone();
        r.auth_request = Some(AuthRequestConfig::default());
        assert!(!plain(r));
        let mut r = base.clone();
        r.secure_link = Some(SecureLinkConfig::default());
        assert!(!plain(r));
        let mut r = base.clone();
        r.valid_referers = vec!["none".into()];
        assert!(!plain(r));
        let mut r = base.clone();
        r.rewrites = vec![RewriteRule {
            pattern: "^/a".into(),
            replacement: "/b".into(),
            flag: RewriteFlag::None,
        }];
        assert!(!plain(r));
        let mut r = base;
        r.mirror = vec!["http://m".into()];
        assert!(!plain(r));
    }

    #[test]
    fn equal_length_prefixes_elect_the_first_declared() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("primeira", "/aa", RouteMatchType::Prefix),
                route("segunda", "/bb", RouteMatchType::Prefix),
            ],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/aa"), Some("primeira"));
        assert_eq!(matched_id(&cfg, 0, "/bb"), Some("segunda"));
    }

    #[test]
    fn longest_prefix_wins_over_shorter() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("raiz", "/", RouteMatchType::Prefix),
                route("api", "/api", RouteMatchType::Prefix),
                route("api-v2", "/api/v2", RouteMatchType::Prefix),
            ],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/"), Some("raiz"));
        assert_eq!(matched_id(&cfg, 0, "/api"), Some("api"));
        assert_eq!(matched_id(&cfg, 0, "/api/v2/x"), Some("api-v2"));
    }

    #[test]
    fn safe_prefix_requires_segment_boundary() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("raiz", "/", RouteMatchType::Prefix),
                route("api", "/api", RouteMatchType::Prefix),
            ],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/api"), Some("api"));
        assert_eq!(matched_id(&cfg, 0, "/api/users"), Some("api"));

        assert_eq!(matched_id(&cfg, 0, "/apifoo"), Some("raiz"));
    }

    #[test]
    fn literal_prefix_reproduces_nginx_behaviour() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("raiz", "/", RouteMatchType::PrefixLiteral),
                route("api", "/api", RouteMatchType::PrefixLiteral),
            ],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/apifoo"), Some("api"));
    }

    #[test]
    fn trailing_slash_in_pattern_is_normalized() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![route("api", "/api/", RouteMatchType::Prefix)],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/api"), Some("api"));
        assert_eq!(matched_id(&cfg, 0, "/api/x"), Some("api"));
    }

    #[test]
    fn exact_match_beats_longer_prefix() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("prefixo", "/health/check", RouteMatchType::Prefix),
                route("exato", "/health", RouteMatchType::Exact),
            ],
        )]);

        let m = cfg.match_route(0, "/health").unwrap();
        assert_eq!(m.reason, RouteMatchReason::Exact);
        assert_eq!(matched_id(&cfg, 0, "/health"), Some("exato"));

        assert_eq!(matched_id(&cfg, 0, "/health/check"), Some("prefixo"));
    }

    #[test]
    fn regex_beats_plain_prefix() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("estatico", "/", RouteMatchType::Prefix),
                route("imagens", r"\.(png|jpg)$", RouteMatchType::Regex),
            ],
        )]);

        let m = cfg.match_route(0, "/fotos/a.png").unwrap();
        assert_eq!(m.reason, RouteMatchReason::Regex);
        assert_eq!(matched_id(&cfg, 0, "/fotos/a.png"), Some("imagens"));
        assert_eq!(matched_id(&cfg, 0, "/fotos/a.txt"), Some("estatico"));
    }

    #[test]
    fn priority_prefix_stops_regex_evaluation() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("assets", "/assets", RouteMatchType::PrefixPriority),
                route("imagens", r"\.(png|jpg)$", RouteMatchType::Regex),
            ],
        )]);

        let m = cfg.match_route(0, "/assets/a.png").unwrap();
        assert_eq!(m.reason, RouteMatchReason::PrefixPriority);
        assert_eq!(matched_id(&cfg, 0, "/assets/a.png"), Some("assets"));

        assert_eq!(matched_id(&cfg, 0, "/outro/a.png"), Some("imagens"));
    }

    #[test]
    fn first_declared_regex_wins() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![
                route("primeiro", r"\.png$", RouteMatchType::Regex),
                route("segundo", r"\.(png|gif)$", RouteMatchType::Regex),
            ],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/a.png"), Some("primeiro"));
        assert_eq!(matched_id(&cfg, 0, "/a.gif"), Some("segundo"));
    }

    #[test]
    fn case_insensitive_regex_matches_upper_case() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![route(
                "img",
                r"\.png$",
                RouteMatchType::RegexCaseInsensitive,
            )],
        )]);

        assert_eq!(matched_id(&cfg, 0, "/A.PNG"), Some("img"));
    }

    #[test]
    fn no_route_matches_returns_none() {
        let cfg = compiled(vec![vhost(
            "v",
            &["*"],
            vec![route("api", "/api", RouteMatchType::Prefix)],
        )]);

        assert!(cfg.match_route(0, "/outro").is_none());
    }

    #[test]
    fn exact_server_name_wins_over_wildcard() {
        let cfg = compiled(vec![
            vhost("curinga", &["*.exemplo.com"], vec![]),
            vhost("exato", &["www.exemplo.com"], vec![]),
        ]);

        let m = cfg.find_vhost("www.exemplo.com", 8000).unwrap();
        assert_eq!(m.reason, VHostMatchReason::Exact);
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "exato");
    }

    #[test]
    fn wildcard_prefix_matches_subdomain_only() {
        let cfg = compiled(vec![
            vhost("curinga", &["*.exemplo.com"], vec![]),
            vhost("fallback", &["*"], vec![]),
        ]);

        let m = cfg.find_vhost("api.exemplo.com", 8000).unwrap();
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "curinga");

        let m = cfg.find_vhost("exemplo.com", 8000).unwrap();
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "fallback");
    }

    #[test]
    fn longest_wildcard_prefix_wins() {
        let cfg = compiled(vec![
            vhost("curto", &["*.com"], vec![]),
            vhost("longo", &["*.exemplo.com"], vec![]),
        ]);

        let m = cfg.find_vhost("api.exemplo.com", 8000).unwrap();
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "longo");
    }

    #[test]
    fn wildcard_suffix_is_supported() {
        let cfg = compiled(vec![vhost("mail", &["mail.*"], vec![])]);

        let m = cfg.find_vhost("mail.exemplo.com", 8000).unwrap();
        assert_eq!(m.reason, VHostMatchReason::WildcardSuffix);
    }

    #[test]
    fn wildcard_prefix_beats_wildcard_suffix() {
        let cfg = compiled(vec![
            vhost("sufixo", &["mail.*"], vec![]),
            vhost("prefixo", &["*.exemplo.com"], vec![]),
        ]);

        let m = cfg.find_vhost("mail.exemplo.com", 8000).unwrap();
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "prefixo");
    }

    #[test]
    fn regex_server_name_is_matched_after_wildcards() {
        let cfg = compiled(vec![
            vhost("regex", &["~^app[0-9]+\\.exemplo\\.com$"], vec![]),
            vhost("catch", &["*"], vec![]),
        ]);

        let m = cfg.find_vhost("app42.exemplo.com", 8000).unwrap();
        assert_eq!(m.reason, VHostMatchReason::Regex);
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "regex");
    }

    #[test]
    fn host_matching_ignores_case_and_trailing_dot() {
        let cfg = compiled(vec![vhost("v", &["Exemplo.COM"], vec![])]);

        assert_eq!(
            cfg.find_vhost("exemplo.com.", 8000).unwrap().reason,
            VHostMatchReason::Exact
        );
    }

    #[test]
    fn falls_back_to_first_vhost_when_nothing_matches() {
        let cfg = compiled(vec![
            vhost("primeiro", &["a.com"], vec![]),
            vhost("segundo", &["b.com"], vec![]),
        ]);

        let m = cfg.find_vhost("desconhecido.com", 8000).unwrap();
        assert_eq!(m.reason, VHostMatchReason::Fallback);
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "primeiro");
    }

    #[test]
    fn listen_port_selects_between_hosts() {
        let mut a = vhost("porta-8000", &["exemplo.com"], vec![]);
        a.listen_port = 8000;
        let mut b = vhost("porta-9000", &["exemplo.com"], vec![]);
        b.listen_port = 9000;
        let cfg = compiled(vec![a, b]);

        let m = cfg.find_vhost("exemplo.com", 9000).unwrap();
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "porta-9000");
    }

    #[test]
    fn unknown_port_does_not_blackhole_traffic() {
        let cfg = compiled(vec![vhost("v", &["exemplo.com"], vec![])]);

        let m = cfg.find_vhost("exemplo.com", 12345).unwrap();
        assert_eq!(cfg.config.vhosts[m.vhost_index].id, "v");
    }

    #[test]
    fn empty_config_matches_nothing() {
        let cfg = compiled(vec![]);
        assert!(cfg.find_vhost("qualquer.com", 8000).is_none());
    }
}
