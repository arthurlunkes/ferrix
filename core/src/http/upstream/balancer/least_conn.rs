use crate::config::UpstreamTarget;

/// The target with the fewest active connections comes first.
pub(super) fn order(pool: &mut [&UpstreamTarget], active: impl Fn(&UpstreamTarget) -> i64) {
    pool.sort_by_cached_key(|t| active(t));
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use crate::config::LoadBalanceAlgorithm;

    #[test]
    fn least_conn_prefers_the_idle_server() {
        let m = manager();
        let mut p = pool("p", vec![target("ocupado"), target("ocioso")]);
        p.algorithm = LoadBalanceAlgorithm::LeastConn;

        m.inc_conn("ocupado");
        m.inc_conn("ocupado");
        assert_eq!(m.select_targets(&p, ip("1.1.1.1"))[0].url, "ocioso");
    }
}
