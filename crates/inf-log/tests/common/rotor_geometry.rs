//! The log geometry of a rotor-only integration test, stated once for this
//! crate's tests. A test includes this file by `#[path]` rather than through
//! `support`, so it does not compile the runtime harness it never drives.

use inf_log::{
    DEFAULT_STAGING_BYTES, LogGeometry, SegmentConfig, StagingConfig, max_staging_capacity_bytes,
};

/// The rotor's checked geometry: the largest ring the segment holds, at most
/// 4 MiB (the harness rule, ADR-0221 D3).
pub fn geometry(segment: SegmentConfig) -> LogGeometry {
    let capacity = max_staging_capacity_bytes(segment).min(DEFAULT_STAGING_BYTES);
    LogGeometry::new(StagingConfig::with_capacity(capacity), segment).expect("the test's geometry")
}
