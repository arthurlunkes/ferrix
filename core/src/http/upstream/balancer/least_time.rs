use crate::config::UpstreamTarget;

/// The lowest latency times active connections comes first; `start` breaks ties in turns.
/// `load` returns the average latency and the active connections of a target.
pub(super) fn order(
    pool: &mut [&UpstreamTarget],
    start: usize,
    load: impl Fn(&UpstreamTarget) -> (i64, i64),
) {
    pool.rotate_left(start);
    pool.sort_by_cached_key(|t| {
        let (latency, active) = load(t);
        latency.saturating_mul(active.max(0) + 1)
    });
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use crate::config::LoadBalanceAlgorithm;

    #[test]
    fn least_time_prefers_the_fastest_target() {
        let m = manager();
        let mut p = pool("p", vec![target("slow"), target("fast"), target("new")]);
        p.algorithm = LoadBalanceAlgorithm::LeastTime;
        m.record_latency("slow", 80.0);
        m.record_latency("fast", 5.0);
        assert_eq!(urls(&m.select_targets(&p, ip("1.1.1.1")))[0], "new");
        m.record_latency("new", 40.0);
        assert_eq!(
            urls(&m.select_targets(&p, ip("1.1.1.1"))),
            vec!["fast", "new", "slow"]
        );
        for _ in 0..20 {
            m.inc_conn("fast");
        }
        assert_eq!(urls(&m.select_targets(&p, ip("1.1.1.1")))[0], "new");
    }
}
