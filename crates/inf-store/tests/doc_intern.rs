//! M3-S04 store integration (ADR-0038 D3/D4): with the knob on, stored
//! tape bytes intern (attributed via `intern_bytes`), reads resolve
//! through the dict-aware cursors, and every canonical emission —
//! `json_freeze`, COPY — is the plain form, byte-identical to a store
//! with interning off.
#![cfg(all(feature = "doc", feature = "doc-intern-keys"))]
#![allow(clippy::disallowed_methods, reason = "test target: its own meter")]

use inf_doc::CanonicalDoc;
use inf_doc::MatchValue;
use inf_doc::model::{self, Value};
use inf_doc::path::EntryMeter;
use inf_foundation::time::Nanos;
use inf_store::{
    CopyResult, DocDomain, InstanceIssuer, JsonLogDecision, JsonSetOptions, StoreConfig,
};

fn now() -> Nanos {
    Nanos::from_millis(1)
}

/// Blob-tier document with heavily repeated keys (the interning shape).
fn wide_doc() -> Vec<u8> {
    let element = |i: i64| {
        Value::Obj(vec![
            ("identifier".into(), Value::I64(i)),
            ("display_name".into(), Value::Str(format!("row{i}"))),
        ])
    };
    model::encode(&Value::Arr((0..40).map(element).collect())).expect("encodes")
}

#[test]
fn interning_on_and_off_are_observationally_identical() {
    let doc = wide_doc();
    let mut issuer = InstanceIssuer::new();
    let mut keyspace_off = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut off = keyspace_off.db_mut(0);
    let mut keyspace_on = inf_store::Keyspace::new(
        StoreConfig { doc_intern_keys: true, ..StoreConfig::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut on = keyspace_on.db_mut(0);
    for store in [&mut off, &mut on] {
        store
            .json_set(
                b"k",
                &CanonicalDoc::validate(&doc).expect("canonical fixture"),
                JsonSetOptions::default(),
                now(),
            )
            .expect("set");
    }
    // The knob changes stored bytes (attributed), never observable state.
    assert_eq!(off.doc_domain().intern_bytes, 0);
    assert!(on.doc_domain().intern_bytes > 0, "table bytes attributed");
    assert!(
        on.doc_domain().tape_bytes < off.doc_domain().tape_bytes,
        "interned blob is strictly smaller"
    );
    // Cursor reads agree.
    for store in [&mut off, &mut on] {
        let read = store.json_get(b"k", now()).expect("doc").expect("present");
        let meter = &mut EntryMeter::new();
        let MatchValue::Arr(arr) = read.root else { panic!("array root") };
        assert_eq!(arr.len(meter), Ok(40));
        let Ok(Some(MatchValue::Obj(first))) = arr.index(0, meter) else { panic!("object") };
        assert!(matches!(first.get(b"identifier", meter), Ok(Some(MatchValue::I64(0)))));
    }
    // Canonical emissions are byte-identical (the E8 precondition).
    let frozen_off = off.json_freeze(b"k", now()).expect("doc").expect("present");
    let frozen_on = on.json_freeze(b"k", now()).expect("doc").expect("present");
    assert_eq!(frozen_off, doc);
    assert_eq!(frozen_on, doc, "freeze un-interns to the canonical plain form");
    assert_eq!(
        on.json_log_image_bytes(b"k", now()),
        Some(doc.len()),
        "durable admission reserves the plain emitted image, not interned storage"
    );
    let Some(JsonLogDecision::Full { idoc, .. }) = on.json_log_full(b"k", now()) else {
        panic!("document stages a full image")
    };
    assert_eq!(idoc.len(), doc.len());
    // COPY out of an interning store carries plain canonical bytes.
    assert_eq!(on.copy(b"k", b"c", false, now()).expect("copy"), CopyResult::Copied);
    assert_eq!(on.json_freeze(b"c", now()).expect("doc").expect("present"), doc);
    // Teardown drains both domains to zero — intern accounting included.
    for store in [&mut off, &mut on] {
        store.flush(now(), &mut issuer);
        assert_eq!(store.doc_domain(), DocDomain::default());
    }
}

#[test]
fn documents_without_winning_keys_stay_plain_under_the_knob() {
    let mut keyspace_s = inf_store::Keyspace::new(
        StoreConfig { doc_intern_keys: true, ..StoreConfig::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut s = keyspace_s.db_mut(0);
    let doc = model::encode(&Value::Obj(vec![(
        "solo".into(),
        Value::Str("x".repeat(700)), // blob tier, single-use key
    )]))
    .expect("encodes");
    s.json_set(
        b"k",
        &CanonicalDoc::validate(&doc).expect("canonical fixture"),
        JsonSetOptions::default(),
        now(),
    )
    .expect("set");
    let d = s.doc_domain();
    assert_eq!(d.intern_bytes, 0, "no winner ⇒ stored plain");
    assert_eq!(d.tape_bytes, doc.len() as u64);
    assert_eq!(s.json_freeze(b"k", now()).expect("doc").expect("present"), doc);
}

/// Review of 2026-08-30, F-L10-05 (report C12): the store-level twin of
/// the writer bound. A document whose winning-key table would exceed
/// the `u16` count field once stored an unreadable interned tape (the
/// next `json_get` reached `split_dict(..).expect(..)` — a cell panic on
/// an acked write, reproducible after restart because the bytes were in
/// the record). With the bound the store keeps it plain and every read
/// path serves it.
#[test]
fn oversized_intern_table_stays_readable() {
    let distinct = usize::from(u16::MAX) + 1;
    let obj = || Value::Obj((0..distinct).map(|i| (format!("{i:04x}"), Value::I64(0))).collect());
    let doc = model::encode(&Value::Arr(vec![obj(), obj(), obj(), obj()])).expect("encodes");
    let mut keyspace_on = inf_store::Keyspace::new(
        StoreConfig { doc_intern_keys: true, ..StoreConfig::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut on = keyspace_on.db_mut(0);
    on.json_set(
        b"k",
        &CanonicalDoc::validate(&doc).expect("canonical fixture"),
        JsonSetOptions::default(),
        now(),
    )
    .expect("set");
    assert_eq!(on.doc_domain().intern_bytes, 0, "no table representable — stored plain");
    let read = on.json_get(b"k", now()).expect("doc").expect("present");
    let MatchValue::Arr(arr) = read.root else { panic!("array root") };
    assert_eq!(arr.len(&mut EntryMeter::new()), Ok(4));
    let frozen = on.json_freeze(b"k", now()).expect("doc").expect("present");
    assert_eq!(frozen, doc, "canonical emission is the plain input");
}
