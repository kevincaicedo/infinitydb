//! M3-S17 document durability contracts: deterministic cadence, modular
//! exactly-once replay, typed checkpoint images, and version-bearing state
//! digests (ADR-0043 D5–D7).
#![allow(
    clippy::disallowed_methods,
    reason = "test target: each call starts its own entry meter, not cell code"
)]
#![cfg(feature = "doc")]

use inf_doc::apply::{ApplyError, ApplyOp, Number};
use inf_doc::limits::DEPTH_MAX;
use inf_doc::model::{self, Value};
use inf_doc::path::{EntryMeter, EvalLimits, compile, eval};
use inf_doc::{CanonicalDoc, HEADER_LEN, JsonParser, TapeDoc, encode_apply_op};
use inf_foundation::time::Nanos;
use inf_log::{DOC_VERSION_MASK, DocLineage, FsyncClass, NsId, RecordView};
use inf_store::NoSpill;
use inf_store::{
    CheckpointImage, ExpireCond, InternalDeadline, JsonLogDecision, JsonScalarPatch,
    JsonSetOptions, Keyspace, NsMode, NsSpec, ReplayError, ReplayOutcome, StoreConfig, Ttl,
    WallAnchor,
};

const NOW: Nanos = Nanos::from_millis(1);
const NS: NsId = NsId(16);
const ANCHOR: WallAnchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
const LINEAGE: DocLineage = DocLineage::FIRST;
const LINEAGE_2: DocLineage = match DocLineage::new(2) {
    Some(lineage) => lineage,
    None => unreachable!(),
};
const LINEAGE_3: DocLineage = match DocLineage::new(3) {
    Some(lineage) => lineage,
    None => unreachable!(),
};

fn set_doc(store: &mut inf_store::StoreMut<'_>, key: &[u8], idoc: &[u8]) {
    store
        .json_set(
            key,
            &CanonicalDoc::validate(idoc).expect("canonical fixture"),
            JsonSetOptions::default(),
            NOW,
        )
        .expect("set");
}

fn durable_keyspace() -> Keyspace {
    durable_keyspace_at(None)
}

/// [`durable_keyspace`] whose namespace is created at `limit`.
fn durable_keyspace_at(limit: Option<inf_store::PathEntriesMax>) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.ns_create(
        NsSpec {
            id: NS,
            name: b"docs".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: limit,
        },
        &census,
    )
    .expect("namespace");
    ks
}

#[test]
fn cadence_substitutes_one_full_at_count_and_byte_boundaries() {
    let idoc = model::encode(&Value::Obj(vec![
        ("n".into(), Value::F64(1.5)),
        ("pad".into(), Value::Str("x".repeat(5_000))),
    ]))
    .expect("fixture");
    let mut keyspace_store = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut store = keyspace_store.db_mut(0);
    set_doc(&mut store, b"doc", &idoc);
    let program = compile(b"$.n").expect("path");
    let op = ApplyOp::NumIncrBy(Number::F64(0.25));

    for mutation in 1..=64 {
        assert!(matches!(
            store.json_patch_scalar(b"doc", &program, &op, NOW),
            Ok(Some(JsonScalarPatch::Number(_)))
        ));
        let decision =
            store.json_log_delta_decision(b"doc", 32, 9, NOW).expect("document remains live");
        if mutation < 64 {
            assert!(matches!(decision, JsonLogDecision::Delta { .. }));
        } else {
            let JsonLogDecision::Full { version, idoc, .. } = decision else {
                panic!("the 64th delta is replaced by one full image")
            };
            assert_eq!(version, 65);
            assert_eq!(idoc, store.json_freeze(b"doc", NOW).unwrap().unwrap());
        }
    }

    // A full resets cadence: the next mutation is a delta again.
    store.json_patch_scalar(b"doc", &program, &op, NOW).unwrap();
    assert!(matches!(
        store.json_log_delta_decision(b"doc", 32, 9, NOW),
        Some(JsonLogDecision::Delta { base_version: 65, .. })
    ));

    // The byte-ratio arm independently substitutes a full image.
    let mut keyspace_second = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut second = keyspace_second.db_mut(0);
    set_doc(&mut second, b"doc", &idoc);
    second.json_patch_scalar(b"doc", &program, &op, NOW).unwrap();
    let bytes = second.json_log_image_bytes(b"doc", NOW).expect("canonical size");
    assert!(matches!(
        second.json_log_delta_decision(b"doc", bytes, 9, NOW),
        Some(JsonLogDecision::Full { version: 2, .. })
    ));

    // A single operand at least as large as the document is never called
    // a delta even when accumulated bytes are still below the threshold.
    let mut keyspace_third = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut third = keyspace_third.db_mut(0);
    set_doc(&mut third, b"doc", &idoc);
    third.json_patch_scalar(b"doc", &program, &op, NOW).unwrap();
    assert!(matches!(
        third.json_log_delta_decision(b"doc", 1, bytes, NOW),
        Some(JsonLogDecision::Full { version: 2, .. })
    ));
}

#[test]
fn delete_recreate_allocates_a_fresh_monotonic_lineage() {
    let idoc = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let mut keyspace_store = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut store = keyspace_store.db_mut(0);
    set_doc(&mut store, b"doc", &idoc);
    let Some(JsonLogDecision::Full { lineage: first, .. }) = store.json_log_full(b"doc", NOW)
    else {
        panic!("document full")
    };
    assert!(store.del(b"doc", NOW));
    set_doc(&mut store, b"doc", &idoc);
    let Some(JsonLogDecision::Full { lineage: second, .. }) = store.json_log_full(b"doc", NOW)
    else {
        panic!("document full")
    };
    assert!(second > first, "a key incarnation never reuses delta identity");
}

/// A flush replaces the store's arenas, not its lineage (ADR-0043 D6): a
/// document recreated after `FLUSH*` at the same key and size must not
/// reproduce the flushed incarnation's `(lineage, version)`. Red when the
/// flush rebuilds the document store from its constructor, whose lineage
/// restarts at the first.
#[test]
fn a_flush_never_reissues_a_lineage() {
    let idoc = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let mut keyspace = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut store = keyspace.db_mut(0);
    set_doc(&mut store, b"doc", &idoc);
    let Some(JsonLogDecision::Full { lineage: first, .. }) = store.json_log_full(b"doc", NOW)
    else {
        panic!("document full")
    };
    keyspace.flush_all(NOW);
    let mut store = keyspace.db_mut(0);
    assert!(store.json_log_full(b"doc", NOW).is_none(), "the flush emptied the store");
    set_doc(&mut store, b"doc", &idoc);
    let Some(JsonLogDecision::Full { lineage: second, .. }) = store.json_log_full(b"doc", NOW)
    else {
        panic!("document full")
    };
    assert!(second > first, "a flushed store never reissues a document lineage");
}

#[test]
fn replay_rule_handles_wrap_stale_missing_and_gap() {
    let initial = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let op = ApplyOp::NumIncrBy(Number::I64(1));
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&op, &mut operand) as u8;
    let mut ks = durable_keyspace();

    let full = RecordView::DocFull {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE,
        version: DOC_VERSION_MASK,
        idoc: &initial,
    };
    assert_eq!(
        inf_store::drive_record(&mut ks, &full, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::Applied
    );
    let wrap = RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE,
        base_version: DOC_VERSION_MASK,
        match_count: 1,
        post_len: initial.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    assert_eq!(
        inf_store::drive_record(&mut ks, &wrap, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::Applied
    );
    assert_eq!(
        ks.ns_store_mut(NS).unwrap().json_get(b"doc", NOW).unwrap().unwrap().version,
        0,
        "u24 version wraps exactly"
    );
    assert_eq!(
        inf_store::drive_record(&mut ks, &wrap, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::DroppedDocDelta,
        "behind a document the tail wrote, no image holds the delta, across wrap too"
    );
    let image =
        RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 0, idoc: &initial };
    let mut loaded = durable_keyspace();
    inf_store::drive_record(&mut loaded, &image, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap();
    assert_eq!(
        inf_store::drive_record(&mut loaded, &wrap, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::SkippedDocDeltaStale,
        "a delta the checkpoint's image holds is stale across wrap"
    );

    let missing = RecordView::DocDelta {
        ns: NS,
        key: b"missing",
        lineage: LINEAGE,
        base_version: 1,
        match_count: 1,
        post_len: initial.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    assert_eq!(
        inf_store::drive_record(&mut ks, &missing, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::SkippedDocDeltaMissing
    );

    let gap = RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE,
        base_version: 1,
        match_count: 1,
        post_len: initial.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    assert!(matches!(
        inf_store::drive_record(&mut ks, &gap, NOW, ANCHOR, &mut NoSpill, u64::MAX),
        Err(ReplayError::CorruptDocument("document delta base version is ahead"))
    ));
}

/// A delta behind its document is quiet only where the checkpoint's image may
/// hold it: the walk that took the image passed the delta, in the same life
/// (ADR-0043 A1.4). Every other is an acknowledged write lost, and said.
#[test]
fn a_stale_delta_is_quiet_only_behind_a_checkpoints_image_in_its_life() {
    const CHECKPOINT: u32 = 3;
    let quiet = ReplayOutcome::SkippedDocDeltaStale;
    let lost = ReplayOutcome::DroppedDocDelta;
    let rows: [(&str, Option<u32>, u32, ReplayOutcome); 4] = [
        ("the checkpoint's image, its own life", None, CHECKPOINT, quiet),
        ("the checkpoint's image, a later life", None, CHECKPOINT + 1, lost),
        ("a tail image, one life", Some(CHECKPOINT), CHECKPOINT, lost),
        ("a tail image, a later life", Some(CHECKPOINT), CHECKPOINT + 1, lost),
    ];
    let document = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let image = RecordView::DocFull {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE_2,
        version: 5,
        idoc: &document,
    };
    let behind = |(lineage, base_version)| RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage,
        base_version,
        match_count: 1,
        post_len: document.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    for (name, image_life, delta_life, wanted) in rows {
        // Behind by its version, and behind by its document's life.
        for at in [(LINEAGE_2, 4), (LINEAGE, 5)] {
            let mut ks = durable_keyspace();
            if let Some(life) = image_life {
                ks.replay_frame(life);
            }
            inf_store::drive_record(&mut ks, &image, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap();
            ks.replay_frame(CHECKPOINT);
            ks.replay_frame(delta_life);
            let outcome =
                inf_store::drive_record(&mut ks, &behind(at), NOW, ANCHOR, &mut NoSpill, u64::MAX);
            let said = ks.replay_findings();
            let named: &[&[u8]] = if wanted == lost { &[b"doc"] } else { &[] };
            assert_eq!(outcome.unwrap(), wanted, "{name}: {at:?}");
            assert_eq!(said.dropped_deltas, named.len() as u64, "{name}: {at:?}");
            assert_eq!(said.dropped_keys, named, "{name}: {at:?}");
        }
    }
}

/// A dated document an earlier build carried over a restart stands one version
/// ahead of its image, and only until its first patch (ADR-0043 A1.3 a): a
/// version missing after one is a gap, and refuses the boot.
#[test]
fn a_version_missing_behind_a_patched_dated_document_refuses_the_boot() {
    let document = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let delta = |base_version| RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE,
        base_version,
        match_count: 1,
        post_len: document.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    let at_unix_ms = NOW.0 / 1_000_000 + 3_600_000;
    let dated = [
        RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 5, idoc: &document },
        RecordView::ExpireAt { ns: NS, at_unix_ms, key: b"doc" },
    ];
    // The image's life (none: a checkpoint's), then its patches: a life and
    // the version named. Only the last may refuse.
    let boot = |life: Option<u32>, first: Option<(u32, u32)>, (later_life, later): (u32, u32)| {
        let mut ks = durable_keyspace();
        let drive = |ks: &mut Keyspace, record: &RecordView<'_>| {
            inf_store::drive_record(ks, record, NOW, ANCHOR, &mut NoSpill, u64::MAX)
        };
        if let Some(life) = life {
            ks.replay_frame(life);
        }
        for record in &dated {
            assert_eq!(drive(&mut ks, record).unwrap(), ReplayOutcome::Applied);
        }
        ks.replay_frame(1);
        if let Some((life, base)) = first {
            ks.replay_frame(life);
            assert_eq!(drive(&mut ks, &delta(base)).unwrap(), ReplayOutcome::Applied);
        }
        ks.replay_frame(later_life);
        let outcome = drive(&mut ks, &delta(later));
        let said = ks.replay_findings();
        (outcome, said.rebased_docs, said.merged_docs)
    };
    for image in [Some(1), None] {
        let read = boot(image, None, (2, 6));
        let rebased = matches!(read, (Ok(ReplayOutcome::Applied), 1, 0));
        assert!(rebased, "one ahead of {image:?}: {read:?}");
    }
    // Behind a first patch a delta is an earlier build's only from a life
    // after that patch's (A1.3 b), not after the image's.
    for (later_life, merged) in [(2, 0), (3, 1)] {
        let read = boot(Some(1), Some((2, 5)), (later_life, 6));
        let as_told = matches!(read, (Ok(ReplayOutcome::Applied), 0, of) if of == merged);
        assert!(as_told, "life {later_life}: {read:?}");
    }
    let gaps = [
        (Some(1), None, (2, 7)),
        (Some(1), Some((1, 5)), (2, 7)),
        (Some(1), None, (1, 6)),
        (None, None, (1, 6)),
        (Some(u32::MAX), None, (u32::MAX, 6)),
        (Some(1), None, (1, 5 + (1 << 23))),
    ];
    for (image, first, later) in gaps {
        let refused = boot(image, first, later);
        let gap = "document delta base version is ahead";
        assert!(
            matches!(&refused, (Err(ReplayError::CorruptDocument(said)), 0, 0) if *said == gap),
            "{image:?}, {first:?}, {later:?}: {refused:?}"
        );
    }
}

/// A live deadline counts a version; replay's `ExpireAt` is the second half of
/// the image that carries it (ADR-0043 D2, A1.1).
#[test]
fn a_live_deadline_counts_a_version_and_a_replayed_one_does_not() {
    let document = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let mut ks = durable_keyspace();
    let image =
        RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 5, idoc: &document };
    let deadline =
        RecordView::ExpireAt { ns: NS, at_unix_ms: NOW.0 / 1_000_000 + 9_000, key: b"doc" };
    for record in [&image, &deadline] {
        inf_store::drive_record(&mut ks, record, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap();
    }
    let mut store = ks.ns_store_mut(NS).unwrap();
    assert_eq!((stored(&mut store).1, store.ttl(b"doc", NOW)), (5, Ttl::Ms(9_000)));
    let later = InternalDeadline::At(Nanos(NOW.0 + 60_000_000_000));
    for (at, version) in [(Some(later), 6), (None, 7)] {
        assert!(store.expire(b"doc", at, ExpireCond::Always, NOW));
        assert_eq!(stored(&mut store).1, version, "{at:?}");
    }
}

/// A life is a frame's whole epoch, and the version a dated image is patched
/// one ahead of wraps as every version does (ADR-0043 D6, A1.3 a): the readings
/// of an earlier build's log hold at the last of each.
#[test]
fn an_earlier_builds_log_reads_at_the_last_life_and_across_a_version_wrap() {
    let document = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let at_unix_ms = NOW.0 / 1_000_000 + 3_600_000;
    // The image's life and version, the patches' lives and bases, what is met.
    type Row<'a> = ((u32, u32), &'a [(u32, u32)], (u64, u64));
    let last = DOC_VERSION_MASK;
    let rows: [Row<'_>; 7] = [
        ((u32::MAX, 5), &[(u32::MAX, 5), (u32::MAX, 6)], (0, 0)),
        ((u32::MAX - 1, 5), &[(u32::MAX, 6)], (1, 0)),
        ((u32::MAX - 1, 5), &[(u32::MAX - 1, 5), (u32::MAX, 6)], (0, 1)),
        ((1 << 16, 5), &[(1 << 16, 5), ((1 << 16) + 1, 6)], (0, 1)),
        ((1, last - 1), &[(2, last)], (1, 0)),
        ((1, last), &[(2, 0), (2, 1)], (1, 0)),
        ((1, last), &[(1, last), (2, 0)], (0, 1)),
    ];
    for ((image_life, version), patches, met) in rows {
        let mut ks = durable_keyspace();
        let drive = |ks: &mut Keyspace, record: &RecordView<'_>| {
            let outcome = inf_store::drive_record(ks, record, NOW, ANCHOR, &mut NoSpill, u64::MAX);
            assert!(matches!(outcome, Ok(ReplayOutcome::Applied)), "{version}: {outcome:?}");
        };
        ks.replay_frame(image_life);
        let (key, lineage) = (&b"doc"[..], LINEAGE);
        drive(&mut ks, &RecordView::DocFull { ns: NS, key, lineage, version, idoc: &document });
        drive(&mut ks, &RecordView::ExpireAt { ns: NS, at_unix_ms, key });
        for &(life, base_version) in patches {
            ks.replay_frame(life);
            drive(
                &mut ks,
                &RecordView::DocDelta {
                    ns: NS,
                    key,
                    lineage,
                    base_version,
                    match_count: 1,
                    post_len: document.len() as u32,
                    opcode,
                    program: program.as_bytes(),
                    operand: &operand,
                },
            );
        }
        let said = ks.replay_findings();
        assert_eq!((said.rebased_docs, said.merged_docs), met, "{image_life}, {version}");
        let (_, stands) = stored(&mut ks.ns_store_mut(NS).unwrap());
        let (_, base) = patches[patches.len() - 1];
        assert_eq!(stands, (base + 1) & last, "{image_life}, {version}");
    }
}

/// What replay notes in the cadence's bytes is no count: a document replayed
/// in the last life a frame can name logs its first patch as a delta where it
/// has no deadline, as one loaded in the first life does.
#[test]
fn a_replays_note_is_no_cadence() {
    let document = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    for life in [1, u32::MAX] {
        let mut ks = durable_keyspace();
        ks.replay_frame(life);
        let image = RecordView::DocFull {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            version: 5,
            idoc: &document,
        };
        inf_store::drive_record(&mut ks, &image, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap();
        let mut store = ks.ns_store_mut(NS).unwrap();
        let op = ApplyOp::NumIncrBy(Number::I64(1));
        assert!(matches!(
            store.json_patch_scalar(b"doc", &program, &op, NOW),
            Ok(Some(JsonScalarPatch::Number(_)))
        ));
        let logged = store.json_log_delta_decision(b"doc", 1, 1, NOW);
        assert!(matches!(logged, Some(JsonLogDecision::Delta { .. })), "life {life}: {logged:?}");
    }
}

/// The witness bounds the short path of a number's patch as it does the long
/// one: a length that is not the document's refuses the boot.
#[test]
fn a_number_patch_whose_length_is_not_the_documents_refuses_the_boot() {
    let document = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let image =
        RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 5, idoc: &document };
    for (more, applies) in [(0, true), (1, false)] {
        let mut ks = durable_keyspace();
        let delta = RecordView::DocDelta {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            base_version: 5,
            match_count: 1,
            post_len: document.len() as u32 + more,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        };
        inf_store::drive_record(&mut ks, &image, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap();
        let outcome = inf_store::drive_record(&mut ks, &delta, NOW, ANCHOR, &mut NoSpill, u64::MAX);
        let refused = matches!(outcome, Err(ReplayError::CorruptDocument(_)));
        assert_eq!((outcome.is_ok(), refused), (applies, !applies), "{more} more: {outcome:?}");
    }
}

/// A patch an earlier build made without its document's first one, where the
/// two do not go together (ADR-0043 A1.3 c): the first stands whole, the
/// version moves, and the boot counts it. None of them refuses the boot.
#[test]
fn a_later_patch_that_does_not_fit_beside_the_first_changes_nothing_and_is_counted() {
    let deep = |inner: &str| format!("{}{inner}{}", r#"{"c":"#.repeat(126), "}".repeat(126));
    let nested = deep(r#"{"b":1}"#);
    let (text, one, two, nine) =
        (fragment_of("\"x\""), fragment_of("[1]"), fragment_of("[2]"), fragment_of("[9]"));
    let nested_a = fragment_of(&nested);
    // Room for the header and the members, and none for `later`.
    let filled = "x".repeat((1 << 24) - 100);
    let (filled_text, more) = (fragment_of(&format!("\"{filled}\"")), [b'y'; 200]);
    let by = |n| ApplyOp::NumIncrBy(Number::I64(n));
    let times = |n| ApplyOp::NumMultBy(Number::F64(n));
    type Patch<'a> = (&'a str, ApplyOp<'a>);
    let rows: [(&str, &str, Patch<'_>, &str, Patch<'_>); 8] = [
        (
            "more matches than its witness",
            r#"{"a":[1]}"#,
            ("$.a", ApplyOp::ArrAppend { elements: &two }),
            r#"{"a":[1,2]}"#,
            ("$.a[*]", by(1)),
        ),
        (
            "an index past the array",
            r#"{"a":[1,2,3]}"#,
            ("$.a", ApplyOp::ArrPop { index: -1 }),
            r#"{"a":[1,2]}"#,
            ("$.a", ApplyOp::ArrInsert { index: 3, elements: &nine }),
        ),
        (
            "a sum past 64 bits",
            r#"{"n":1}"#,
            ("$.n", by(i64::MAX - 1)),
            r#"{"n":9223372036854775807}"#,
            ("$.n", by(1)),
        ),
        (
            "a product past the doubles",
            r#"{"n":1.5}"#,
            ("$.n", times(1e308)),
            r#"{"n":1.5e308}"#,
            ("$.n", times(10.0)),
        ),
        (
            "a text where the number was",
            r#"{"n":1}"#,
            ("$.n", ApplyOp::SetReplace { fragment: &text }),
            r#"{"n":"x"}"#,
            ("$.n", by(1)),
        ),
        (
            "a member the first one removed",
            r#"{"n":1,"b":2}"#,
            ("$.b", ApplyOp::Del),
            r#"{"n":1}"#,
            ("$.b", by(1)),
        ),
        (
            "nesting past the bound",
            r#"{"a":{"b":1}}"#,
            ("$.a", ApplyOp::SetReplace { fragment: &nested_a }),
            &format!(r#"{{"a":{nested}}}"#),
            ("$..b", ApplyOp::SetReplace { fragment: &one }),
        ),
        (
            "a document past the record's bound",
            r#"{"a":"","b":""}"#,
            ("$.a", ApplyOp::SetReplace { fragment: &filled_text }),
            &format!(r#"{{"a":"{filled}","b":""}}"#),
            ("$.b", ApplyOp::StrAppend(&more)),
        ),
    ];
    for (name, before, first, after, later) in rows {
        let parse = |text: &str| JsonParser::new().parse(text.as_bytes()).expect("fixture");
        let (before, after) = (parse(before), parse(after));
        let mut ks = durable_keyspace();
        let drive = |ks: &mut Keyspace, record: &RecordView<'_>| {
            let outcome = inf_store::drive_record(ks, record, NOW, ANCHOR, &mut NoSpill, u64::MAX);
            assert!(matches!(outcome, Ok(ReplayOutcome::Applied)), "{name}: {outcome:?}");
        };
        let patch = |ks: &mut Keyspace, base_version, (path, op): &Patch<'_>, post: &[u8]| {
            let program = compile(path.as_bytes()).expect("path");
            let mut operand = Vec::new();
            let opcode = encode_apply_op(op, &mut operand) as u8;
            let delta = RecordView::DocDelta {
                ns: NS,
                key: b"doc",
                lineage: LINEAGE,
                base_version,
                match_count: 1,
                post_len: post.len() as u32,
                opcode,
                program: program.as_bytes(),
                operand: &operand,
            };
            drive(ks, &delta);
        };
        ks.replay_frame(1);
        let image = RecordView::DocFull {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            version: 5,
            idoc: &before,
        };
        drive(&mut ks, &image);
        let at_unix_ms = NOW.0 / 1_000_000 + 3_600_000;
        drive(&mut ks, &RecordView::ExpireAt { ns: NS, at_unix_ms, key: b"doc" });
        patch(&mut ks, 5, &first, &after);
        ks.replay_frame(2);
        // Its witness is of the bytes the earlier build held: not these.
        patch(&mut ks, 6, &later, &before);
        let said = ks.replay_findings().clone();
        assert_eq!((said.merged_docs, said.unfit_deltas), (1, 1), "{name}");
        assert_eq!(said.read_keys, [b"doc"], "{name}");
        let mut store = ks.ns_store_mut(NS).unwrap();
        let (held, version) = stored(&mut store);
        assert!(held == after[..], "{name}: the first patch stands whole");
        assert_eq!(version, 7, "{name}");
        assert_eq!(store.ttl(b"doc", NOW), Ttl::Ms(3_600_000), "{name}: its deadline");
    }
}

#[test]
fn replay_skips_prior_incarnation_instead_of_binding_by_version() {
    let current = JsonParser::new().parse(br#"{"other":true}"#).expect("fixture");
    let old_post = JsonParser::new().parse(br#"{"n":2}"#).expect("fixture");
    let program = compile(b"$.n").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let mut ks = durable_keyspace();
    inf_store::drive_record(
        &mut ks,
        &RecordView::DocFull {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE_2,
            version: 1,
            idoc: &current,
        },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("checkpoint image");
    let before = ks.state_digest(NOW);
    let old_delta = RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE,
        base_version: 1,
        match_count: 1,
        post_len: old_post.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    assert_eq!(
        inf_store::drive_record(&mut ks, &old_delta, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::SkippedDocDeltaStale
    );
    assert_eq!(ks.state_digest(NOW), before, "old incarnation cannot touch the new document");

    let future_delta = RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE_3,
        base_version: 1,
        match_count: 1,
        post_len: old_post.len() as u32,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    assert!(matches!(
        inf_store::drive_record(&mut ks, &future_delta, NOW, ANCHOR, &mut NoSpill, u64::MAX),
        Err(ReplayError::CorruptDocument("document delta lineage is ahead"))
    ));
    assert_eq!(ks.state_digest(NOW), before, "future lineage fails before mutation");

    inf_store::drive_record(
        &mut ks,
        &RecordView::StringPostImage { ns: NS, key: b"doc", value: b"plain" },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("later type change");
    assert_eq!(
        inf_store::drive_record(&mut ks, &old_delta, NOW, ANCHOR, &mut NoSpill, u64::MAX).unwrap(),
        ReplayOutcome::SkippedDocDeltaStale,
        "a later non-document incarnation is also a stale delta skip"
    );
}

#[test]
fn replay_uses_recorded_bounds_not_lowered_boot_config() {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let initial = JsonParser::new().parse(br#"{"a":[1,2],"pad":"xxxxxxxx"}"#).expect("fixture");
    let expected = JsonParser::new().parse(br#"{"a":[2,3],"pad":"xxxxxxxx"}"#).expect("fixture");
    let mut ks = Keyspace::new(
        StoreConfig { doc_max_bytes: 8, doc_max_path_matches: 1, ..StoreConfig::default() },
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    ks.ns_create(
        NsSpec {
            id: NS,
            name: b"docs".to_vec(),
            mode: NsMode::Durable,
            fsync: Some(FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        },
        &census,
    )
    .expect("namespace");
    inf_store::drive_record(
        &mut ks,
        &RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 1, idoc: &initial },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("full images use the format bound");
    let program = compile(b"$.a[*]").expect("path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    let outcome = inf_store::drive_record(
        &mut ks,
        &RecordView::DocDelta {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            base_version: 1,
            match_count: 2,
            post_len: expected.len() as u32,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("recorded acceptance bounds survive config reduction");
    assert_eq!(outcome, ReplayOutcome::Applied);
    assert_eq!(ks.ns_store_mut(NS).unwrap().json_freeze(b"doc", NOW).unwrap().unwrap(), expected);
}

#[test]
fn replay_rejects_root_delete_atomically() {
    let initial = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let program = compile(b"$").expect("root path");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::Del, &mut operand) as u8;
    let mut ks = durable_keyspace();
    inf_store::drive_record(
        &mut ks,
        &RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 1, idoc: &initial },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("initial image");
    let before = ks.state_digest(NOW);
    let before_domain = ks.ns_store(NS).expect("store").doc_domain();

    let error = inf_store::drive_record(
        &mut ks,
        &RecordView::DocDelta {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            base_version: 1,
            match_count: 1,
            post_len: initial.len() as u32,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect_err("root delete must use the generic key Delete record");
    assert!(matches!(error, ReplayError::InvalidMutation(inf_doc::ApplyError::RootDelete)));
    assert_eq!(ks.state_digest(NOW), before);
    assert_eq!(ks.ns_store(NS).expect("store").doc_domain(), before_domain);
}

/// A delta whose program bytes hold the in-memory filter op `0x08`, which
/// no writer logs (ADR-0246 D1): replay refuses it typed, at the program's
/// decode, and leaves the document as it was. The
/// `inf_canary_filter_op_persisted` plant admits the op, and this row goes red.
#[test]
fn replay_refuses_a_delta_whose_program_holds_a_filter() {
    let initial = JsonParser::new().parse(br#"{"a":[{"b":1},{"b":5}]}"#).expect("fixture");
    let mut operand = Vec::new();
    let opcode = encode_apply_op(&ApplyOp::NumIncrBy(Number::I64(1)), &mut operand) as u8;
    // `$.a[?(f)].b`: `Root`, `Child("a")`, `Filter(0)`, `Child("b")`.
    let program = [1u8, 0, 0x01, 0x02, 0x01, b'a', 0x08, 0x00, 0x02, 0x01, b'b'];
    let mut ks = durable_keyspace();
    inf_store::drive_record(
        &mut ks,
        &RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 1, idoc: &initial },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("initial image");
    let before = ks.state_digest(NOW);
    let error = inf_store::drive_record(
        &mut ks,
        &RecordView::DocDelta {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            base_version: 1,
            match_count: 1,
            post_len: initial.len() as u32,
            opcode,
            program: &program,
            operand: &operand,
        },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect_err("0x08 is not bytecode v1");
    let ReplayError::InvalidPathProgram(error) = error else {
        panic!("replay answered {error:?}, not the program's refusal");
    };
    assert_eq!(error.kind, inf_doc::PathErrorKind::BadOpcode);
    assert_eq!(ks.state_digest(NOW), before, "the document is as it was");
}

#[test]
fn checkpoint_walk_and_digest_use_canonical_bytes_and_version() {
    let idoc = JsonParser::new().parse(br#"{"n":40}"#).expect("fixture");
    let mut ks = durable_keyspace();
    let mut store = ks.ns_store_mut(NS).expect("store");
    set_doc(&mut store, b"doc", &idoc);
    let path = compile(b"$.n").expect("path");
    store.json_patch_scalar(b"doc", &path, &ApplyOp::NumIncrBy(Number::I64(2)), NOW).unwrap();
    let frozen = store.json_freeze(b"doc", NOW).unwrap().unwrap();
    let mut seen = None;
    let cursor = store.scan_checkpoint_images(0, 64, NOW, |key, image, expiry| {
        let CheckpointImage::JsonDoc { lineage, version, idoc } = image else {
            panic!("document dispatches as DocFull material")
        };
        seen = Some((key.to_vec(), lineage, version, idoc.to_vec(), expiry));
    });
    assert_eq!(cursor, 0);
    assert_eq!(seen, Some((b"doc".to_vec(), LINEAGE, 2, frozen, None)));

    let before = ks.state_digest(NOW);
    let replacement = JsonParser::new().parse(br#"{"n":42}"#).expect("fixture");
    // Same canonical value but a different exact version is a different
    // logical replay state (M6 WATCH consumes this epoch).
    inf_store::drive_record(
        &mut ks,
        &RecordView::DocFull {
            ns: NS,
            key: b"doc",
            lineage: LINEAGE,
            version: 9,
            idoc: &replacement,
        },
        NOW,
        ANCHOR,
        &mut NoSpill,
        u64::MAX,
    )
    .expect("test replay");
    assert_ne!(ks.state_digest(NOW), before);
}

// ---- the stored-document bound (ADR-0169 D2/D5, Falsifier 4) -----------------

/// The largest body a path mutation may produce: the record value cap
/// (2^24 − 1) less the document value prefix (15) and the idoc header (8).
const BODY_BYTES_ACCEPTED_MAX: usize = (1 << 24) - 1 - 15 - 8;
/// `{"s":…}` around a str24: object header 4, key `"s"` 2, string header 4.
const S_DOC_BODY_OVERHEAD: usize = 10;
/// The appended payload: small beside the document, so the cadence would
/// log the mutation as a delta.
const SIZE_ROW_PAYLOAD: usize = 1_000;

fn s_doc(string_len: usize) -> Vec<u8> {
    let value = Value::Obj(vec![("s".into(), Value::Str("x".repeat(string_len)))]);
    model::encode(&value).expect("under the format ceiling")
}

/// One leg's end: accepted and reproducing the live bytes, or the typed
/// refusal it answered.
type Leg = Result<(), String>;

/// A `STRAPPEND` whose output body is exactly `body` bytes: the live
/// writer's verdict, the store before and after, and — when the writer
/// accepted — the `DocFull` and `DocDelta` replays of what it would log.
struct SizeRow {
    live: Result<Vec<u8>, inf_doc::ApplyError>,
    before: (Vec<u8>, u32),
    after: (Vec<u8>, u32),
    full: Option<Leg>,
    delta: Option<Leg>,
}

fn stored(store: &mut inf_store::StoreMut<'_>) -> (Vec<u8>, u32) {
    let version = store.json_get(b"doc", NOW).unwrap().expect("document").version;
    (store.json_freeze(b"doc", NOW).unwrap().expect("document"), version)
}

fn replay_full(post: &[u8]) -> Leg {
    let mut ks = durable_keyspace();
    let full =
        RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 2, idoc: post };
    inf_store::drive_record(&mut ks, &full, NOW, ANCHOR, &mut NoSpill, u64::MAX)
        .map_err(|error| format!("{error:?}"))?;
    let replayed = ks.ns_store_mut(NS).unwrap().json_freeze(b"doc", NOW).unwrap();
    if replayed.as_deref() != Some(post) {
        return Err("DocFull replay differs from the live bytes".into());
    }
    Ok(())
}

/// A durable keyspace holding `pre` at `doc`, version 1, from a `DocFull`.
fn keyspace_holding(pre: &[u8]) -> Keyspace {
    keyspace_holding_at(pre, None)
}

/// [`keyspace_holding`] whose namespace is created at `limit`.
fn keyspace_holding_at(pre: &[u8], limit: Option<inf_store::PathEntriesMax>) -> Keyspace {
    let mut ks = durable_keyspace_at(limit);
    let image =
        RecordView::DocFull { ns: NS, key: b"doc", lineage: LINEAGE, version: 1, idoc: pre };
    inf_store::drive_record(&mut ks, &image, NOW, ANCHOR, &mut NoSpill, u64::MAX)
        .expect("the pre-image fits a DocFull");
    ks
}

/// The one-match `DocDelta` on `doc` at base version 1, in the record
/// codec's bytes.
fn delta_wire(program: &inf_doc::PathProgram, op: &ApplyOp<'_>, post_len: u32) -> Vec<u8> {
    delta_wire_matching(program, op, post_len, 1)
}

/// [`delta_wire`] for a record whose program matched `match_count` values.
fn delta_wire_matching(
    program: &inf_doc::PathProgram,
    op: &ApplyOp<'_>,
    post_len: u32,
    match_count: u32,
) -> Vec<u8> {
    let mut operand = Vec::new();
    let opcode = encode_apply_op(op, &mut operand) as u8;
    let delta = RecordView::DocDelta {
        ns: NS,
        key: b"doc",
        lineage: LINEAGE,
        base_version: 1,
        match_count,
        post_len,
        opcode,
        program: program.as_bytes(),
        operand: &operand,
    };
    let mut wire = Vec::new();
    delta.encode_into(&mut wire);
    wire
}

/// The delta crosses the real record codec: encode, `decode_record`, then
/// `Keyspace::apply_record`, as recovery reads it.
fn replay_delta(pre: &[u8], program: &inf_doc::PathProgram, op: &ApplyOp<'_>, post: &[u8]) -> Leg {
    replay_delta_at(pre, (program, op), post, None)
}

/// [`replay_delta`] into a store whose namespace is created at `limit`.
fn replay_delta_at(
    pre: &[u8],
    (program, op): (&inf_doc::PathProgram, &ApplyOp<'_>),
    post: &[u8],
    limit: Option<inf_store::PathEntriesMax>,
) -> Leg {
    let mut ks = keyspace_holding_at(pre, limit);
    let post_len = u32::try_from(post.len()).expect("a document length fits u32");
    let wire = delta_wire(program, op, post_len);
    let (decoded, _) = inf_log::decode_record(&wire).map_err(|error| format!("{error:?}"))?;
    inf_store::drive_record(&mut ks, &decoded, NOW, ANCHOR, &mut NoSpill, u64::MAX)
        .map_err(|error| format!("{error:?}"))?;
    let replayed = ks.ns_store_mut(NS).unwrap().json_freeze(b"doc", NOW).unwrap();
    if replayed.as_deref() != Some(post) {
        return Err("DocDelta replay differs from the live bytes".into());
    }
    Ok(())
}

/// A delta whose walk passes 14.6 million entries, three times the meter a
/// live command spends (ADR-0217 D6), replays: replay's meter cannot refuse a
/// write the log holds (D7).
#[test]
fn a_delta_whose_walk_passes_the_ceiling_replays() {
    // Forty nested `{"a":…}`, the fifth holding the `zz` the path finds once.
    let chain = |zz: i64| {
        let deep = format!("{}{{}}{}", r#"{"a":"#.repeat(35), "}".repeat(35));
        let fifth = format!(r#"{{"zz":{zz},"a":{deep}}}"#);
        let text = format!("{}{fifth}{}", r#"{"a":"#.repeat(5), "}".repeat(5));
        JsonParser::new().parse(text.as_bytes()).expect("fixture")
    };
    let program = compile(b"$..a..a..a..a..a..zz").expect("path");
    replay_delta(&chain(1), &program, &ApplyOp::NumIncrBy(Number::I64(1)), &chain(2))
        .expect("the delta replays");
}

/// A replayed delta reads no path entry limit (ADR-0217 D7, ADR-0244 D1): a
/// write whose walk charged 2.4 million entries, at or under the ceiling a
/// live command spends, replays to the same document into a store whose
/// namespace is created at 1.
#[test]
fn a_delta_replays_into_a_store_below_its_walk() {
    // Forty nested `{"a":…}`, the object at level 4 holding the `zz` the
    // path's four `..a` reach by one route, so it matches once.
    let chain = |zz: i64| {
        let deep = format!("{}{{}}{}", r#"{"a":"#.repeat(35), "}".repeat(35));
        let fourth = format!(r#"{{"zz":{zz},"a":{deep}}}"#);
        let text = format!("{}{fourth}{}", r#"{"a":"#.repeat(4), "}".repeat(4));
        JsonParser::new().parse(text.as_bytes()).expect("fixture")
    };
    let program = compile(b"$..a..a..a..a..zz").expect("path");
    let op = ApplyOp::NumIncrBy(Number::I64(1));
    // The walk's own charge at the ceiling: more than the store's one entry.
    let stored = chain(1);
    let doc = TapeDoc::from_validated_bytes(&stored);
    let mut meter = EntryMeter::new();
    let found = eval(&program, doc.root(), &EvalLimits { max_matches: 65_536 }, &mut meter);
    assert!(!found.expect("within the ceiling").is_empty(), "the path finds `zz`");
    let walked = inf_doc::limits::PATH_WALK_ENTRIES_MAX - meter.left();
    assert!(walked > 1_000_000, "the walk passes {walked} entries");
    let one = inf_store::PathEntriesMax::new(1);
    let replayed = replay_delta_at(&chain(1), (&program, &op), &chain(2), one);
    assert_eq!(replayed, Ok(()), "the delta replays into a store at v = 1");
}

/// A delta's body cap is its own output's length, so a plan that counts a
/// replacement past what it writes refuses the delta at boot: each form of one
/// whose replacement is the whole output.
#[test]
fn a_delta_whose_replacement_is_its_whole_output_replays() {
    let tape = |json: &str| JsonParser::new().parse(json.as_bytes()).expect("fixture");
    let value = tape(r#""value""#);
    let patch = tape(r#"{"b":2,"c":null}"#);
    let (fragment, patch) = (&value[HEADER_LEN..], &patch[HEADER_LEN..]);
    let program = compile(b"$").expect("path");
    for (pre, op, post) in [
        ("1", ApplyOp::SetReplace { fragment }, r#""value""#),
        ("1", ApplyOp::NumIncrBy(Number::I64(299)), "300"),
        ("300", ApplyOp::NumMultBy(Number::F64(0.5)), "150.0"),
        (r#""old""#, ApplyOp::StrAppend(b"-new"), r#""old-new""#),
        ("[1,2,3,4]", ApplyOp::ArrTrim { start: 1, stop: 2 }, "[2,3]"),
        ("[1,2,3,4]", ApplyOp::Clear, "[]"),
        (r#"{"a":1,"c":0}"#, ApplyOp::Merge { patch }, r#"{"a":1,"b":2}"#),
        (r#"{"a":1}"#, ApplyOp::Merge { patch: fragment }, r#""value""#),
    ] {
        let replayed = replay_delta(&tape(pre), &program, &op, &tape(post));
        assert_eq!(replayed, Ok(()), "{op:?} over {pre}");
    }
}

fn size_row(body: usize) -> SizeRow {
    let string_len = body - S_DOC_BODY_OVERHEAD;
    let pre = s_doc(string_len - SIZE_ROW_PAYLOAD);
    let payload = vec![b'y'; SIZE_ROW_PAYLOAD];
    let op = ApplyOp::StrAppend(&payload);
    let program = compile(b"$.s").expect("path");
    let mut keyspace_store = inf_store::Keyspace::new(
        StoreConfig::default(),
        &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
    );
    let mut store = keyspace_store.db_mut(0);
    set_doc(&mut store, b"doc", &pre);
    let before = stored(&mut store);
    let doc = inf_doc::TapeDoc::from_validated_bytes(&before.0);
    let limits = inf_doc::path::EvalLimits::default();
    let live = inf_doc::apply::apply(
        &doc,
        &program,
        &op,
        &limits,
        store.doc_limits(),
        &mut inf_doc::path::EntryMeter::new(),
    )
    .map(|outcome| outcome.document.expect("the append edits"));
    if let Ok(post) = &live {
        assert!(store.json_replace(b"doc", post, NOW).expect("commit"), "the key is live");
    }
    let live = live.map(|post| post.as_bytes().to_vec());
    let after = stored(&mut store);
    let (full, delta) = match &live {
        Ok(post) => (Some(replay_full(post)), Some(replay_delta(&pre, &program, &op, post))),
        Err(_) => (None, None),
    };
    SizeRow { live, before, after, full, delta }
}

/// ADR-0169 Falsifier 4: every record the live writer would log for a
/// mutation replays to its bytes, and the writer refuses a body past
/// `BODY_BYTES_ACCEPTED_MAX` in `apply`, before any output byte, with
/// nothing stored.
fn assert_size_row(body: usize) {
    let row = size_row(body);
    if row.live.is_ok() {
        let readers = (row.full.clone().expect("logged"), row.delta.clone().expect("logged"));
        assert_eq!(readers, (Ok(()), Ok(())), "body {body}: a logged record replays");
    }
    if body <= BODY_BYTES_ACCEPTED_MAX {
        assert!(row.live.is_ok(), "body {body}: accepted, got {:?}", row.live.as_ref().err());
        assert_eq!(row.after.1, row.before.1 + 1, "one version bump");
    } else {
        assert_eq!(row.live.as_ref().err(), Some(&inf_doc::ApplyError::TooLarge), "body {body}");
        assert!(row.after == row.before, "body {body}: a refusal stores nothing");
    }
}

#[test]
fn size_row_body_16777192() {
    assert_size_row(BODY_BYTES_ACCEPTED_MAX);
}

#[test]
fn size_row_body_16777193() {
    assert_size_row(BODY_BYTES_ACCEPTED_MAX + 1);
}

/// The idoc is exactly 2^24 bytes: a `post_len` that wraps to 0.
#[test]
fn size_row_body_16777208() {
    assert_size_row((1 << 24) - inf_doc::HEADER_LEN);
}

/// The idoc is 2^24 + 7 bytes: a `post_len` that wraps to 7.
#[test]
fn size_row_body_16777215() {
    assert_size_row((1 << 24) - 1);
}

// ---- replay's own refusals (ADR-0169 D2/D6, ADR-0042 A1 §Existing data) ------

/// What a planted `DocDelta` did to the keyspace replaying it.
struct Planted {
    verdict: Result<ReplayOutcome, ReplayError>,
    /// The stored bytes after the replay.
    after: Vec<u8>,
    /// The stored bytes, the version and the state digest all held.
    unchanged: bool,
}

/// Replay a planted `DocDelta` over `pre` as recovery reads it: the record
/// codec, then `Keyspace::apply_record`.
fn replay_planted(pre: &[u8], path: &[u8], op: &ApplyOp<'_>, post_len: u32) -> Planted {
    let mut ks = keyspace_holding(pre);
    let wire = delta_wire(&compile(path).expect("path"), op, post_len);
    let (decoded, _) = inf_log::decode_record(&wire).expect("a planted delta decodes");
    let before = (stored(&mut ks.ns_store_mut(NS).expect("store")), ks.state_digest(NOW));
    let verdict = inf_store::drive_record(&mut ks, &decoded, NOW, ANCHOR, &mut NoSpill, u64::MAX);
    let after = (stored(&mut ks.ns_store_mut(NS).expect("store")), ks.state_digest(NOW));
    let unchanged = after == before;
    Planted { verdict, after: after.0.0, unchanged }
}

/// A `SetMember` delta no writer logs still replays to a typed verdict:
/// its program matches an object that has the key and, as that member's
/// value, an object that lacks it, so one edit replaces the range the
/// other appends into. The append is superseded, as reverse-order
/// mutation gives. The planner used to keep it: a record carrying the
/// true length then failed `TooLarge`, and one carrying the length the
/// kept append sums to (the pre-image's, here) sliced out of bounds — a
/// cell panic at boot. That record now fails typed and changes nothing.
#[test]
fn replay_of_a_member_append_inside_a_replaced_member_is_typed() {
    let pre = JsonParser::new().parse(br#"{"k":{"k":{}}}"#).expect("fixture");
    let post = JsonParser::new().parse(br#"{"k":{"k":7}}"#).expect("fixture");
    let fragment = fragment_of("7");
    let op = ApplyOp::SetMember { key: b"k", fragment: &fragment };
    let program = compile(b"$..k").expect("path");
    let replay = |recorded_len: usize| {
        let mut ks = keyspace_holding(&pre);
        let post_len = u32::try_from(recorded_len).expect("a small document");
        let wire = delta_wire_matching(&program, &op, post_len, 2);
        let (decoded, _) = inf_log::decode_record(&wire).expect("the planted delta decodes");
        let verdict =
            inf_store::drive_record(&mut ks, &decoded, NOW, ANCHOR, &mut NoSpill, u64::MAX);
        (verdict, stored(&mut ks.ns_store_mut(NS).expect("store")).0)
    };
    let (verdict, after) = replay(post.len());
    assert!(matches!(verdict, Ok(ReplayOutcome::Applied)), "{verdict:?}");
    assert_eq!(after, post, "the replayed bytes");
    let (verdict, after) = replay(pre.len());
    assert!(matches!(verdict, Err(ReplayError::CorruptDocument(_))), "{verdict:?}");
    assert_eq!(after, pre, "a refused replay changes nothing");
}

/// An `ARRAPPEND` delta whose operand is the empty array is no record a
/// writer produced (it wraps at least one value): replay refuses it at the
/// decoder and changes nothing. It used to apply a zero-width insert and
/// bump the version.
#[test]
fn replay_refuses_a_delta_whose_array_operand_is_empty() {
    let pre = JsonParser::new().parse(br#"{"a":[1,2]}"#).expect("fixture");
    let empty = fragment_of("[]");
    let op = ApplyOp::ArrAppend { elements: &empty };
    let post_len = u32::try_from(pre.len()).expect("a small document");
    let mut ks = keyspace_holding(&pre);
    let wire = delta_wire(&compile(b"$.a").expect("path"), &op, post_len);
    let (decoded, _) = inf_log::decode_record(&wire).expect("the record codec carries it");
    let before = (stored(&mut ks.ns_store_mut(NS).expect("store")), ks.state_digest(NOW));
    let verdict = inf_store::drive_record(&mut ks, &decoded, NOW, ANCHOR, &mut NoSpill, u64::MAX);
    let refused = matches!(
        verdict,
        Err(ReplayError::InvalidDelta(inf_doc::DeltaDecodeError::EmptyArrayOperand))
    );
    assert!(refused, "{verdict:?}");
    let after = (stored(&mut ks.ns_store_mut(NS).expect("store")), ks.state_digest(NOW));
    assert!(after == before, "a refused replay changes nothing");
}

/// The header-less canonical fragment of `json`.
fn fragment_of(json: &str) -> Vec<u8> {
    JsonParser::new().parse(json.as_bytes()).expect("fixture")[HEADER_LEN..].to_vec()
}

/// ADR-0169 D6 under ADR-0042 A1 §Existing data: a decodable `DocDelta`
/// whose re-execution nests 129 — what the unbounded writer logged for
/// `JSON.SET doc $.d` of a 128-level value — fails the replay with
/// `DepthExceeded` and changes nothing. The 127-level value applies.
#[test]
fn replay_refuses_a_delta_whose_output_nests_past_the_bound() {
    let pre = JsonParser::new().parse(br#"{"d":0}"#).expect("fixture");
    for levels in [DEPTH_MAX - 1, DEPTH_MAX] {
        let value = format!("{}0{}", "[".repeat(levels), "]".repeat(levels));
        let fragment = fragment_of(&value);
        // The writer's post-image: canonical headers are fixed-width, so the
        // fragment's bytes take the site's place.
        let post_len = pre.len() - fragment_of("0").len() + fragment.len();
        let post_len = u32::try_from(post_len).expect("a small document");
        let op = ApplyOp::SetReplace { fragment: &fragment };
        let planted = replay_planted(&pre, b"$.d", &op, post_len);
        let what = format!("composed depth {}", levels + 1);
        if levels < DEPTH_MAX {
            let verdict = &planted.verdict;
            assert!(matches!(verdict, Ok(ReplayOutcome::Applied)), "{what}: {verdict:?}");
            let expected = JsonParser::new().parse(format!(r#"{{"d":{value}}}"#).as_bytes());
            assert_eq!(Ok(planted.after), expected, "{what}: the replayed bytes");
        } else {
            let verdict = &planted.verdict;
            let refused =
                matches!(verdict, Err(ReplayError::InvalidMutation(ApplyError::DepthExceeded)));
            assert!(refused, "{what}: {verdict:?}");
            assert!(planted.unchanged, "{what}: a refused replay changes nothing");
        }
    }
}

/// ADR-0169 D2/D6: replay clamps the recorded body to the record bound, so
/// a `STRAPPEND` delta the unbounded writer logged past it fails with
/// `TooLarge` before the sink sees it, and changes nothing: body 16,777,193
/// (`post_len` 16,777,201) and 16,777,207 (the u24 maximum, 16,777,215).
/// The bound itself, body 16,777,192, applies.
#[test]
fn replay_clamps_a_delta_to_the_record_bound() {
    let u24_body_max = (1 << 24) - 1 - HEADER_LEN;
    let payload = vec![b'y'; SIZE_ROW_PAYLOAD];
    let op = ApplyOp::StrAppend(&payload);
    for body in [BODY_BYTES_ACCEPTED_MAX, BODY_BYTES_ACCEPTED_MAX + 1, u24_body_max] {
        let pre = s_doc(body - S_DOC_BODY_OVERHEAD - SIZE_ROW_PAYLOAD);
        let post_len = u32::try_from(HEADER_LEN + body).expect("within the u24 field");
        let planted = replay_planted(&pre, b"$.s", &op, post_len);
        let verdict = &planted.verdict;
        if body <= BODY_BYTES_ACCEPTED_MAX {
            assert!(matches!(verdict, Ok(ReplayOutcome::Applied)), "body {body}: {verdict:?}");
            assert_eq!(planted.after.len(), HEADER_LEN + body, "body {body}: the replayed bytes");
        } else {
            let refused =
                matches!(verdict, Err(ReplayError::InvalidMutation(ApplyError::TooLarge)));
            assert!(refused, "body {body}: {verdict:?}");
            assert!(planted.unchanged, "body {body}: a refused replay changes nothing");
        }
    }
}

/// ADR-0169 D2: a `post_len` the record decoder admits (it refuses only 0)
/// but shorter than the idoc header is corrupt, not a body bound. At the
/// header length the body bound is 0, so any output is `TooLarge`. Neither
/// changes anything.
#[test]
fn replay_refuses_a_delta_length_below_the_header() {
    let pre = JsonParser::new().parse(br#"{"n":1}"#).expect("fixture");
    let fragment = fragment_of("2");
    let op = ApplyOp::SetReplace { fragment: &fragment };
    for post_len in [1, HEADER_LEN - 1, HEADER_LEN] {
        let planted = replay_planted(&pre, b"$.n", &op, u32::try_from(post_len).expect("small"));
        let verdict = &planted.verdict;
        let refused = match post_len < HEADER_LEN {
            true => matches!(
                verdict,
                Err(ReplayError::CorruptDocument("document delta length is below the header"))
            ),
            false => matches!(verdict, Err(ReplayError::InvalidMutation(ApplyError::TooLarge))),
        };
        assert!(refused, "post_len {post_len}: {verdict:?}");
        assert!(planted.unchanged, "post_len {post_len}: a refused replay changes nothing");
    }
}
