//! Catalog-payload fuzz (M4.5-S03, ADR-0216 D11, L9): the `META` payload
//! decoder grew the v3 index section, so the whole decoder gets its
//! target in the same PR. Laws:
//!
//! - **Totality:** `NsCatalog::decode` never panics on arbitrary bytes —
//!   every refusal is a typed [`CatalogError`].
//! - **Normalization fixpoint:** for accepted input, `encode` is a
//!   normalizer (v1 upgrades, pristine index sections drop to v2) and
//!   re-decoding the normalized bytes reproduces the same catalog:
//!   `decode(encode(decode(b))) == decode(b)`.
//! - **Version pivot:** the normalized payload is v5 exactly when an
//!   entry sets its path entry limit (ADR-0244 D5), else v4 exactly when a
//!   drop tombstone is live (ADR-0100 D1), else v3 exactly when the index
//!   feature has been used (ADR-0216 D11.2), v2 otherwise: a payload with
//!   no limited entry is never written as v5.
//! - **The limit's range:** every decoded limit is 1 to
//!   `NS_PATH_ENTRIES_MAX`, as the one constructor holds it.

#![no_main]

use libfuzzer_sys::fuzz_target;

use inf_store::{NS_PATH_ENTRIES_MAX, NsCatalog};

fuzz_target!(|data: &[u8]| {
    let Ok(decoded) = NsCatalog::decode(data) else {
        return; // typed rejection — panics are the bug
    };
    let normalized = decoded.encode();
    let limits = decoded.entries.iter().filter_map(|entry| entry.path_entries_max);
    for limit in limits.clone() {
        assert!((1..=NS_PATH_ENTRIES_MAX).contains(&limit.get()), "a decoded limit is in range");
    }
    let expected_version = if limits.count() > 0 {
        5
    } else if !decoded.dropped.is_empty() {
        4
    } else if decoded.index.is_pristine() {
        2
    } else {
        3
    };
    let pivot = "the ADR-0244 D5 / ADR-0216 D11.2 / ADR-0100 D1 version pivot";
    assert_eq!(normalized[0], expected_version, "{pivot}");
    let reencoded = NsCatalog::decode(&normalized).expect("normalized bytes decode");
    assert_eq!(reencoded, decoded, "encode is a normalizer, not a mutator");
    assert_eq!(reencoded.encode(), normalized, "normalization is a fixpoint");
});
