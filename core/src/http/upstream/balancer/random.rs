use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::UpstreamTarget;

pub(super) fn order(pool: &mut [&UpstreamTarget]) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as usize;
    pool.rotate_left(nanos % pool.len());
}
