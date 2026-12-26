//! The index-equivalence oracle's two sides, each its own reading of one
//! cell's index: what its documents derive ([`truth_rows`]) and what its tree
//! holds ([`tree_rows`]), as typed values in the type's own order.
//!
//! The truth shares no evaluator and no key layout with maintenance. A path
//! is walked a list at a time over the owned document ([`nodelist`]), a value
//! stays typed ([`Typed`]) and is never encoded, and a tree's bytes are read
//! back by the inverse written here ([`typed_of_key`]). It shares two things
//! by contract: the document's reader, which other oracles judge, and
//! `index_scalar_coerce`, the one admission table (ADR-0074 D4).
//!
//! A comparison is of two lists, so it holds a tree's content and its order.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use inf_doc::TapeDoc;
use inf_doc::model::{Value, from_tape};
use inf_foundation::time::Nanos;
use inf_store::{
    CheckpointImage, IndexId, IndexKeyType, IndexScalar, KeySkip, Keyspace, NsId, OrderedCursor,
    index_scalar_coerce,
};

/// A key's value in its declared type. `Unread` is a key no value of the type
/// encodes to: no truth row equals it, so a tree that holds one is red.
#[derive(Clone, Debug)]
pub(crate) enum Typed {
    Bool(bool),
    I64(i64),
    F64(f64),
    Utf8(String),
    Unread(Vec<u8>),
}

impl Typed {
    /// A derived `f64`: −0.0 and 0.0 are one key (ADR-0074 D2), a rule of the
    /// key's encoder and not of the shared coercion.
    fn derived_f64(value: f64) -> Typed {
        Typed::F64(if value == 0.0 { 0.0 } else { value })
    }

    fn rank(&self) -> u8 {
        match self {
            Typed::Bool(_) => 0,
            Typed::I64(_) => 1,
            Typed::F64(_) => 2,
            Typed::Utf8(_) => 3,
            Typed::Unread(_) => 4,
        }
    }
}

/// The declared type's order: `f64` by its total order, a string by its bytes.
impl Ord for Typed {
    fn cmp(&self, other: &Typed) -> Ordering {
        match (self, other) {
            (Typed::Bool(a), Typed::Bool(b)) => a.cmp(b),
            (Typed::I64(a), Typed::I64(b)) => a.cmp(b),
            (Typed::F64(a), Typed::F64(b)) => a.total_cmp(b),
            (Typed::Utf8(a), Typed::Utf8(b)) => a.cmp(b),
            (Typed::Unread(a), Typed::Unread(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Typed {
    fn partial_cmp(&self, other: &Typed) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Typed {
    fn eq(&self, other: &Typed) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Typed {}

/// One index entry: a typed value and its document's reference.
pub(crate) type Row = (Typed, u64);

/// One step of an index path: the whole of the path fence's vocabulary.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Child(String),
    Any,
    At(i64),
}

/// The steps of a path of the harness: `$`, then `.name`, `[*]` and `[i]`.
/// `None` for any other text: this is no JSONPath parser.
fn steps_of(path: &str) -> Option<Vec<Step>> {
    let mut rest = path.strip_prefix('$')?;
    let mut steps = Vec::new();
    while !rest.is_empty() {
        if let Some(name) = rest.strip_prefix('.') {
            let end = name.find(['.', '[']).unwrap_or(name.len());
            let (name, after) = name.split_at(end);
            let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            if name.is_empty() || !name.bytes().all(plain) {
                return None;
            }
            steps.push(Step::Child(name.to_owned()));
            rest = after;
        } else {
            let (inner, after) = rest.strip_prefix('[')?.split_once(']')?;
            steps.push(match inner {
                "*" => Step::Any,
                at => Step::At(at.parse().ok()?),
            });
            rest = after;
        }
    }
    Some(steps)
}

/// What a step selects of one node, in order:
/// - a child, an object's first member of that name (ADR-0036 D5);
/// - `[*]`, an object's members or an array's elements;
/// - `[i]`, an array's element, a negative `i` counted from its end.
///
/// Nothing on a node of any other kind, a missing name or a place past
/// either end.
fn select<'v>(step: &Step, node: &'v Value) -> Vec<&'v Value> {
    match (step, node) {
        (Step::Child(name), Value::Obj(members)) => {
            let named = members.iter().find(|(member, _)| member == name);
            named.map(|(_, value)| value).into_iter().collect()
        }
        (Step::Any, Value::Obj(members)) => members.iter().map(|(_, value)| value).collect(),
        (Step::Any, Value::Arr(elements)) => elements.iter().collect(),
        (Step::At(at), Value::Arr(elements)) => {
            let back = usize::try_from(at.unsigned_abs()).ok();
            let place =
                if *at < 0 { back.and_then(|n| elements.len().checked_sub(n)) } else { back };
            place.and_then(|place| elements.get(place)).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// The nodes a path matches, a whole list a step: not the engine's walk.
fn nodelist<'v>(steps: &[Step], root: &'v Value) -> Vec<&'v Value> {
    let mut nodes = vec![root];
    for step in steps {
        nodes = nodes.into_iter().flat_map(|node| select(step, node)).collect();
    }
    nodes
}

/// What the scan met on its way to the rows: the kinds of value an index
/// admits changed, or refuses, so a run can say its corpus held them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Met {
    /// An integer in an `f64` index or an integral `f64` in an `i64` one.
    pub(crate) coerced: u64,
    /// A −0.0, whose row is 0.0's.
    pub(crate) zeros: u64,
    pub(crate) inexact: u64,
    pub(crate) sparse: u64,
    pub(crate) too_long: u64,
}

impl Met {
    fn note(&mut self, key_type: IndexKeyType, value: &Value) {
        let kept = typed_of_value(key_type, value);
        match (kept, value) {
            (Ok(Typed::I64(_)), Value::F64(_)) | (Ok(Typed::F64(_)), Value::I64(_)) => {
                self.coerced += 1;
            }
            (Ok(_), Value::F64(f)) if f.to_bits() == (-0.0f64).to_bits() => self.zeros += 1,
            (Ok(_), _) => {}
            (Err(KeySkip::Inexact), _) => self.inexact += 1,
            (Err(KeySkip::TooLong), _) => self.too_long += 1,
            (Err(KeySkip::Sparse | KeySkip::NotANumber), _) => self.sparse += 1,
        }
    }
}

/// A matched node as an index of `key_type` admits it, or why it has no row.
/// A container is never a key.
fn typed_of_value(key_type: IndexKeyType, value: &Value) -> Result<Typed, KeySkip> {
    let scalar = match value {
        Value::Null => IndexScalar::Null,
        Value::Bool(b) => IndexScalar::Bool(*b),
        Value::I64(v) => IndexScalar::I64(*v),
        Value::F64(f) => IndexScalar::F64(*f),
        Value::Str(text) => IndexScalar::Utf8(text),
        Value::Arr(_) | Value::Obj(_) => return Err(KeySkip::Sparse),
    };
    Ok(match index_scalar_coerce(key_type, scalar)? {
        IndexScalar::Bool(b) => Typed::Bool(b),
        IndexScalar::I64(v) => Typed::I64(v),
        IndexScalar::F64(f) => Typed::derived_f64(f),
        IndexScalar::Utf8(text) => Typed::Utf8(text.to_owned()),
        IndexScalar::Null => return Err(KeySkip::Sparse),
    })
}

/// The value a tree's key holds, read by the layout's inverse (ADR-0074 D2)
/// and by no function of the encoder. What it reads it does not repair: a
/// kept −0.0 stays −0.0, which no truth row is.
fn typed_of_key(key_type: IndexKeyType, key: &[u8]) -> Typed {
    let word = <[u8; 8]>::try_from(key).map(u64::from_be_bytes);
    let read = match (key_type, word) {
        (IndexKeyType::Utf8, _) => utf8_of_key(key).map(Typed::Utf8),
        (IndexKeyType::Bool, Ok(0)) => Some(Typed::Bool(false)),
        (IndexKeyType::Bool, Ok(1)) => Some(Typed::Bool(true)),
        // Offset binary: `MIN` is the zero word.
        (IndexKeyType::I64, Ok(word)) => {
            let from_min = i128::from(word) + i128::from(i64::MIN);
            i64::try_from(from_min).ok().map(Typed::I64)
        }
        // A positive value's word has the top bit set beside its own bits; a
        // negative one's is its bits inverted.
        (IndexKeyType::F64, Ok(word)) if word >= 1 << 63 => {
            Some(Typed::F64(f64::from_bits(word - (1 << 63))))
        }
        (IndexKeyType::F64, Ok(word)) => Some(Typed::F64(f64::from_bits(u64::MAX - word))),
        (IndexKeyType::Bool | IndexKeyType::I64 | IndexKeyType::F64, _) => None,
    };
    read.unwrap_or_else(|| Typed::Unread(key.to_vec()))
}

/// A string key's text: its bytes, each NUL as `00 FF`, then a lone `00`.
fn utf8_of_key(key: &[u8]) -> Option<String> {
    let (&end, mut body) = key.split_last()?;
    if end != 0 {
        return None;
    }
    let mut text = Vec::with_capacity(body.len());
    while let Some((&byte, after)) = body.split_first() {
        text.push(byte);
        body = if byte == 0 { after.strip_prefix(&[0xFF])? } else { after };
    }
    String::from_utf8(text).ok()
}

/// What one cell's documents derive under `path` as a `key_type` index, in
/// the type's order then by reference.
pub(crate) fn truth_rows(
    ks: &Keyspace,
    ns: NsId,
    path: &str,
    key_type: IndexKeyType,
    now: Nanos,
) -> Vec<Row> {
    truth(ks, ns, path, key_type, now).rows
}

/// One cell's truth, and what its scan met.
#[derive(Debug, Default)]
pub(crate) struct Truth {
    pub(crate) rows: Vec<Row>,
    /// Documents scanned, an expired one not among them.
    pub(crate) docs: u64,
    pub(crate) met: Met,
}

/// [`truth_rows`] with its scan's counts: the scan is the read-only digest
/// walk a checkpoint reads the store by.
///
/// # Panics
/// On a path [`steps_of`] does not read: a harness's constant.
pub(crate) fn truth(
    ks: &Keyspace,
    ns: NsId,
    path: &str,
    key_type: IndexKeyType,
    now: Nanos,
) -> Truth {
    let steps = steps_of(path).expect("a path of the harness's index grammar");
    // A numbered database's store is not a named namespace's.
    let numbered = || usize::try_from(ns.0).ok().and_then(|db| ks.db(db));
    let Some(store) = ks.ns_store(ns).or_else(numbered) else { return Truth::default() };
    // An entry is a (value, document) pair once, however many matches yield it.
    let mut rows = BTreeSet::new();
    let mut scanned = Truth::default();
    let mut cursor = 0u64;
    loop {
        cursor = store.digest_checkpoint_images(cursor, 128, now, |key, image, _expire| {
            let CheckpointImage::JsonDoc { idoc, .. } = image else { return };
            let document = from_tape(&TapeDoc::from_validated_bytes(idoc));
            let entry_ref = ks.hasher().hash(key);
            scanned.docs += 1;
            for node in nodelist(&steps, &document) {
                scanned.met.note(key_type, node);
                rows.extend(typed_of_value(key_type, node).map(|value| (value, entry_ref)));
            }
        });
        if cursor == 0 {
            return Truth { rows: rows.into_iter().collect(), ..scanned };
        }
    }
}

/// One cell's tree, decoded in the tree's own order.
pub(crate) fn tree_rows(ks: &Keyspace, ns: NsId, id: IndexId, key_type: IndexKeyType) -> Vec<Row> {
    let mut rows = Vec::new();
    let Some(tree) = ks.idx_tree(ns, id) else { return rows };
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        rows.push((typed_of_key(key_type, key), entry_ref.to_raw()));
    }
    rows
}

/// How a tree's rows differ from the truth's, for a violation's line: what it
/// lacks, what it holds of no document, and the first place the lists part.
/// Neither missing nor stale is a tree out of its order.
pub(crate) fn difference(truth: &[Row], tree: &[Row]) -> String {
    let (wanted, held): (BTreeSet<&Row>, BTreeSet<&Row>) =
        (truth.iter().collect(), tree.iter().collect());
    let at = truth.iter().zip(tree).take_while(|(a, b)| a == b).count();
    format!(
        "{} missing, {} stale; {} derived, {} in the tree; at row {at} the documents hold {:?}, \
         the tree {:?}",
        wanted.difference(&held).count(),
        held.difference(&wanted).count(),
        truth.len(),
        tree.len(),
        truth.get(at),
        tree.get(at)
    )
}

#[cfg(test)]
mod tests {
    use inf_doc::MatchValue;
    use inf_doc::model::encode;
    use inf_doc::path::{EntryMeter, EvalLimits, compile, eval};
    use inf_foundation::rng::{Entropy, SplitMix64};
    use inf_store::{IndexKeyBuf, index_key_encode};

    use super::*;

    fn text(s: &str) -> Value {
        Value::Str(s.to_owned())
    }

    fn object(members: &[(&str, Value)]) -> Value {
        Value::Obj(
            members.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect(),
        )
    }

    fn selected<'v>(path: &str, root: &'v Value) -> Vec<&'v Value> {
        nodelist(&steps_of(path).expect("a path of the grammar"), root)
    }

    #[test]
    fn a_path_is_read_by_its_own_grammar() {
        let child = |name: &str| Step::Child(name.to_owned());
        assert_eq!(steps_of("$"), Some(vec![]));
        assert_eq!(steps_of("$.o.f"), Some(vec![child("o"), child("f")]));
        assert_eq!(steps_of("$.t[*]"), Some(vec![child("t"), Step::Any]));
        assert_eq!(steps_of("$.t2[1][-2]"), Some(vec![child("t2"), Step::At(1), Step::At(-2)]));
        for refused in ["", "t", "$t", "$.", "$..a", "$.a b", "$[", "$[1", "$[x]", "$['a']"] {
            assert_eq!(steps_of(refused), None, "{refused} is outside the grammar");
        }
    }

    /// Each arm of [`select`] against nodes written by hand, the kinds it
    /// selects nothing of among them.
    #[test]
    fn each_step_selects_its_nodes() {
        let elements = Value::Arr(vec![Value::I64(1), text("x"), Value::I64(1)]);
        let twice = object(&[("a", Value::I64(1)), ("b", Value::Null), ("a", Value::I64(2))]);
        let root = object(&[("t", elements), ("o", twice), ("s", text("leaf"))]);
        assert_eq!(selected("$", &root), [&root]);
        assert_eq!(selected("$.o.a", &root), [&Value::I64(1)], "the first member of the name");
        assert_eq!(selected("$.t[*]", &root), [&Value::I64(1), &text("x"), &Value::I64(1)]);
        assert_eq!(selected("$.o[*]", &root), [&Value::I64(1), &Value::Null, &Value::I64(2)]);
        assert_eq!(selected("$.t[1]", &root), [&text("x")]);
        assert_eq!(selected("$.t[-3]", &root), [&Value::I64(1)]);
        for nothing in
            ["$.t[3]", "$.t[-4]", "$.o[0]", "$.s[0]", "$.s[*]", "$.s.a", "$.t.a", "$.none", "$[0]"]
        {
            assert!(selected(nothing, &root).is_empty(), "{nothing} selected a node");
        }
    }

    /// Every boundary value of a type, in its order: the tree's key of each
    /// reads back as the value, and the keys' byte order is this one.
    #[test]
    fn a_key_reads_back_as_its_value_in_order() {
        let i64s = [i64::MIN, i64::MIN + 1, -1, 0, 1, (1 << 53) - 1, 1 << 53, (1 << 53) + 1];
        let i64s = i64s.into_iter().chain([i64::MAX - 1, i64::MAX]).map(Value::I64).collect();
        let two_pow = |exponent: i32| 2f64.powi(exponent);
        let f64s = [f64::MIN, -1.5, 0.0, 5e-324, 0.1, two_pow(53), two_pow(63), f64::MAX];
        let longest = "x".repeat(longest_admitted());
        let strings = ["", "a", "a\0", "a\0b", "a\u{ff}", "b", &longest, "\u{10ffff}"];
        let rows: [(IndexKeyType, Vec<Value>); 4] = [
            (IndexKeyType::I64, i64s),
            (IndexKeyType::F64, f64s.into_iter().map(Value::F64).collect()),
            (IndexKeyType::Utf8, strings.into_iter().map(text).collect()),
            (IndexKeyType::Bool, vec![Value::Bool(false), Value::Bool(true)]),
        ];
        for (key_type, values) in rows {
            let typed: Vec<Typed> = values
                .iter()
                .map(|value| typed_of_value(key_type, value).expect("an admitted value"))
                .collect();
            let keys: Vec<Vec<u8>> = values.iter().map(|value| key(key_type, value)).collect();
            for (value, key) in typed.iter().zip(&keys) {
                assert_eq!(&typed_of_key(key_type, key), value, "{key:02x?}");
            }
            assert!(typed.is_sorted_by(|a, b| a < b), "{typed:?}");
            assert!(keys.is_sorted_by(|a, b| a < b), "{keys:02x?}");
        }
    }

    /// The two rules the shared coercion leaves to the encoder, and the
    /// values no row holds.
    #[test]
    fn a_zero_has_one_row_and_a_refused_value_none() {
        let zero = typed_of_value(IndexKeyType::F64, &Value::F64(-0.0)).expect("a zero");
        assert_eq!(zero, Typed::F64(0.0));
        let kept = u64::MAX - (-0.0f64).to_bits();
        assert_ne!(typed_of_key(IndexKeyType::F64, &kept.to_be_bytes()), zero, "a kept −0.0");
        assert_eq!(typed_of_value(IndexKeyType::I64, &Value::F64(7.0)), Ok(Typed::I64(7)));
        assert_eq!(typed_of_value(IndexKeyType::F64, &Value::I64(7)), Ok(Typed::F64(7.0)));
        for (key_type, none, why) in [
            (IndexKeyType::I64, Value::F64(3.5), KeySkip::Inexact),
            (IndexKeyType::I64, text("7"), KeySkip::Sparse),
            (IndexKeyType::F64, Value::I64((1 << 60) + 1), KeySkip::Inexact),
            (IndexKeyType::Utf8, text(&"x".repeat(longest_admitted() + 1)), KeySkip::TooLong),
            (IndexKeyType::Utf8, Value::Null, KeySkip::Sparse),
            (IndexKeyType::Bool, Value::I64(1), KeySkip::Sparse),
            (IndexKeyType::Bool, Value::Arr(vec![Value::Bool(true)]), KeySkip::Sparse),
        ] {
            assert_eq!(typed_of_value(key_type, &none), Err(why), "{key_type:?} {none:?}");
        }
    }

    /// A key no value encodes to is its own row, never a skipped one.
    #[test]
    fn an_unreadable_key_is_a_row_of_its_own() {
        for (key_type, key) in [
            (IndexKeyType::I64, &b"short"[..]),
            (IndexKeyType::F64, b"nine bytes"),
            (IndexKeyType::Bool, &[0, 0, 0, 0, 0, 0, 0, 2]),
            (IndexKeyType::Utf8, b""),
            (IndexKeyType::Utf8, b"open"),
            (IndexKeyType::Utf8, &[b'a', 0, b'b', 0]),
            (IndexKeyType::Utf8, &[b'a', 0, 0]),
            (IndexKeyType::Utf8, &[0xFF, 0]),
        ] {
            assert_eq!(typed_of_key(key_type, key), Typed::Unread(key.to_vec()), "{key:02x?}");
        }
    }

    #[test]
    fn a_difference_names_the_first_row_that_parts() {
        let row = |value: i64| (Typed::I64(value), 9);
        let (truth, tree) = ([row(1), row(2), row(3)], [row(1), row(3), row(2)]);
        assert_ne!(truth, tree, "two orders of one set are two trees");
        assert!(difference(&truth, &tree).starts_with("0 missing, 0 stale;"));
        let short = difference(&truth, &tree[..2]);
        assert!(short.starts_with("1 missing, 0 stale; 3 derived, 2 in the tree; at row 1"));
    }

    /// The longest text of one-byte characters a key admits: its terminator
    /// is a byte of the cap (ADR-0074 D3).
    fn longest_admitted() -> usize {
        inf_store::ORDERED_KEY_MAX - 1
    }

    /// The engine's own key of a value: this suite's second opinion, never
    /// the truth's.
    fn key(key_type: IndexKeyType, value: &Value) -> Vec<u8> {
        let scalar = match value {
            Value::Bool(b) => IndexScalar::Bool(*b),
            Value::I64(v) => IndexScalar::I64(*v),
            Value::F64(f) => IndexScalar::F64(*f),
            Value::Str(text) => IndexScalar::Utf8(text),
            Value::Null | Value::Arr(_) | Value::Obj(_) => panic!("no key of {value:?}"),
        };
        let mut buf = IndexKeyBuf::new();
        index_key_encode(key_type, scalar, &mut buf).expect("an admitted value");
        buf.as_bytes().to_vec()
    }

    /// Paths of one to four steps over three names, so a path often matches.
    fn drawn_path(rng: &mut SplitMix64) -> String {
        let mut path = "$".to_owned();
        for _ in 0..=rng.next_u64() % 4 {
            path.push_str(match rng.next_u64() % 8 {
                0 | 1 => ".a",
                2 => ".b",
                3 => ".c",
                4 | 5 => "[*]",
                6 => ["[0]", "[1]", "[2]"][(rng.next_u64() % 3) as usize],
                _ => ["[-1]", "[-2]", "[-3]"][(rng.next_u64() % 3) as usize],
            });
        }
        path
    }

    /// A document of the drawn paths' names, a name repeated in an object now
    /// and then: a tape holds one, and a step reads its first member.
    fn drawn_value(rng: &mut SplitMix64, depth: u32) -> Value {
        let count = rng.next_u64() % 4;
        match rng.next_u64() % if depth == 0 { 5 } else { 10 } {
            0 => Value::Null,
            1 => Value::Bool(rng.next_u64().is_multiple_of(2)),
            2 => Value::I64(rng.next_u64().cast_signed()),
            3 => Value::F64((rng.next_u64() % 1000) as f64 / 8.0),
            4 => text(["", "x", "long enough to leave a cursor's first word"][count as usize % 3]),
            5 | 6 => Value::Arr((0..count).map(|_| drawn_value(rng, depth - 1)).collect()),
            _ => {
                let name = |rng: &mut SplitMix64| ["a", "b", "c"][(rng.next_u64() % 3) as usize];
                let member =
                    |rng: &mut SplitMix64| (name(rng).to_owned(), drawn_value(rng, depth - 1));
                Value::Obj((0..=count).map(|_| member(rng)).collect())
            }
        }
    }

    /// A container: a scalar's document matches the bare `$` alone.
    fn drawn_root(rng: &mut SplitMix64) -> Value {
        loop {
            let root = drawn_value(rng, 5);
            if matches!(root, Value::Arr(_) | Value::Obj(_)) {
                return root;
            }
        }
    }

    /// The naive evaluator is the engine's, scalar for scalar in order, over
    /// drawn documents and paths of the fence: a wrong arm of either is red
    /// here before a seed is. This test alone names the engine's.
    #[test]
    fn the_naive_evaluator_is_the_engines_in_order() {
        let mut rng = SplitMix64::new(0x0E0A_11E5);
        let (mut matched, mut many) = (0u32, 0u32);
        for case in 0..20_000u32 {
            let (path, root) = (drawn_path(&mut rng), drawn_root(&mut rng));
            let tape = encode(&root).expect("a small document");
            let document = TapeDoc::from_bytes(&tape).expect("a valid tape");
            assert_eq!(from_tape(&document), root, "case {case}: the reader");
            let program = compile(path.as_bytes()).expect("a fence path");
            assert!(program.within_index_fence(), "case {case}: {path} is outside the fence");
            #[allow(clippy::disallowed_methods, reason = "meter: one a document of this test")]
            let mut meter = EntryMeter::new();
            let read = eval(&program, document.root(), &EvalLimits::default(), &mut meter)
                .expect("a small document's evaluation");
            let theirs: Vec<Value> = read.values().iter().map(|&value| scalar(value)).collect();
            let ours = selected(&path, &root);
            let ours: Vec<Value> = ours.into_iter().map(without_children).collect();
            assert_eq!(ours, theirs, "case {case}: {path} over {root:?}");
            matched += u32::from(!ours.is_empty());
            many += u32::from(ours.len() > 1);
        }
        assert!(matched > 3_000 && many > 1_000, "VACUOUS: {matched} matched, {many} many");
    }

    /// A container's own row is its kind alone: an index holds no container.
    fn without_children(node: &Value) -> Value {
        match node {
            Value::Arr(_) => Value::Arr(Vec::new()),
            Value::Obj(_) => Value::Obj(Vec::new()),
            Value::Null | Value::Bool(_) | Value::I64(_) | Value::F64(_) | Value::Str(_) => {
                node.clone()
            }
        }
    }

    fn scalar(value: MatchValue<'_>) -> Value {
        match value {
            MatchValue::Arr(_) => Value::Arr(Vec::new()),
            MatchValue::Obj(_) => Value::Obj(Vec::new()),
            MatchValue::Null
            | MatchValue::Bool(_)
            | MatchValue::I64(_)
            | MatchValue::F64(_)
            | MatchValue::Str(_) => inf_doc::model::from_cursor(value),
        }
    }
}
