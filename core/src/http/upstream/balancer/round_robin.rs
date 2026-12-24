use crate::config::UpstreamTarget;

/// Each request starts at the next target.
pub(super) fn order(pool: &mut [&UpstreamTarget], next: impl Fn(usize) -> usize) {
    pool.rotate_left(next(pool.len()));
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;

    #[test]
    fn round_robin_advances_each_call() {
        let m = manager();
        let p = pool("p", vec![target("a"), target("b"), target("c")]);

        assert_eq!(m.select_targets(&p, ip("1.1.1.1"))[0].url, "a");
        assert_eq!(m.select_targets(&p, ip("1.1.1.1"))[0].url, "b");
        assert_eq!(m.select_targets(&p, ip("1.1.1.1"))[0].url, "c");
        assert_eq!(m.select_targets(&p, ip("1.1.1.1"))[0].url, "a");
    }
}
