//! The keyed rows' route draw, one copy for the two benches that replay it:
//! `cold_path`'s counter legs and `executor_ab`'s keyed rows complete their
//! routes in one order, so a row and its legs read the same stream.

/// The draw's fixed seed: every counter leg, its twin and its walk depth
/// replay one stream.
pub const ROUTE_SEED: u64 = 11;

/// The ops run before the counted loop, in live counts: a live key outlives
/// them with probability e⁻⁸, so the live set is the draw's steady one.
pub const ROUTE_WARM_UP: u64 = 8;
