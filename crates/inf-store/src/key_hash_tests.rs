//! What each write of the store tier hashes of its keys, and where it files
//! what it wrote (ADR-0232 K1). A record placed under another key's hash, or
//! under another secret's, is a key lost with no error, so the one table of
//! writes below is read twice: for its count, and for each live key's place in
//! the lookup table and in the index tree.

use core::cell::Cell;
use std::collections::BTreeSet;

use inf_doc::path::compile;
use inf_doc::{ApplyOp, CanonicalDoc, JsonParser};
use inf_foundation::CellId;
use inf_foundation::bounded::CapCensus;
use inf_foundation::time::Nanos;
use inf_log::{DocLineage, FsyncClass, RecordView as LogRecordView};

use crate::doc::{DocPayload, JsonSetOptions, JsonSetOutcome, payload_of};
use crate::index_maint::IndexReplay;
use crate::store::record_at;
use crate::{
    CopyResult, ExpireCond, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec, IndexState,
    InternalDeadline, KeyHasher, Keyspace, NoSpill, NsId, NsMode, NsSpec, OpError, OrderedCursor,
    PkRef, ReplayOutcome, SetExpire, SetOptions, StoreConfig, StoreMut, WallAnchor, drive_record,
    index_key_encode,
};

thread_local! {
    /// Hashes the stores of this thread made of a write's own key.
    static HASHES: Cell<u64> = const { Cell::new(0) };
}

/// `CellStore::hash_key` and `CellStore::hashed` tell of each hash they make.
pub(crate) fn note_hash() {
    HASHES.set(HASHES.get() + 1);
}

/// The node's secret, and no default's: a pair made by `KeyHasher::default()`
/// finds nothing here.
const SECRET: KeyHasher = KeyHasher::from_keys(0x5EC2_E700_0000_0001, 0xB0A7_0000_0000_0002);
const DB0: NsId = NsId(0);
const DB1: NsId = NsId(1);
/// A durable namespace: the replay's.
const LOGGED: NsId = NsId(16);
const T0: Nanos = Nanos(1_000_000_000);
/// Past every deadline the seeds set.
const LATER: Nanos = Nanos(9_000_000_000);
const SOON: SetExpire = SetExpire::At(Nanos(2_000_000_000));

/// Past this a tape is a blob, and past [`TREE_BYTES`] a tree.
const INLINE_BYTES: usize = 512;
const TREE_BYTES: usize = 4096;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Form {
    Text,
    Inline,
    Blob,
    Tree,
}

/// A key live after a write: how its value is placed, its version, and its
/// `$.v`, the one value it is indexed by.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Live(NsId, &'static [u8], Form, u32, i64);

/// Hashes of its keys a write makes, on a store of no index and of one.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Hashes {
    plain: u64,
    indexed: u64,
}

struct Write {
    name: &'static str,
    /// The keys the plane brackets it by; none where it brackets itself.
    keys: &'static [&'static [u8]],
    hashes: Hashes,
    seed: fn(&mut Keyspace),
    run: fn(&mut Keyspace),
    after: &'static [Live],
}

/// `{"v":v,"b":true}`, padded to its placement.
fn document(v: i64, form: Form) -> Vec<u8> {
    let pad = match form {
        Form::Text => unreachable!("a document's form"),
        Form::Inline => 0,
        Form::Blob => INLINE_BYTES,
        Form::Tree => TREE_BYTES,
    };
    let json = format!(r#"{{"v":{v},"b":true,"p":"{}"}}"#, "x".repeat(pad));
    JsonParser::new().parse(json.as_bytes()).expect("a test document")
}

fn set_with(ks: &mut Keyspace, key: &[u8], (v, form): (i64, Form), expire: SetExpire, now: Nanos) {
    let bytes = document(v, form);
    let idoc = CanonicalDoc::validate(&bytes).expect("canonical");
    let options = JsonSetOptions { expire, ..JsonSetOptions::default() };
    ks.db_mut(0).json_set(key, &idoc, options, now).expect("set");
}

fn set(ks: &mut Keyspace, key: &[u8], v: i64, form: Form) {
    set_with(ks, key, (v, form), SetExpire::Clear, T0);
}

/// [`set`] in its own bracket: a seed's.
fn put(ks: &mut Keyspace, key: &[u8], v: i64, form: Form) {
    bracketed(ks, &[key], |ks| set(ks, key, v, form));
}

fn replace(ks: &mut Keyspace, key: &[u8], v: i64, form: Form) {
    let bytes = document(v, form);
    let idoc = CanonicalDoc::validate(&bytes).expect("canonical");
    assert!(ks.db_mut(0).json_replace(key, &idoc, T0).expect("replace"), "the key is live");
}

fn text(ks: &mut Keyspace, key: &[u8], options: SetOptions) {
    ks.db_mut(0).set(key, b"text", options, T0).expect("set");
}

fn replay(ks: &mut Keyspace, key: &[u8], version: u32, v: i64) {
    let idoc = document(v, Form::Inline);
    let lineage = DocLineage::FIRST;
    let record = LogRecordView::DocFull { ns: LOGGED, key, lineage, version, idoc: &idoc };
    let anchor = WallAnchor { internal_ms: 0, unix_ms: 0 };
    let outcome = drive_record(ks, &record, T0, anchor, &mut NoSpill, u64::MAX);
    assert_eq!(outcome.expect("replay"), ReplayOutcome::Applied);
}

fn nothing(_: &mut Keyspace) {}

const WRITES: &[Write] = &[
    Write {
        name: "JSON.SET of a new key, inline",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: nothing,
        run: |ks| set(ks, b"k", 1, Form::Inline),
        after: &[Live(DB0, b"k", Form::Inline, 1, 1)],
    },
    Write {
        name: "JSON.SET over an inline document",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| set(ks, b"k", 2, Form::Inline),
        after: &[Live(DB0, b"k", Form::Inline, 2, 2)],
    },
    Write {
        name: "JSON.SET of a blob over an inline document",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| set(ks, b"k", 2, Form::Blob),
        after: &[Live(DB0, b"k", Form::Blob, 2, 2)],
    },
    Write {
        name: "JSON.SET of a blob in place",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Blob),
        run: |ks| {
            let before = blob_of(ks, b"k");
            set(ks, b"k", 2, Form::Blob);
            assert_eq!(blob_of(ks, b"k"), before, "the blob was not rewritten in place");
        },
        after: &[Live(DB0, b"k", Form::Blob, 2, 2)],
    },
    Write {
        name: "JSON.SET of a new key, a tree",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: nothing,
        run: |ks| set(ks, b"k", 1, Form::Tree),
        after: &[Live(DB0, b"k", Form::Tree, 1, 1)],
    },
    Write {
        name: "JSON.SET of a tree over a tree",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Tree),
        run: |ks| set(ks, b"k", 2, Form::Tree),
        after: &[Live(DB0, b"k", Form::Tree, 2, 2)],
    },
    Write {
        name: "JSON.SET of an inline document over a tree",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Tree),
        run: |ks| set(ks, b"k", 2, Form::Inline),
        after: &[Live(DB0, b"k", Form::Inline, 2, 2)],
    },
    // The dead record goes at the lookup, so the version begins again.
    Write {
        name: "JSON.SET over a dead record",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| {
            bracketed(ks, &[b"k"], |ks| set_with(ks, b"k", (1, Form::Inline), SOON, T0));
        },
        run: |ks| set_with(ks, b"k", (2, Form::Inline), SetExpire::Clear, LATER),
        after: &[Live(DB0, b"k", Form::Inline, 1, 2)],
    },
    Write {
        name: "JSON.SET already expired, over a document",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| {
            let bytes = document(2, Form::Inline);
            let idoc = CanonicalDoc::validate(&bytes).expect("canonical");
            let expire = SetExpire::BeforeOrigin;
            let options = JsonSetOptions { expire, ..JsonSetOptions::default() };
            let outcome = ks.db_mut(0).json_set(b"k", &idoc, options, T0);
            assert_eq!(outcome, Ok(JsonSetOutcome::Removed));
        },
        after: &[],
    },
    Write {
        name: "JSON.SET over a string, refused",
        keys: &[b"s"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| text(ks, b"s", SetOptions::default()),
        run: |ks| {
            let bytes = document(2, Form::Inline);
            let idoc = CanonicalDoc::validate(&bytes).expect("canonical");
            let outcome = ks.db_mut(0).json_set(b"s", &idoc, JsonSetOptions::default(), T0);
            assert_eq!(outcome, Err(OpError::WrongType));
        },
        after: &[Live(DB0, b"s", Form::Text, 1, 0)],
    },
    Write {
        name: "a path edit, inline",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| replace(ks, b"k", 2, Form::Inline),
        after: &[Live(DB0, b"k", Form::Inline, 2, 2)],
    },
    Write {
        name: "a path edit, a tree",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Tree),
        run: |ks| replace(ks, b"k", 2, Form::Tree),
        after: &[Live(DB0, b"k", Form::Tree, 2, 2)],
    },
    Write {
        name: "a replayed document, new",
        keys: &[],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: nothing,
        run: |ks| replay(ks, b"k", 7, 1),
        after: &[Live(LOGGED, b"k", Form::Inline, 7, 1)],
    },
    Write {
        name: "a replayed document over another",
        keys: &[],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| replay(ks, b"k", 7, 1),
        run: |ks| replay(ks, b"k", 8, 2),
        after: &[Live(LOGGED, b"k", Form::Inline, 8, 2)],
    },
    Write {
        name: "COPY of a document",
        keys: &[],
        hashes: Hashes { plain: 2, indexed: 3 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| {
            assert_eq!(ks.db_mut(0).copy(b"k", b"c", false, T0), Ok(CopyResult::Copied));
        },
        after: &[Live(DB0, b"k", Form::Inline, 1, 1), Live(DB0, b"c", Form::Inline, 1, 1)],
    },
    Write {
        name: "COPY of a document over another",
        keys: &[],
        hashes: Hashes { plain: 2, indexed: 3 },
        seed: |ks| {
            put(ks, b"k", 1, Form::Inline);
            put(ks, b"c", 2, Form::Blob);
        },
        run: |ks| {
            assert_eq!(ks.db_mut(0).copy(b"k", b"c", true, T0), Ok(CopyResult::Copied));
        },
        after: &[Live(DB0, b"k", Form::Inline, 1, 1), Live(DB0, b"c", Form::Inline, 2, 1)],
    },
    Write {
        name: "COPY of a document into another database",
        keys: &[],
        hashes: Hashes { plain: 2, indexed: 3 },
        seed: |ks| put(ks, b"k", 1, Form::Blob),
        run: |ks| {
            assert_eq!(ks.copy_between(0, b"k", 1, b"c", false, T0), Ok(CopyResult::Copied));
        },
        after: &[Live(DB0, b"k", Form::Blob, 1, 1), Live(DB1, b"c", Form::Blob, 1, 1)],
    },
    Write {
        name: "a patch in place",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 3 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| {
            let path = compile(b"$.b").expect("a path");
            let patched = ks.db_mut(0).json_patch_scalar(b"k", &path, &ApplyOp::Toggle, T0);
            assert!(patched.expect("patch").is_some(), "the write took the general lane");
        },
        after: &[Live(DB0, b"k", Form::Inline, 2, 1)],
    },
    Write {
        name: "a form change to a tree",
        keys: &[b"k"],
        hashes: Hashes { plain: 2, indexed: 3 },
        seed: |ks| put(ks, b"k", 1, Form::Blob),
        run: |ks| assert_eq!(ks.db_mut(0).json_morph(b"k", T0), Ok(true)),
        after: &[Live(DB0, b"k", Form::Tree, 1, 1)],
    },
    Write {
        name: "EXPIRE of a document",
        keys: &[b"k"],
        hashes: Hashes { plain: 2, indexed: 3 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| {
            let at = Some(InternalDeadline::At(LATER));
            assert!(ks.db_mut(0).expire(b"k", at, ExpireCond::Always, T0), "a deadline set");
        },
        after: &[Live(DB0, b"k", Form::Inline, 2, 1)],
    },
    Write {
        name: "DEL of a document",
        keys: &[b"k"],
        hashes: Hashes { plain: 2, indexed: 3 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| assert!(ks.db_mut(0).del(b"k", T0), "a key removed"),
        after: &[],
    },
    Write {
        name: "RENAME of a document",
        keys: &[b"k", b"r"],
        hashes: Hashes { plain: 4, indexed: 8 },
        seed: |ks| put(ks, b"k", 1, Form::Inline),
        run: |ks| assert_eq!(ks.db_mut(0).rename(b"k", b"r", T0), Ok(true)),
        after: &[Live(DB0, b"r", Form::Inline, 1, 1)],
    },
    Write {
        name: "RENAME of a string",
        keys: &[b"s", b"r"],
        hashes: Hashes { plain: 4, indexed: 6 },
        seed: |ks| text(ks, b"s", SetOptions::default()),
        run: |ks| assert_eq!(ks.db_mut(0).rename(b"s", b"r", T0), Ok(true)),
        after: &[Live(DB0, b"r", Form::Text, 1, 0)],
    },
    Write {
        name: "SET over a document",
        keys: &[b"k"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| put(ks, b"k", 1, Form::Blob),
        run: |ks| text(ks, b"k", SetOptions::default()),
        after: &[Live(DB0, b"k", Form::Text, 2, 0)],
    },
    Write {
        name: "SET with EX",
        keys: &[b"s"],
        hashes: Hashes { plain: 1, indexed: 2 },
        seed: |ks| text(ks, b"s", SetOptions::default()),
        run: |ks| text(ks, b"s", SetOptions { expire: SOON, ..SetOptions::default() }),
        after: &[Live(DB0, b"s", Form::Text, 2, 0)],
    },
];

/// Two databases and a durable namespace, each with `$.v` over it or none.
fn keyspace(indexed: bool, hasher: KeyHasher) -> Keyspace {
    let census = CapCensus::new(CellId(0)).0;
    let config = StoreConfig {
        hasher,
        doc_inline_bytes_max: INLINE_BYTES,
        doc_morph_bytes_min: TREE_BYTES,
        ..StoreConfig::default()
    };
    let mut ks = Keyspace::new(config, &census);
    let spec = NsSpec {
        id: LOGGED,
        name: b"logged".to_vec(),
        mode: NsMode::Durable,
        fsync: Some(FsyncClass::Always),
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    ks.ns_create(spec, &census).expect("a durable namespace");
    ks.ns_store_mut(LOGGED).expect("created");
    ks.db_mut(1);
    if indexed {
        for ns in [DB0, DB1, LOGGED] {
            let id = index_of(ns);
            ks.idx_create(IndexSpec {
                id,
                generation: 1,
                ns,
                name: format!("v{}", id.0).into_bytes(),
                program: compile(b"$.v").expect("a path").as_bytes().to_vec(),
                key_type: IndexKeyType::I64,
                state: IndexState::Declared,
            })
            .expect("declare");
            ks.idx_set_converged(ns, id);
        }
        ks.idx_set_replay_for_tests(LOGGED, IndexReplay::Tail);
    }
    ks
}

fn index_of(ns: NsId) -> IndexId {
    IndexId(ns.0 + 1)
}

/// `body` in the bracket the plane opens over `keys` on database 0; over none,
/// `body` alone.
fn bracketed(ks: &mut Keyspace, keys: &[&[u8]], body: impl FnOnce(&mut Keyspace)) {
    if keys.is_empty() {
        return body(ks);
    }
    ks.idx_bracket_enter(DB0).expect("the guard is free");
    let bracket = ks.idx_bracket_begin(DB0, keys, None).expect("headroom");
    body(ks);
    ks.idx_bracket_commit(DB0, bracket);
    ks.idx_bracket_exit(DB0);
}

fn seeded(write: &Write, indexed: bool) -> Keyspace {
    let mut ks = keyspace(indexed, SECRET);
    (write.seed)(&mut ks);
    ks
}

/// The record of `key`, found by the secret's own hash of it and by no
/// function of the store that hashes.
fn found(store: &StoreMut<'_>, key: &[u8], secret: KeyHasher) -> Option<(Form, u32)> {
    let named = |addr| record_at(&store.arena, addr).key() == key;
    let addr = store.index.find(secret.hash(key), named)?;
    let record = record_at(&store.arena, addr);
    let form = match payload_of(&store.arena, addr, record.encoded_len()) {
        DocPayload::None => Form::Text,
        DocPayload::Inline { .. } => Form::Inline,
        DocPayload::Blob { .. } => Form::Blob,
        DocPayload::Tree { .. } => Form::Tree,
    };
    Some((form, record.version()))
}

fn blob_of(ks: &mut Keyspace, key: &[u8]) -> inf_alloc::ArenaAddr {
    let store = ks.db_mut(0);
    let named = |addr| record_at(&store.arena, addr).key() == key;
    let addr = store.index.find(SECRET.hash(key), named).expect("a live key");
    let len = record_at(&store.arena, addr).encoded_len();
    let DocPayload::Blob { addr: blob, .. } = payload_of(&store.arena, addr, len) else {
        panic!("not a blob")
    };
    blob
}

/// The entries `$.v` owes for `live` in `ns`: each value with its key's hash.
fn entries_due(ns: NsId, live: &[Live]) -> BTreeSet<(Vec<u8>, PkRef)> {
    let documents = live.iter().filter(|key| key.0 == ns && key.2 != Form::Text);
    documents
        .map(|&Live(_, key, _, _, v)| {
            let mut encoded = IndexKeyBuf::new();
            index_key_encode(IndexKeyType::I64, IndexScalar::I64(v), &mut encoded).expect("i64");
            (encoded.as_bytes().to_vec(), PkRef::from_key_hash(SECRET.hash(key)))
        })
        .collect()
}

fn entries_of(ks: &Keyspace, ns: NsId) -> BTreeSet<(Vec<u8>, PkRef)> {
    let tree = ks.idx_tree(ns, index_of(ns)).expect("attached");
    let mut cursor = OrderedCursor::from_start();
    let mut entries = BTreeSet::new();
    while let Some((key, entry_ref)) = tree.cursor_next(&mut cursor) {
        entries.insert((key.to_vec(), entry_ref));
    }
    entries
}

/// A write hashes its key once, and once more for its bracket; the writes that
/// still hash it again are counted here too, so a hash added to any is red.
/// The whole table is read before the verdict.
#[test]
fn a_document_write_hashes_its_key_once() {
    let mut unequal = Vec::new();
    for write in WRITES {
        let [plain, indexed] = [false, true].map(|indexed| {
            let mut ks = seeded(write, indexed);
            let before = HASHES.get();
            bracketed(&mut ks, write.keys, write.run);
            HASHES.get() - before
        });
        let hashes = Hashes { plain, indexed };
        if hashes != write.hashes {
            unequal.push(format!("{}: {hashes:?}, not {:?}", write.name, write.hashes));
        }
    }
    assert!(unequal.is_empty(), "a write hashes its key more or less: {unequal:#?}");
}

/// Every write leaves each live key found by its own hash under the node's
/// secret, and no record beside them: as many records as live keys, each key
/// found, so none is filed where no lookup of it goes. The index holds each
/// document's value under that hash and nothing else.
#[test]
fn a_write_files_its_record_and_its_entry_under_its_keys_hash() {
    for (write, indexed) in WRITES.iter().flat_map(|write| [(write, false), (write, true)]) {
        let mut ks = seeded(write, indexed);
        bracketed(&mut ks, write.keys, write.run);
        for ns in [DB0, DB1, LOGGED] {
            let live = || write.after.iter().filter(|key| key.0 == ns);
            let store = if ns == LOGGED {
                ks.ns_store_mut(ns).expect("created")
            } else {
                ks.db_mut(ns.0 as usize)
            };
            for &Live(_, key, form, version, _) in live() {
                let at = found(&store, key, SECRET);
                assert_eq!(at, Some((form, version)), "{}: a key lost, {key:?}", write.name);
            }
            assert_eq!(store.len(), live().count(), "{}: a record no key names", write.name);
            if indexed {
                let due = entries_due(ns, write.after);
                assert_eq!(entries_of(&ks, ns), due, "{}: its entries in {ns:?}", write.name);
            }
        }
    }
}

/// A document that comes from a store of another secret, as a replayed or a
/// moved one may, is filed by the secret of the store that writes it.
#[test]
fn a_document_from_another_secret_is_filed_by_its_new_stores() {
    let other = KeyHasher::from_keys(3, 4);
    let mut source = keyspace(false, other);
    set(&mut source, b"k", 1, Form::Blob);
    let moved = source.db_mut(0).copy_out(b"k", T0).expect("a live document");
    let mut ks = keyspace(false, SECRET);
    let mut store = ks.db_mut(0);
    assert_eq!(store.copy_in(b"k", &moved, false, T0), Ok(CopyResult::Copied));
    assert_eq!(found(&store, b"k", SECRET), Some((Form::Blob, 1)), "a key lost");
    assert_eq!(found(&store, b"k", other), None, "filed under the secret it came from");
}

/// The log's image of a key that came with its hash makes none, and is the
/// image the key alone reads; a pair of a key not there reads none.
#[test]
fn an_image_read_by_a_pair_makes_no_hash() {
    let config = StoreConfig { hasher: SECRET, ..StoreConfig::default() };
    let mut ks = Keyspace::new(config, &CapCensus::new(CellId(0)).0);
    let options = SetOptions { expire: SOON, ..SetOptions::default() };
    text(&mut ks, b"k", options);
    let mut store = ks.db_mut(0);
    let (key, gone) = (SECRET.hashed(b"k"), SECRET.hashed(b"gone"));
    let image = |image: Option<crate::LogFullImage<'_>>| match image {
        Some(crate::LogFullImage::String(image)) => {
            Some((image.value.to_vec(), image.expire_at_ms))
        }
        Some(crate::LogFullImage::JsonDoc(_)) => panic!("a string was set"),
        None => None,
    };
    HASHES.set(0);
    let by_pair = image(store.log_full_image_hashed(key, T0));
    assert_eq!(image(store.log_full_image_hashed(gone, T0)), None);
    assert_eq!(image(store.log_full_image_hashed(key, LATER)), None, "past its deadline");
    assert_eq!(HASHES.get(), 0);
    assert_eq!(by_pair, Some((b"text".to_vec(), Some(2_000))));
    assert_eq!(image(store.log_full_image(b"k", T0)), by_pair);
    assert_eq!(HASHES.get(), 1);
}
