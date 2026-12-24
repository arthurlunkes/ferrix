use crate::config::UpstreamTarget;

/// Out of every `sum(weight)` requests, each target comes first `weight` times.
pub(super) fn order(pool: &mut [&UpstreamTarget], next: impl Fn(usize) -> usize) {
    let weight = |t: &UpstreamTarget| t.weight.max(1) as usize;
    let mut pick = next(pool.iter().map(|t| weight(t)).sum());
    let mut first = 0;
    for (i, t) in pool.iter().enumerate() {
        if pick < weight(t) {
            first = i;
            break;
        }
        pick -= weight(t);
    }
    // The others keep their order.
    pool[..=first].rotate_right(1);
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use crate::config::LoadBalanceAlgorithm;

    #[test]
    fn weighted_round_robin_favours_the_heavier_server() {
        let m = manager();
        let mut pesado = target("pesado");
        pesado.weight = 3;
        let mut p = pool("p", vec![pesado, target("leve")]);
        p.algorithm = LoadBalanceAlgorithm::WeightedRoundRobin;

        let mut pesado_count = 0;
        for _ in 0..40 {
            if m.select_targets(&p, ip("1.1.1.1"))[0].url == "pesado" {
                pesado_count += 1;
            }
        }

        assert!(
            pesado_count > 22,
            "esperava predominância do peso 3, veio {}",
            pesado_count
        );
    }

    #[test]
    fn weighted_still_offers_every_server_for_failover() {
        let m = manager();
        let mut pesado = target("pesado");
        pesado.weight = 5;
        let mut p = pool("p", vec![pesado, target("leve")]);
        p.algorithm = LoadBalanceAlgorithm::WeightedRoundRobin;

        let selected = m.select_targets(&p, ip("1.1.1.1"));
        assert_eq!(selected.len(), 2);
    }
}
