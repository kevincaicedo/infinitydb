//! M3-S04 equivalence AC (ADR-0038 D2/D3): canonical serialization is
//! byte-identical with interning on and off — `unintern ∘ intern` is the
//! identity, interned documents decode to the same value, freeze through
//! the arena projection yields the canonical plain bytes, and interning
//! never grows a document.
#![cfg(feature = "doc-intern-keys")]
#![allow(clippy::disallowed_methods, reason = "test target: its own meter")]

use proptest::collection::vec;
use proptest::prelude::*;

use inf_alloc::arena::{Arena, ArenaConfig};
use inf_doc::intern;
use inf_doc::model::{self, Value};
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, compile, eval};
use inf_doc::{
    ArenaDoc, JsonParser, MatchObj, MatchValue, Reply, SerializeOpts, SerializeStop, TapeDoc,
    serialize_into_bounded, serialize_reply_into_bounded,
};

/// Documents with a small key alphabet so repeated keys — the shape
/// interning exists for — occur constantly; scalars keep full generality.
fn repeated_key_strategy() -> impl Strategy<Value = Value> {
    let key = prop_oneof![
        Just("id".to_string()),
        Just("name_field".to_string()),
        Just("value".to_string()),
        Just("k".to_string()),
        Just("a_much_longer_shared_key_name".to_string()),
        ".{0,12}".prop_map(|s| s),
    ];
    let scalar = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::I64),
        any::<f64>().prop_filter("finite only", |f| f.is_finite()).prop_map(Value::F64),
        ".{0,24}".prop_map(Value::Str),
    ];
    scalar.prop_recursive(4, 128, 12, move |inner| {
        let key = key.clone();
        prop_oneof![
            vec(inner.clone(), 0..12).prop_map(Value::Arr),
            vec((key, inner), 0..12).prop_map(|entries| Value::Obj(entries.into_iter().collect())),
        ]
    })
}

proptest! {
    #[test]
    fn canonical_serialization_is_intern_invariant(v in repeated_key_strategy()) {
        let plain = model::encode(&v).expect("encodes");
        let Some(interned) = intern::intern(&plain) else {
            return Ok(()); // no winning key — the document stays plain
        };
        // Interning never grows a document at rest.
        prop_assert!(interned.len() < plain.len());
        // The transform pair is the identity on the plain side.
        prop_assert_eq!(intern::unintern(&interned), plain.clone());
        // The interned form validates and decodes to the same value.
        let idoc = TapeDoc::from_bytes(&interned).expect("interned form validates");
        prop_assert_eq!(model::from_tape(&idoc), v.clone());
        // Cursor equivalence: the arena projection built FROM the interned
        // tape freezes to the canonical PLAIN bytes — the physical layout
        // never reaches a comparator (the E8 oracle's precondition).
        let mut arena = Arena::new(ArenaConfig::default());
        let adoc = ArenaDoc::from_tape(&idoc, &mut arena).expect("morphs");
        prop_assert_eq!(model::from_cursor(adoc.root_value(&arena)), v);
        let frozen = adoc.freeze(&arena).expect("freezes");
        prop_assert_eq!(frozen, plain);
        adoc.free(&mut arena);
        prop_assert_eq!(arena.report().live_bytes, 0u64);
    }

    /// Point lookups agree between the plain and interned forms for both
    /// tabled and non-tabled keys (the 0xA9 fused-scan arm).
    #[test]
    fn lookups_agree_across_forms(v in repeated_key_strategy(), probe in ".{0,12}") {
        let plain = model::encode(&v).expect("encodes");
        let Some(interned) = intern::intern(&plain) else { return Ok(()) };
        let pdoc = TapeDoc::from_bytes(&plain).expect("validates");
        let idoc = TapeDoc::from_bytes(&interned).expect("validates");
        if let (MatchValue::Obj(po), MatchValue::Obj(io)) = (pdoc.root(), idoc.root()) {
            let meter = &mut EntryMeter::replay();
            let plain_hit = po.get(probe.as_bytes(), meter).expect("not refused").is_some();
            let interned_hit = io.get(probe.as_bytes(), meter).expect("not refused").is_some();
            prop_assert_eq!(plain_hit, interned_hit, "lookup parity for {:?}", probe);
            prop_assert_eq!(po.len(meter), io.len(meter));
        }
    }
}

// ---- a tabled key's reads are charged (ADR-0038 D5, ADR-0217 D6) --------------------

/// `json`'s plain and interned forms.
fn both_forms(json: &str) -> (Vec<u8>, Vec<u8>) {
    let plain = JsonParser::new().parse(json.as_bytes()).expect("parses").to_vec();
    let interned = intern::intern(&plain).expect("interns");
    (plain, interned)
}

/// What `read` answers and spends on the document's root. It answers alike
/// under a limit of what it spent, and is refused at one less.
fn spent<T: PartialEq + core::fmt::Debug, E: PartialEq + core::fmt::Debug>(
    bytes: &[u8],
    refused: E,
    read: impl Fn(MatchValue<'_>, &mut EntryMeter) -> Result<T, E>,
) -> (T, u64) {
    let doc = TapeDoc::from_bytes(bytes).expect("validates");
    let mut meter = EntryMeter::new();
    let before = meter.left();
    let answer = read(doc.root(), &mut meter).expect("under the ceiling");
    let charged = before - meter.left();
    let at = |limit: u64| read(doc.root(), &mut EntryMeter::with_limit(limit));
    assert_eq!(at(charged).as_ref(), Ok(&answer), "the limit it spends, table entries charged");
    assert_eq!(at(charged - 1), Err(refused), "one less, table entries charged");
    (answer, charged)
}

/// The object at `ordinal` of the root array, read free of `meter`'s count.
fn object_at<'a>(root: MatchValue<'a>, ordinal: u64) -> MatchObj<'a> {
    let MatchValue::Arr(array) = root else { panic!("an array") };
    let element = array.index(ordinal, &mut EntryMeter::new()).expect("under the ceiling");
    let Some(MatchValue::Obj(object)) = element else { panic!("an object") };
    object
}

/// Three tabled keys of one length (ids 0 to 2) and one that is not tabled.
const TABLED: &str = r#"[{"alpha-key":1,"beta--key":2,"gamma-key":3},
    {"gamma-key":4,"beta--key":5,"alpha-key":6,"single":7}]"#;

/// A lookup walks the table once for its needle's id, each entry charged,
/// then compares ids: an entry is charged 1, as on the plain form.
#[test]
fn a_tabled_key_search_is_charged_its_needles_table_walk() {
    let (plain, interned) = both_forms(TABLED);
    let search = |bytes: &[u8], ordinal: u64, key: &str| {
        spent(bytes, EvalError::TooManyEntries, |root, meter| {
            let found = object_at(root, ordinal).get(key.as_bytes(), meter)?;
            Ok(found.map(|value| format!("{value:?}")))
        })
    };
    // (object, key, the table entries to its id, the entries its search passes)
    for (ordinal, key, table, entries) in [
        (0, "alpha-key", 1, 1),
        (0, "gamma-key", 3, 3),
        (0, "absent-ky", 3, 3),
        (1, "gamma-key", 3, 1),
        (1, "alpha-key", 1, 3),
        (1, "single", 3, 4),
    ] {
        let (found, charged) = search(&interned, ordinal, key);
        assert_eq!(
            (&found, entries),
            (&search(&plain, ordinal, key).0, search(&plain, ordinal, key).1)
        );
        assert_eq!(charged, table + entries, "{ordinal}.{key}: table entries charged");
    }
    // A table entry's 1 covers 64 bytes of compare, an id's compare no block.
    let (a, b) = ("a".repeat(100), "b".repeat(100));
    let (_, long) = both_forms(&format!(r#"[{{"{a}":1,"{b}":2}},{{"{a}":3,"{b}":4}}]"#));
    assert_eq!(search(&long, 0, &b).1, 2 + 2 + 2, "table entries charged by the block");
}

/// An entry yielded reads its key through the table: on from the last key's
/// id, or from the table's start for an id behind it.
#[test]
fn a_tabled_key_yielded_is_charged_the_table_entries_it_passes() {
    let (plain, interned) = both_forms(TABLED);
    let keys = |bytes: &[u8], ordinal: u64| {
        spent(bytes, EvalError::TooManyEntries, |root, meter| {
            let mut entries = object_at(root, ordinal).entries();
            let mut lengths = Vec::new();
            while let Some((key, _)) = entries.next(meter)? {
                lengths.push(key.len());
            }
            Ok(lengths)
        })
    };
    assert_eq!(keys(&plain, 0), (vec![9; 3], 3));
    assert_eq!(keys(&interned, 0), (vec![9; 3], 3 + 3), "in order, table entries charged");
    assert_eq!(keys(&plain, 1), (vec![9, 9, 9, 6], 4));
    // Ids 2, 1 and 0, each read from the start: 3, 2 and 1 entries.
    let behind = 3 + 2 + 1;
    assert_eq!(keys(&interned, 1), (vec![9, 9, 9, 6], 4 + behind), "table entries charged");
}

/// A reply reads the table once, however many keys it writes through it.
#[test]
fn a_reply_of_an_interned_value_is_charged_one_pass_of_its_table() {
    let element = r#"{"gamma-key":4,"beta--key":5,"alpha-key":6}"#;
    let rows = [element; 200].join(",");
    let (plain, interned) = both_forms(&format!("[{{\"alpha-key\":1}},{rows}]"));
    let text = |bytes: &[u8]| {
        spent(bytes, SerializeStop::TooManyEntries, |root, meter| {
            let mut out = Vec::new();
            let opts = SerializeOpts::default();
            serialize_into_bounded(root, &opts, &mut out, usize::MAX, meter)?;
            Ok(out)
        })
    };
    let ((plain_text, blocks), (interned_text, charged)) = (text(&plain), text(&interned));
    assert_eq!(interned_text, plain_text);
    assert_eq!(blocks, plain_text.len().div_ceil(64) as u64);
    assert_eq!(charged, blocks + 3, "table entries charged");
}

/// A reply of values of several documents reads each one's keys through its
/// own table, each table passed once a run of its values.
#[test]
fn a_reply_reads_each_values_keys_through_its_own_table() {
    let two = |key: &str| format!(r#"[{{"{key}":1}},{{"{key}":2}}]"#);
    let (first, second) = (two("first-documents-key"), two("the-seconds"));
    let (first_bytes, second_bytes) = (both_forms(&first).1, both_forms(&second).1);
    let value = |bytes| Reply::Value(TapeDoc::from_bytes(bytes).expect("validates").root());
    let values = [&first_bytes, &first_bytes, &second_bytes, &first_bytes];
    let reply = Reply::Array(values.map(|bytes: &Vec<u8>| value(bytes)).into());
    let mut meter = EntryMeter::new();
    let before = meter.left();
    let mut out = Vec::new();
    serialize_reply_into_bounded(&reply, &Default::default(), &mut out, usize::MAX, &mut meter)
        .expect("under the ceiling");
    let text = String::from_utf8(out).expect("JSON text");
    assert_eq!(text, format!("[{first},{first},{second},{first}]"));
    let blocks = text.len().div_ceil(64) as u64;
    assert_eq!(before - meter.left(), blocks + 3, "three tables of one key, table entries charged");
}

/// A selection that reads no key walks no table, and neither does a count: the
/// charge is the plain form's, and the one table walk of each search.
#[test]
fn a_walk_past_tabled_keys_is_charged_its_searches_alone() {
    let keys = 2_000u64;
    let one: Vec<String> = (0..keys).map(|i| format!("\"key-number-{i:06}\":0")).collect();
    let (plain, interned) = both_forms(&format!("[{{{0}}},{{{0}}}]", one.join(",")));
    let walk = |bytes: &[u8], path: &str| {
        let program = compile(path.as_bytes()).expect("compiles");
        spent(bytes, EvalError::TooManyEntries, |root, meter| {
            Ok(eval(&program, root, &EvalLimits::default(), meter)?.len())
        })
    };
    for (path, searches) in [("$..zz", 2), ("$[*].*", 0), ("$..*", 0), ("$[*].zz", 2)] {
        let ((matched, charged), (interned_matched, with_table)) =
            (walk(&plain, path), walk(&interned, path));
        assert_eq!(interned_matched, matched, "{path}");
        assert_eq!(with_table, charged + searches * keys, "{path}: table entries charged");
    }
    let counted = |bytes: &[u8]| {
        spent(bytes, EvalError::TooManyEntries, |root, meter| object_at(root, 1).len(meter))
    };
    assert_eq!(counted(&interned), counted(&plain));
}
