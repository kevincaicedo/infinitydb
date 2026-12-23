//! The build profile keeps what a crate's tests check. The workspace manifest
//! builds the packages of its `[profile.dev.package.*]` tables optimized in the
//! dev and test profiles, and rustc drops debug assertions and overflow checks
//! above opt-level 0 unless cargo asks for them; every `debug_assert!` of the
//! crate and every arithmetic step its tests reach would then pass unchecked.
//! These two tests are red in any build of the crate without either, whatever
//! key turned it off. Each such package of ours includes this file in its unit
//! tests; `bins/inf-sim/tests/lanes.rs` pairs the tables with the includes.

#[test]
#[allow(
    clippy::assertions_on_constants,
    reason = "the constant is the build's setting, and it is what this test judges"
)]
fn keeps_debug_assertions() {
    assert!(
        cfg!(debug_assertions),
        "{} was built without debug assertions",
        env!("CARGO_PKG_NAME")
    );
}

/// Both operands pass through `black_box`, so the compiler can neither fold
/// the sum nor prove it overflows: only the run-time check panics.
#[test]
#[should_panic(expected = "attempt to add with overflow")]
fn keeps_overflow_checks() {
    let sum = std::hint::black_box(u8::MAX) + std::hint::black_box(1);
    std::hint::black_box(sum);
}
