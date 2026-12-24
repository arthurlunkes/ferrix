use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;

use crate::config::UpstreamTarget;

/// The same client always starts at the same target.
pub(super) fn order(pool: &mut [&UpstreamTarget], client_ip: IpAddr) {
    let mut hasher = DefaultHasher::new();
    client_ip.hash(&mut hasher);
    pool.rotate_left((hasher.finish() as usize) % pool.len());
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use crate::config::LoadBalanceAlgorithm;

    #[test]
    fn ip_hash_is_stable_for_the_same_client() {
        let m = manager();
        let mut p = pool("p", vec![target("a"), target("b"), target("c")]);
        p.algorithm = LoadBalanceAlgorithm::IpHash;

        let first = m.select_targets(&p, ip("10.0.0.1"))[0].url.clone();
        for _ in 0..10 {
            assert_eq!(m.select_targets(&p, ip("10.0.0.1"))[0].url, first);
        }
    }

    #[test]
    fn ip_hash_separates_different_clients() {
        let m = manager();
        let mut p = pool("p", vec![target("a"), target("b"), target("c")]);
        p.algorithm = LoadBalanceAlgorithm::IpHash;

        let chosen: std::collections::HashSet<String> = (0..40)
            .map(|i| {
                m.select_targets(&p, ip(&format!("10.0.0.{}", i)))[0]
                    .url
                    .clone()
            })
            .collect();

        assert!(chosen.len() > 1, "o hash deveria espalhar entre servidores");
    }
}
