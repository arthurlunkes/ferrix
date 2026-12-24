//! Chooses the order in which the targets of an upstream are tried. Each algorithm has its
//! own module, like nginx's `ngx_http_upstream_*_module.c`; `hash.rs` has the consistent one.

mod ip_hash;
mod least_conn;
mod least_time;
mod random;
mod round_robin;
mod weighted;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use crate::config::{LoadBalanceAlgorithm, UpstreamConfig, UpstreamTarget};
use crate::health::HealthChecker;
use crate::http::upstream::hash::HashRing;

pub struct UpstreamPoolManager {
    rr_indices: RwLock<HashMap<String, AtomicUsize>>,

    active_connections: RwLock<HashMap<String, Arc<AtomicI64>>>,
    latency_us: RwLock<HashMap<String, Arc<AtomicI64>>>,
    health_checker: Arc<HealthChecker>,
}

impl UpstreamPoolManager {
    pub fn new(health_checker: Arc<HealthChecker>) -> Self {
        Self {
            rr_indices: RwLock::new(HashMap::new()),
            active_connections: RwLock::new(HashMap::new()),
            latency_us: RwLock::new(HashMap::new()),
            health_checker,
        }
    }

    fn get_target_conn_counter(&self, target_url: &str) -> Arc<AtomicI64> {
        if let Ok(map) = self.active_connections.read() {
            if let Some(counter) = map.get(target_url) {
                return counter.clone();
            }
        }
        let mut map = match self.active_connections.write() {
            Ok(m) => m,
            Err(_) => return Arc::new(AtomicI64::new(0)),
        };
        map.entry(target_url.to_string())
            .or_insert_with(|| Arc::new(AtomicI64::new(0)))
            .clone()
    }

    fn latency_cell(&self, target_url: &str) -> Arc<AtomicI64> {
        if let Some(c) = self
            .latency_us
            .read()
            .ok()
            .and_then(|m| m.get(target_url).cloned())
        {
            return c;
        }
        match self.latency_us.write() {
            Ok(mut m) => m
                .entry(target_url.to_string())
                .or_insert_with(|| Arc::new(AtomicI64::new(0)))
                .clone(),
            Err(_) => Arc::new(AtomicI64::new(0)),
        }
    }

    pub fn record_latency(&self, target_url: &str, ms: f64) {
        let cell = self.latency_cell(target_url);
        let sample = (ms * 1000.0) as i64;
        let old = cell.load(Ordering::Relaxed);
        let new = if old == 0 {
            sample
        } else {
            old + (sample - old) / 8
        };
        cell.store(new.max(1), Ordering::Relaxed);
    }

    pub fn avg_latency_us(&self, target_url: &str) -> i64 {
        self.latency_cell(target_url).load(Ordering::Relaxed)
    }

    pub fn inc_conn(&self, target_url: &str) {
        self.get_target_conn_counter(target_url)
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn dec_conn(&self, target_url: &str) {
        self.get_target_conn_counter(target_url)
            .fetch_sub(1, Ordering::Relaxed);
    }

    pub fn active_conns(&self, target_url: &str) -> i64 {
        self.get_target_conn_counter(target_url)
            .load(Ordering::Relaxed)
    }

    fn is_available(&self, target: &UpstreamTarget) -> bool {
        if !self.health_checker.is_healthy(&target.url) {
            return false;
        }
        match target.max_conns {
            Some(max) if max > 0 => self.active_conns(&target.url) < max as i64,
            _ => true,
        }
    }

    pub fn select_targets_hashed<'a>(
        &self,
        upstream: &'a UpstreamConfig,
        ring: &HashRing,
        hash: u64,
    ) -> Vec<&'a UpstreamTarget> {
        let usable = |t: &&UpstreamTarget| !t.down && self.is_available(t);
        let mut out: Vec<&UpstreamTarget> = ring
            .order(hash)
            .into_iter()
            .filter_map(|i| upstream.targets.get(i))
            .filter(usable)
            .collect();
        out.extend(upstream.targets.iter().filter(|t| t.backup).filter(usable));
        if out.is_empty() {
            out.extend(
                ring.order(hash)
                    .into_iter()
                    .filter_map(|i| upstream.targets.get(i))
                    .filter(|t| !t.down),
            );
        }
        out
    }

    pub fn select_targets<'a>(
        &self,
        upstream: &'a UpstreamConfig,
        client_ip: IpAddr,
    ) -> Vec<&'a UpstreamTarget> {
        let live = || upstream.targets.iter().filter(|t| !t.down);
        if live().next().is_none() {
            return Vec::new();
        }

        let primary: Vec<&UpstreamTarget> = live()
            .filter(|t| !t.backup && self.is_available(t))
            .collect();

        let backups: Vec<&UpstreamTarget> = live()
            .filter(|t| t.backup && self.is_available(t))
            .collect();

        if !primary.is_empty() {
            let mut ordered = self.order_by_algorithm(upstream, primary, client_ip);

            ordered.extend(backups);
            return ordered;
        }

        if !backups.is_empty() {
            return self.order_by_algorithm(upstream, backups, client_ip);
        }

        self.order_by_algorithm(upstream, live().collect(), client_ip)
    }

    fn next_rr_index(&self, pool_name: &str, len: usize) -> usize {
        if len == 0 {
            return 0;
        }

        if let Ok(map) = self.rr_indices.read() {
            if let Some(counter) = map.get(pool_name) {
                return counter.fetch_add(1, Ordering::Relaxed) % len;
            }
        }
        let mut map = match self.rr_indices.write() {
            Ok(m) => m,
            Err(_) => return 0,
        };
        let counter = map
            .entry(pool_name.to_string())
            .or_insert_with(|| AtomicUsize::new(0));
        counter.fetch_add(1, Ordering::Relaxed) % len
    }

    fn order_by_algorithm<'a>(
        &self,
        upstream: &UpstreamConfig,
        mut pool: Vec<&'a UpstreamTarget>,
        client_ip: IpAddr,
    ) -> Vec<&'a UpstreamTarget> {
        if pool.len() <= 1 {
            return pool;
        }

        match upstream.algorithm {
            LoadBalanceAlgorithm::RoundRobin => {
                round_robin::order(&mut pool, |n| self.next_rr_index(&upstream.name, n))
            }
            LoadBalanceAlgorithm::WeightedRoundRobin => {
                weighted::order(&mut pool, |n| self.next_rr_index(&upstream.name, n))
            }
            LoadBalanceAlgorithm::LeastConn => {
                least_conn::order(&mut pool, |t| self.active_conns(&t.url))
            }
            LoadBalanceAlgorithm::LeastTime => {
                let idx = self.next_rr_index(&upstream.name, pool.len());
                least_time::order(&mut pool, idx, |t| {
                    (self.avg_latency_us(&t.url), self.active_conns(&t.url))
                })
            }
            LoadBalanceAlgorithm::IpHash | LoadBalanceAlgorithm::ConsistentHash => {
                ip_hash::order(&mut pool, client_ip)
            }
            LoadBalanceAlgorithm::Random => random::order(&mut pool),
        }
        pool
    }
}

#[cfg(test)]
mod testing {
    use super::*;

    pub(super) fn target(url: &str) -> UpstreamTarget {
        UpstreamTarget {
            url: url.to_string(),
            weight: 1,
            max_fails: 3,
            fail_timeout_secs: 10,
            backup: false,
            down: false,
            max_conns: None,
        }
    }

    pub(super) fn pool(name: &str, targets: Vec<UpstreamTarget>) -> UpstreamConfig {
        UpstreamConfig {
            name: name.to_string(),
            algorithm: LoadBalanceAlgorithm::RoundRobin,
            targets,
            health_check: None,
            verify_tls: true,
            hash_key: None,
            host_header: None,
            sticky: None,
            tls: None,
        }
    }

    pub(super) fn manager() -> UpstreamPoolManager {
        UpstreamPoolManager::new(Arc::new(HealthChecker::new()))
    }

    pub(super) fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    pub(super) fn urls<'a>(targets: &[&'a UpstreamTarget]) -> Vec<&'a str> {
        targets.iter().map(|t| t.url.as_str()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;

    #[test]
    fn every_candidate_is_offered_for_failover() {
        let m = manager();
        let p = pool("p", vec![target("a"), target("b"), target("c")]);
        let selected = m.select_targets(&p, ip("1.1.1.1"));

        assert_eq!(selected.len(), 3);
        assert_eq!(urls(&selected), vec!["a", "b", "c"]);
    }

    #[test]
    fn down_targets_are_excluded() {
        let m = manager();
        let mut fora = target("b");
        fora.down = true;
        let p = pool("p", vec![target("a"), fora, target("c")]);

        let selected = m.select_targets(&p, ip("1.1.1.1"));
        assert_eq!(selected.len(), 2);
        assert!(!urls(&selected).contains(&"b"));
    }

    #[test]
    fn all_down_yields_no_candidates() {
        let m = manager();
        let mut a = target("a");
        a.down = true;
        let p = pool("p", vec![a]);

        assert!(m.select_targets(&p, ip("1.1.1.1")).is_empty());
    }

    #[test]
    fn backup_is_only_reached_after_the_regular_servers() {
        let m = manager();
        let mut reserva = target("reserva");
        reserva.backup = true;
        let p = pool("p", vec![target("a"), reserva]);

        let selected = m.select_targets(&p, ip("1.1.1.1"));
        assert_eq!(urls(&selected), vec!["a", "reserva"]);
    }

    #[test]
    fn backup_takes_over_when_every_regular_server_is_out() {
        let m = manager();
        let mut principal = target("a");
        principal.down = true;
        let mut reserva = target("reserva");
        reserva.backup = true;
        let p = pool("p", vec![principal, reserva]);

        let selected = m.select_targets(&p, ip("1.1.1.1"));
        assert_eq!(urls(&selected), vec!["reserva"]);
    }

    #[test]
    fn max_conns_takes_a_saturated_server_out_of_rotation() {
        let m = manager();
        let mut limitado = target("limitado");
        limitado.max_conns = Some(1);
        let p = pool("p", vec![limitado, target("livre")]);

        m.inc_conn("limitado");
        let selected = m.select_targets(&p, ip("1.1.1.1"));
        assert_eq!(urls(&selected), vec!["livre"]);

        m.dec_conn("limitado");
        assert_eq!(m.select_targets(&p, ip("1.1.1.1")).len(), 2);
    }

    #[test]
    fn saturated_pool_still_gets_tried_as_a_last_resort() {
        let m = manager();
        let mut limitado = target("unico");
        limitado.max_conns = Some(1);
        let p = pool("p", vec![limitado]);

        m.inc_conn("unico");
        assert_eq!(urls(&m.select_targets(&p, ip("1.1.1.1"))), vec!["unico"]);
    }

    #[test]
    fn empty_pool_yields_nothing() {
        let m = manager();
        assert!(m
            .select_targets(&pool("p", vec![]), ip("1.1.1.1"))
            .is_empty());
    }

    #[test]
    fn single_target_pool_is_returned_as_is() {
        let m = manager();
        let p = pool("p", vec![target("unico")]);
        assert_eq!(urls(&m.select_targets(&p, ip("1.1.1.1"))), vec!["unico"]);
    }

    #[test]
    fn connection_counter_tracks_up_and_down() {
        let m = manager();
        assert_eq!(m.active_conns("x"), 0);
        m.inc_conn("x");
        m.inc_conn("x");
        assert_eq!(m.active_conns("x"), 2);
        m.dec_conn("x");
        assert_eq!(m.active_conns("x"), 1);
    }
}
