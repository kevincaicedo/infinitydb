//! The engine's property of an index's states (ADR-0227 table 2, D16; D21
//! rules 1, 8, 9): a generated schedule of writes, two keys' writes in one
//! bracket, renames, declarations, drops, rebuilds, lost brackets, stop
//! marks, restarts, flushes and ticks over two stores, judged after every
//! move; one kind of write arms `idx_admit_build_refuse` for its command.
//!
//! The judge reads the states as the engine shows them (`idx_phase`) and
//! keeps its own records: each store's documents and so each tree's entries,
//! by its own arithmetic; which index is *kept* and which *closed*; what
//! parked each and at which generation each stands. It holds:
//!
//! - `queued_empty`: a queued index holds nothing.
//! - `one_walk`: at most one index of a store is building.
//! - `served_exact`: a converged index holds exactly its documents' entries;
//!   the members of an alias family are documents each, and the entries they
//!   share are one: their key's hash is one.
//! - `turn`: a walk begins only where its store builds nothing, and at the
//!   least (not closed, not kept, id) of the store's queued indexes.
//! - `cause`: a parked index carries what parked it, kept until it leaves; a
//!   mark replaces a loss's alone, and its own measure parks it only for a
//!   document its store holds that it cannot.
//! - `mark_stops`: a mark empties its copy's tree, and no walk fills it.
//! - `generation`: only a `REBUILD` moves an index's generation.
//! - `loss_vetoes`: a lost bracket leaves each index it measured vetoed or
//!   parked.
//! - `progress`: ticked to rest, no index is queued or building.
//! - `no_defect`: at rest, no call was on a state its edge does not leave.
//! - `removal_holds`: at rest, no holder's removal meter was spent: what a
//!   store holds fits its holders (I-M), so a removal is never refused and
//!   degrades nothing (ADR-0227 D15).
//! - `sum_bounded`: every document a store holds fits under its converged
//!   indexes together, on one meter at B and under the caps (ADR-0227 D15).
//! - `kept_keeps`: step 4 counts the kept that neither hold nor build, so a
//!   write the holders and the kept cannot hold together is refused; a walk
//!   strikes a kept one it cannot hold, and the bit goes only where that
//!   walk ends (ADR-0227 D18).
//! - `two_sums`: two keys in one bracket: step 1 sums both old states, the
//!   builder's on top; step 4 measures each new state on its own meter, on
//!   the held rows staged before it and the later keys' old ones, the
//!   build's rows apart on top, so a refusal or a note falls where the sums
//!   pass a cap (ADR-0227 D5, D15, D17).
//! - `move_counted`: a `RENAME` is refused only at its step 1; past T it
//!   counts the moved document for a never-kept build left in its bracket,
//!   the holders, the kept that wait, then the build, at B. The build parks
//!   where it holds the document beside no largest set of the waiting kept
//!   that the holders hold it with, and walks on where it holds it beside
//!   every one: which a count leaves out is the engine's order's (ADR-0227
//!   D15's move).
//! - `move_carries`: a builder a `RENAME` leaves walking holds the moved
//!   entry at the target at once, a kept one's with the holders' rows
//!   (ADR-0227 D15, D18).
//! - `shortage_noted`: where the armed point fires, the write stands and
//!   the building index parks for its shortage (ADR-0227 D10, D17).
//! - `write_stands`: `EXPIRE` and `PERSIST` are refused only by the rebuild
//!   window and move no index; a path write's step 1, and below T its step
//!   4, measure no pruned index, and the window refuses it only for a closed
//!   index it touches; a patch in place is measured on the ceiling (ADR-0227
//!   D6, D13, D15).
//! - `deaths`: an expiry, an eviction, a gate's eviction inside a bracket
//!   (of a two-key command's first key too: its old rows forgotten, step 4
//!   measures what is stored) and the body's reap of an expired document
//!   each remove the dying entries, parking a builder that alone cannot hold
//!   the state and no holder; a void prune's hook is the pruned indexes',
//!   each on its caps. A family member's eviction whose walk meets more
//!   members than a view holds is `Over`: every holder vetoed and the builder
//!   parked, by no measure of their own, *kept* as it was (ADR-0227 D9,
//!   ADR-0227 D9, D12, D18).
//! - `run_bounded`: at a budget of one charge, a run makes one death at
//!   least and no second that charges (ADR-0227 D15).
//!
//! It runs at the lowered limits: B 1,024, the entry cap 1,024, the
//! key-bytes cap 8,192, so T is 512, and the match cap 1,024; a document is
//! two arrays of `0`s and `null`s and one of strings of 9 to 64 bytes, of 40
//! to 1,200 tape bytes, so one index or three straddle T, B and the caps, and
//! an `i64` index and a string one measured together can pass the key-bytes
//! cap alone, which 8-byte keys never do before the entry cap. The judge
//! charges each state by its own arithmetic (`cost`, pinned to the evaluator
//! by `the_judge_charges_as_the_evaluator`) and sums every index a half
//! measures: a write is refused exactly where the converged indexes cannot
//! hold the key's new state together, or the converged and the building one
//! its old state, or a closed index stands in the store. A new state the
//! converged hold and the building one cannot on what they left is admitted,
//! and parks the building one by its own measure (ADR-0227 D17).
#![cfg(feature = "doc")]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use inf_doc::apply::ApplyOp;
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, compile, eval};
use inf_doc::{CanonicalDoc, JsonParser, Number, ScalarPatch};
use inf_foundation::CellId;
use inf_foundation::fault::{self, FaultSpec};
use inf_foundation::time::Nanos;
use inf_store::fault::IDX_ADMIT_BUILD_REFUSE;
use inf_store::limits::{DEATH_RUN_CHARGES_MAX, IDX_ALIAS_GROUP_MAX};
use inf_store::{
    AttachState, BackfillBudget, COLLISION_KEY_PREFIX, CellStore, EvictBudget, EvictionPolicy,
    ExpireCond, ExpiryBudget, IndexId, IndexKeyBuf, IndexKeyType, IndexScalar, IndexSpec,
    IndexState, InternalDeadline, KeyHasher, Keyspace, MaintLimits, NsId, OrderedCursor, ParkedBy,
    PathMutation, PkRef, PressureConfig, SetOptions, StopCause, StoreConfig, TrimAllowance,
    WriteClass, index_key_encode,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestCaseResult, TestRng, TestRunner};

const NOW: Nanos = Nanos(1_000_000_000);
/// What `EXPIRE` gives a key: dead at the next move that moves the clock.
const SOON_NS: u64 = 1_000_000;
/// How far a move that lets time pass moves the clock: past every deadline.
const LATER_NS: u64 = 1_000_000_000;
/// Two stores, databases 0 and 1: the turn is a store's, the pick the cell's.
const STORES: usize = 2;
const KEYS: u8 = 64;
/// Each store's alias family, keys `KEYS` on: every member's key hashes as
/// the others' (`COLLISION_KEY_PREFIX`), so one member's death with the rest
/// held walks more members than a view holds, `Over` (ADR-0227 D9). Only
/// `AliasOver` writes a member, and gives one a deadline.
const ALIAS_MEMBERS: u8 = 10;
const _: () = assert!(ALIAS_MEMBERS as usize == IDX_ALIAS_GROUP_MAX + 2);
/// A member's document: one entry under each index, far under every cap.
const ALIAS_DOC: Value = Value::Doc {
    a: Arr { zeros: 1, nulls: 0 },
    b: Arr { zeros: 1, nulls: 0 },
    s: Strs { count: 1, len: STR_LEN_MIN },
};
/// B, the entry cap and the key-bytes cap, lowered so a document of at most
/// 1,200 tape bytes reaches each (ADR-0227 D15).
const LIMITS: MaintLimits = MaintLimits {
    insert_entries_max: 1_024,
    entries_max: 1_024,
    key_bytes_max: 8_192,
    ..MaintLimits::SHIPPED
};
/// T at `LIMITS`: an evaluation of b tape bytes charges at most 2b, yields
/// at most b entries of at most 8b key bytes, so n indexes over b bytes with
/// n × b at most min(B / 2, the entry cap, the key-bytes cap / 8) stop none.
const T: u64 = 512;
/// The match cap: a document of more elements than this in an array, an
/// index on that array cannot hold.
const MATCHES_MAX: u64 = 1_024;
/// An encoded `i64` key's bytes.
const I64_KEY_BYTES: u64 = 8;
/// A document's tape bytes past its arrays' elements: the 8-byte header,
/// the object's and the three arrays' 4-byte heads, three one-byte keys of 2.
const DOC_TAPE_BYTES_FIXED: u64 = 30;
/// The elements of a document: 40 to 1,200 tape bytes.
const ELEMENTS_MIN: u16 = 10;
const ELEMENTS_MAX: u16 = 1_170;
/// A string element's length: an encoded key of 10 to 65 bytes, past the
/// 8 bytes of an `i64` one.
const STR_LEN_MIN: u8 = 9;
const STR_LEN_MAX: u8 = 64;
/// The charges a document shaped to pass the key-bytes cap alone leaves for
/// its `0`s and strings under an index on `a` and one on `s`: B less the two
/// key searches, of 1 and 3.
const KEY_SUM_CHARGES: u16 = 1_020;
const LIVE_MAX: usize = 3;
const MOVES_MAX: usize = 200;
/// The CI count: every index state judged over 18,000 schedules, about 45 s
/// of CPU in a test build.
const CASES: u32 = 18_000;
/// The threads that share them. Each draws every case from the one seed and
/// judges its own, so the cases are one thread's and the counts are in sum.
const SHARES: u32 = 3;
/// One group a tick: a tick slices once, so at most one walk begins in it.
const SLICE: BackfillBudget = BackfillBudget { max_docs: 1, max_steps: 1 };
const REST_TICKS: usize = 64;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Path {
    A,
    B,
    S,
}

impl Path {
    fn source(self) -> &'static str {
        match self {
            Path::A => "$.a[*]",
            Path::B => "$.b[*]",
            Path::S => "$.s[*]",
        }
    }

    fn key_type(self) -> IndexKeyType {
        match self {
            Path::A | Path::B => IndexKeyType::I64,
            Path::S => IndexKeyType::Utf8,
        }
    }
}

/// An array of `zeros` `0`s then `nulls` `null`s: a `0` is an entry of an
/// `i64` index, a `null` a match it skips, so the two set a state's charges
/// and its entries apart.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Arr {
    zeros: u16,
    nulls: u16,
}

impl Arr {
    fn len(self) -> u64 {
        u64::from(self.zeros) + u64::from(self.nulls)
    }

    fn json(self) -> String {
        let zeros = std::iter::repeat_n("0", usize::from(self.zeros));
        let nulls = std::iter::repeat_n("null", usize::from(self.nulls));
        format!("[{}]", zeros.chain(nulls).collect::<Vec<_>>().join(","))
    }
}

/// `count` strings of `len` `x`s: each an entry of a string index of
/// `len + 1` key bytes (the bytes and a terminator).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Strs {
    count: u8,
    len: u8,
}

impl Strs {
    const NONE: Strs = Strs { count: 0, len: STR_LEN_MIN };

    fn text(self) -> String {
        "x".repeat(usize::from(self.len))
    }

    fn json(self) -> String {
        let one = format!(r#""{}""#, self.text());
        format!("[{}]", vec![one; usize::from(self.count)].join(","))
    }

    /// A string's tape bytes: a 1-byte header to 31 bytes, 2 to 255, then
    /// its bytes.
    fn tape_bytes(self) -> u64 {
        let header = if self.len <= 31 { 1 } else { 2 };
        u64::from(self.count) * (header + u64::from(self.len))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Doc { a: Arr, b: Arr, s: Strs },
    Str,
}

/// What one index's evaluation of a state takes, by the evaluator's charge
/// rule (ADR-0217 D6): the root's key search passes one entry a key up to
/// its own, then one charge an element; each `0` one entry of 8 key bytes;
/// a string's key one charge more a 64-byte block of its text.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct Cost {
    charges: u64,
    matches: u64,
    entries: u64,
    key_bytes: u64,
}

impl Cost {
    /// Two sums of rows: their charges, entries and key bytes.
    fn plus(self, other: Cost) -> Cost {
        Cost {
            charges: self.charges + other.charges,
            matches: 0,
            entries: self.entries + other.entries,
            key_bytes: self.key_bytes + other.key_bytes,
        }
    }

    /// Whether the entries and key bytes are within the bracket's caps.
    fn under_caps(self) -> bool {
        self.entries <= LIMITS.entries_max as u64 && self.key_bytes <= LIMITS.key_bytes_max as u64
    }
}

/// The half a state is measured in: the removal half's meter is the
/// ceiling, which no document here reaches, so only its caps stop.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Half {
    Removal,
    Insert,
}

impl Value {
    fn cost(&self, path: Path) -> Cost {
        let (searched, arr) = match (self, path) {
            (Value::Str, _) => return Cost::default(),
            (Value::Doc { a, .. }, Path::A) => (1, *a),
            (Value::Doc { b, .. }, Path::B) => (2, *b),
            (Value::Doc { s, .. }, Path::S) => {
                let count = u64::from(s.count);
                let key_bytes = count * (u64::from(s.len) + 1);
                let charges = 3 + count + self.text_charges(path);
                return Cost { charges, matches: count, entries: count, key_bytes };
            }
        };
        let entries = u64::from(arr.zeros);
        Cost {
            charges: searched + arr.len(),
            matches: arr.len(),
            entries,
            key_bytes: entries * I64_KEY_BYTES,
        }
    }

    /// What encoding `path`'s strings into keys charges past `eval`: one
    /// charge a 64-byte block of a string's text (ADR-0217 D8).
    fn text_charges(&self, path: Path) -> u64 {
        match (self, path) {
            (Value::Doc { s, .. }, Path::S) => u64::from(s.count) * u64::from(s.len).div_ceil(64),
            (Value::Doc { .. } | Value::Str, _) => 0,
        }
    }

    /// What `paths`, measured in order on the half's one meter, take of the
    /// state together; `None` where one passes the match cap.
    fn summed(&self, paths: impl IntoIterator<Item = Path>) -> Option<Cost> {
        let mut sum = Cost::default();
        for path in paths {
            let cost = self.cost(path);
            if cost.matches > MATCHES_MAX {
                return None;
            }
            sum.charges += cost.charges;
            sum.entries += cost.entries;
            sum.key_bytes += cost.key_bytes;
        }
        Some(sum)
    }

    /// Whether the sum is within B in the insert half and the entry cap.
    fn under_meter_and_entries(half: Half, sum: Cost) -> bool {
        let meter = half == Half::Removal || sum.charges <= LIMITS.insert_entries_max;
        meter && sum.entries <= LIMITS.entries_max as u64
    }

    /// Whether `paths` hold the state together: no match cap passed, the
    /// summed charges at most B in the insert half, the summed entries and
    /// key bytes at most the caps.
    fn fits(&self, half: Half, paths: impl IntoIterator<Item = Path>) -> bool {
        self.summed(paths).is_some_and(|sum| {
            Value::under_meter_and_entries(half, sum)
                && sum.key_bytes <= LIMITS.key_bytes_max as u64
        })
    }

    /// Whether the key-bytes cap alone stops `paths` on the state: whatever
    /// their order, the stop is `KeySum`.
    fn key_sum_alone(&self, half: Half, paths: impl IntoIterator<Item = Path>) -> bool {
        self.summed(paths).is_some_and(|sum| {
            Value::under_meter_and_entries(half, sum) && sum.key_bytes > LIMITS.key_bytes_max as u64
        })
    }

    fn tape_bytes(&self) -> u64 {
        match self {
            Value::Doc { a, b, s } => DOC_TAPE_BYTES_FIXED + a.len() + b.len() + s.tape_bytes(),
            Value::Str => 0,
        }
    }

    /// The encoded key every entry under `path` has: `None` where `path`
    /// alone cannot hold the state in `half`, `Some(None)` where it yields
    /// no entry.
    fn entry_key(&self, path: Path, half: Half) -> Option<Option<Vec<u8>>> {
        if !self.fits(half, [path]) {
            return None;
        }
        if self.cost(path).entries == 0 {
            return Some(None);
        }
        let mut buf = IndexKeyBuf::new();
        let encoded = match self {
            Value::Doc { s, .. } if path == Path::S => {
                index_key_encode(IndexKeyType::Utf8, IndexScalar::Utf8(&s.text()), &mut buf)
            }
            Value::Doc { .. } | Value::Str => {
                index_key_encode(IndexKeyType::I64, IndexScalar::I64(0), &mut buf)
            }
        };
        encoded.expect("a key the type takes");
        Some(Some(buf.as_bytes().to_vec()))
    }
}

/// A move of the schedule: `Short` is `JSON.SET` with `idx_admit_build_refuse`
/// armed for its command; `Two`, `JSON.SET` of two keys in one bracket, in
/// order, as `MULTI` runs it. `Expire` is `EXPIRE k` (dead at the next move
/// that lets time pass) or `PERSIST k`; `Prune`, `JSON.SET k $.<field>` over a
/// stored document, every index on another field pruned; `Patch`,
/// `JSON.NUMINCRBY k $.a[0] 0` on the in-place lane, as the plane runs it;
/// `Died`, `JSON.SET k $` over the key's own expired document, and `Void`
/// the pruned one, void; `Gate`, `JSON.SET k $` whose OOM gate evicts every
/// volatile key in its bracket, `k` too, so it answers `-OOM`; `Evict`, a
/// MAINTAIN tick's expiry or eviction of every volatile key; `Run`, a run of
/// deaths at a lowered budget, an eviction pass (one loop) or an expiry tick
/// (a loop a store). `GateTwo` is `Two` whose OOM gate, between step 1 and
/// the first write, evicts every volatile key, the first key among them where
/// the store has one, and then lets the writes run; `AliasOver`, the store's
/// alias family written whole and its last member evicted.
#[derive(Clone, Debug)]
enum Move {
    Set { store: usize, key: u8, a: Arr, b: Arr, s: Strs },
    Short { store: usize, key: u8, a: Arr, b: Arr, s: Strs },
    Two { store: usize, keys: [u8; 2], docs: [(Arr, Arr, Strs); 2] },
    Rename { store: usize, source: u8, target: u8 },
    Del { store: usize, key: u8 },
    Str { store: usize, key: u8 },
    Create { store: usize, path: Path },
    Drop { pick: usize },
    Rebuild { pick: usize },
    Lose { store: usize, key: u8 },
    Mark { pick: usize, cell: u16, stale: bool },
    Restart { pick: usize },
    Tick,
    Flush,
    Expire { store: usize, key: u8, persist: bool },
    Prune { store: usize, key: u8, field: Path, a: Arr, b: Arr, s: Strs },
    Patch { store: usize, key: u8 },
    Died { store: usize, key: u8, a: Arr, b: Arr, s: Strs },
    Void { store: usize, key: u8, field: Path, a: Arr, b: Arr, s: Strs },
    Gate { store: usize, key: u8, volatile: bool },
    Evict { expiry: bool },
    Run { per_store: bool },
    GateTwo { store: usize, pick: u8, gap: u8, docs: [(Arr, Arr, Strs); 2] },
    AliasOver { store: usize },
}

/// A document of 40 to 1,200 tape bytes, most of them small: its strings,
/// its elements less the strings' bytes, the share of them in `a`, and the
/// share of each array's that are `0`s. One in eleven is shaped to pass the
/// key-bytes cap alone under an index on `a` and one on `s`.
fn arb_doc() -> impl Strategy<Value = (Arr, Arr, Strs)> {
    let elements = prop_oneof![
        7 => ELEMENTS_MIN..=64,
        2 => 128u16..=600,
        1 => 600u16..=ELEMENTS_MAX,
    ];
    let strs = prop_oneof![
        3 => Just(Strs::NONE),
        1 => (1u8..=3, STR_LEN_MIN..=STR_LEN_MAX).prop_map(|(count, len)| Strs { count, len }),
    ];
    let share = || 0u32..=100;
    let spread = (elements, strs, share(), share(), share()).prop_map(
        |(elements, s, in_a, a_zeros, b_zeros)| {
            let room = ELEMENTS_MAX - u16::try_from(s.tape_bytes()).expect("at most 198 B");
            let elements = elements.min(room);
            let split = |n: u16, percent: u32| {
                let part = u16::try_from(u32::from(n) * percent / 100).expect("at most n");
                (part, n - part)
            };
            let (a, b) = split(elements, in_a);
            let ((a_zeros, a_nulls), (b_zeros, b_nulls)) = (split(a, a_zeros), split(b, b_zeros));
            let (a, b) =
                (Arr { zeros: a_zeros, nulls: a_nulls }, Arr { zeros: b_zeros, nulls: b_nulls });
            (a, b, s)
        },
    );
    // As many `0`s as B leaves past the strings, less a few: 8 key bytes a
    // `0` and more a string, so the two indexes pass the key-bytes cap
    // within B and the entry cap where the strings are long enough.
    let key_sum = (1u8..=2, STR_LEN_MIN..=STR_LEN_MAX, 0u16..=8).prop_map(|(count, len, less)| {
        let s = Strs { count, len };
        let strings = u16::from(count) * (1 + u16::from(len).div_ceil(64));
        let a = Arr { zeros: KEY_SUM_CHARGES - strings - less, nulls: 0 };
        (a, Arr { zeros: 0, nulls: 0 }, s)
    });
    prop_oneof![10 => spread, 1 => key_sum]
}

fn arb_move() -> impl Strategy<Value = Move> {
    let store = 0..STORES;
    let key = 0..KEYS;
    prop_oneof![
        8 => (store.clone(), key.clone(), arb_doc())
            .prop_map(|(store, key, (a, b, s))| Move::Set { store, key, a, b, s }),
        2 => (store.clone(), key.clone(), arb_doc())
            .prop_map(|(store, key, (a, b, s))| Move::Short { store, key, a, b, s }),
        // The second key is another: `gap` is below `KEYS`.
        3 => (store.clone(), key.clone(), 1..KEYS, arb_doc(), arb_doc()).prop_map(
            |(store, first, gap, one, two)| {
                Move::Two { store, keys: [first, (first + gap) % KEYS], docs: [one, two] }
            }
        ),
        2 => (store.clone(), key.clone(), 1..KEYS).prop_map(|(store, source, gap)| {
            Move::Rename { store, source, target: (source + gap) % KEYS }
        }),
        2 => (store.clone(), key.clone()).prop_map(|(store, key)| Move::Del { store, key }),
        1 => (store.clone(), key.clone()).prop_map(|(store, key)| Move::Str { store, key }),
        3 => (store.clone(), prop_oneof![Just(Path::A), Just(Path::B), Just(Path::S)])
            .prop_map(|(store, path)| Move::Create { store, path }),
        1 => any::<usize>().prop_map(|pick| Move::Drop { pick }),
        3 => any::<usize>().prop_map(|pick| Move::Rebuild { pick }),
        2 => (store.clone(), key.clone()).prop_map(|(store, key)| Move::Lose { store, key }),
        2 => (any::<usize>(), 1u16..4, prop::bool::weighted(0.2))
            .prop_map(|(pick, cell, stale)| Move::Mark { pick, cell, stale }),
        2 => any::<usize>().prop_map(|pick| Move::Restart { pick }),
        14 => Just(Move::Tick),
        1 => Just(Move::Flush),
        2 => (store.clone(), key.clone(), any::<bool>())
            .prop_map(|(store, key, persist)| Move::Expire { store, key, persist }),
        3 => (store.clone(), key.clone(), arb_field(), arb_doc()).prop_map(
            |(store, key, field, (a, b, s))| Move::Prune { store, key, field, a, b, s }
        ),
        2 => (store.clone(), key.clone()).prop_map(|(store, key)| Move::Patch { store, key }),
        1 => (store.clone(), key.clone(), arb_doc())
            .prop_map(|(store, key, (a, b, s))| Move::Died { store, key, a, b, s }),
        1 => (store.clone(), key.clone(), arb_field(), arb_doc()).prop_map(
            |(store, key, field, (a, b, s))| Move::Void { store, key, field, a, b, s }
        ),
        1 => (store.clone(), key.clone(), any::<bool>())
            .prop_map(|(store, key, volatile)| Move::Gate { store, key, volatile }),
        1 => any::<bool>().prop_map(|expiry| Move::Evict { expiry }),
        1 => any::<bool>().prop_map(|per_store| Move::Run { per_store }),
        1 => (store.clone(), key.clone(), 1..KEYS, arb_doc(), arb_doc()).prop_map(
            |(store, pick, gap, one, two)| Move::GateTwo { store, pick, gap, docs: [one, two] }
        ),
        1 => store.prop_map(|store| Move::AliasOver { store }),
    ]
}

fn arb_field() -> impl Strategy<Value = Path> {
    prop_oneof![Just(Path::A), Just(Path::B), Just(Path::S)]
}

/// The judge's record of one live index.
#[derive(Clone, Debug)]
struct Index {
    id: u32,
    store: usize,
    path: Path,
    generation: u64,
    /// Converged here since its last mark or own stop (ADR-0227 D18).
    kept: bool,
    /// A lost bracket measured it, and no walk begun since has ended.
    closed: bool,
    /// What the judge saw stop it, while it stays stopped.
    stopped: Option<Stopped>,
    /// A loss parked its walk while its replica was not `Ready`: the next
    /// tick requeues it (ADR-0216 D5), unless a mark or a requeue came first.
    restart_owed: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Stopped {
    Parked(ParkedBy),
    Vetoed,
}

/// Declares the counters with their sum, so none is left out of it.
macro_rules! counters {
    ($(#[$outer:meta])* struct $name:ident { $($(#[$inner:meta])* $field:ident: u64,)* }) => {
        $(#[$outer])*
        struct $name { $($(#[$inner])* $field: u64,)* }

        impl $name {
            fn add(&mut self, other: &$name) {
                $(self.$field += other.$field;)*
            }
        }
    };
}

counters! {
    /// Cases in which each edge the properties read was reached.
    #[derive(Default, Debug)]
    struct Engaged {
        turn_contested: u64,
        turn_not_by_id: u64,
        queued_unmeasured: u64,
        mark_walking: u64,
        mark_over_loss: u64,
        mark_keeps_cause: u64,
        loss_walking: u64,
        restart: u64,
        restart_converged: u64,
        tick_restart: u64,
        rebuild_walking: u64,
        own_measure: u64,
        /// Writes that parked the building index at their admit.
        noted_parks: u64,
        served_entries: u64,
        /// Ticks whose walk counted a converged index: a count owed past T.
        count_owed: u64,
        /// Writes whose insert half measured n indexes over b bytes, n × b > T.
        past_t: u64,
        /// Refusals and parks that the key-bytes cap alone owes: `KeySum`.
        key_sum: u64,
        /// Refusals and parks that every index alone holds: the sum stopped.
        summed_stop: u64,
        /// Writes refused for a kept index that neither holds nor builds.
        kept_refuses: u64,
        /// Kept bits a walk's end took from an index it struck. No floor: only a
        /// move leaves a stored document no walk measured with a kept index
        /// (ADR-0227 D15: a move measures nothing), and a strike then needs three
        /// indexes of one store, one converged over the moved document, a kept
        /// one waiting unqueued and a third walking over it: a chain the CI count
        /// does not reach.
        struck: u64,
        /// Armed writes whose point fired: the build parked for its shortage.
        short_parks: u64,
        /// Two keys' writes that both applied.
        two_keys: u64,
        /// Two keys' writes whose refusal or note fell on the two keys' sums,
        /// where each key alone fits.
        shares_summed: u64,
        /// `RENAME`s of a document with a builder left in their bracket.
        move_under_build: u64,
        /// `RENAME`s that left a kept builder walking with the moved entry.
        move_kept_rows: u64,
        /// `RENAME`s past T counted for a never-kept build, those whose count
        /// noted it, and those that left a waiting kept index out. No floor on
        /// the last: B is fixed here, so the residues that reach it are the
        /// meter rows'.
        move_counted: u64,
        move_noted: u64,
        move_skipped: u64,
        /// `EXPIRE`s and `PERSIST`s applied, each beside a live index.
        expires: u64,
        persists: u64,
        /// Path writes applied with a live index pruned, and those past T.
        pruned: u64,
        pruned_counted: u64,
        /// Patches applied in place beside a live index.
        patched: u64,
        /// Writes over the key's own expired document, and void prunes.
        died_sets: u64,
        voids: u64,
        /// Deaths at a bracket's gate, outside one, and the builders they parked.
        gate_deaths: u64,
        gate_own_key: u64,
        /// Gates over a held key that survives them: the commit re-reads it.
        gate_own_survives: u64,
        deaths: u64,
        /// No floor: a hook parks a builder only for a dying document the builder
        /// alone cannot hold, which a write would have refused or noted, so only
        /// one stored before its walk began and not yet walked; and it must die
        /// in that window. The meter rows reach it (`index_maint_meter.rs`).
        hook_parks: u64,
        /// Runs at a lowered budget that left a victim for the next.
        runs_cut: u64,
        /// Two-key commands whose gate killed their first key, a write standing.
        gate_first_key: u64,
        /// Family members' `Over`s that stopped a holder or the builder.
        alias_overs: u64,
    }
}

/// What a `RENAME`'s count owes a never-kept build (ADR-0227 D15's move).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MoveJudged {
    /// n × b ≤ T: no count.
    Uncounted,
    /// A holder's stop ended the count.
    Stands,
    /// Counted: whether its note is required, forbidden, and whether a
    /// waiting kept index was left out.
    Counted { required: bool, forbidden: bool, skipped: bool },
}

/// Step 1 of a bracket over two keys.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Begin {
    Refused,
    /// The bracket opened; the builder noted where it cannot hold the old
    /// states on what the holders left.
    Open {
        noted: bool,
    },
}

/// Step 4 over two keys: how many applied before a refusal, whether the
/// build was noted, and whether a stop fell on the sums alone.
#[derive(Copy, Clone, Debug, Default)]
struct Admitted {
    applied: usize,
    noted: bool,
    summed: bool,
}

/// The lane a single key's write takes: its whole state at the root, a path
/// write that prunes every index on another field, or the in-place patch of
/// `$.a[0]`, whose new state is measured on the ceiling (ADR-0227 D15).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Lane {
    Root,
    Pruned(Path),
    InPlace,
}

impl Lane {
    /// The path an in-place patch writes.
    const PATCHED: &'static str = "$.a[0]";

    /// Whether the write's path prunes an index on `path` (ADR-0227 D6): its
    /// state is measured at neither step 1 nor, below T, step 4.
    fn prunes(self, path: Path) -> bool {
        match self {
            Lane::Root => false,
            Lane::Pruned(field) => field != path,
            Lane::InPlace => path != Path::A,
        }
    }

    /// The half a new state is measured in: the in-place lane's meter is the
    /// ceiling (ADR-0227 D15), its caps the bracket's.
    fn new_half(self) -> Half {
        if self == Lane::InPlace { Half::Removal } else { Half::Insert }
    }

    fn mutation(self) -> Option<PathMutation> {
        let path = match self {
            Lane::Root => return None,
            Lane::Pruned(Path::A) => "$.a",
            Lane::Pruned(Path::B) => "$.b",
            Lane::Pruned(Path::S) => "$.s",
            Lane::InPlace => Lane::PATCHED,
        };
        let program = compile(path.as_bytes()).expect("a path");
        Some(PathMutation { program, class: WriteClass::Keeps })
    }
}

struct Judge {
    /// The clock every move reads; a move that lets time pass moves it past
    /// every deadline, and reaps every key it kills before it ends.
    now: Nanos,
    /// The lane of the write being judged.
    lane: Lane,
    /// Each store's keys with a deadline.
    volatile: [BTreeSet<u8>; STORES],
    docs: [BTreeMap<u8, Value>; STORES],
    indexes: Vec<Index>,
    next_id: u32,
    next_generation: u64,
}

type Phases = BTreeMap<u32, Option<AttachState>>;

fn ns(store: usize) -> NsId {
    NsId(u32::try_from(store).expect("two stores"))
}

fn key_bytes(key: u8) -> Vec<u8> {
    if key < KEYS {
        return format!("k{key}").into_bytes();
    }
    // A family member: the hashtag and a 16-byte tag hash alike, so the key
    // hashes as every member's; its last 16 bytes make it a key of its own.
    let mut out = COLLISION_KEY_PREFIX.to_vec();
    out.extend_from_slice(&[b'f'; 16]);
    out.extend_from_slice(&[key; 16]);
    out
}

fn json(a: Arr, b: Arr, s: Strs) -> String {
    format!(r#"{{"a":{},"b":{},"s":{}}}"#, a.json(), b.json(), s.json())
}

fn is_holder(phase: Option<AttachState>) -> bool {
    phase == Some(AttachState::Converged)
}

fn is_building(phase: Option<AttachState>) -> bool {
    matches!(phase, Some(AttachState::Building(_)))
}

fn entries(ks: &Keyspace, store: usize, id: u32) -> BTreeSet<(Vec<u8>, u64)> {
    let mut out = BTreeSet::new();
    let Some(tree) = ks.idx_tree(ns(store), IndexId(id)) else { return out };
    let mut cursor = OrderedCursor::from_start();
    while let Some((key, entry)) = tree.cursor_next(&mut cursor) {
        out.insert((key.to_vec(), entry.to_raw()));
    }
    out
}

/// The entries index `id` of `store` holds for `key`.
fn held_at(ks: &Keyspace, store: usize, id: u32, key: u8) -> BTreeSet<(Vec<u8>, u64)> {
    let pk = PkRef::from_key_hash(KeyHasher::default().hash(&key_bytes(key))).to_raw();
    entries(ks, store, id).into_iter().filter(|(_, at)| *at == pk).collect()
}

/// One command over `keys` in its bracket, as the plane runs it: `None`
/// where the bracket's begin refused it.
fn in_bracket<R>(
    ks: &mut Keyspace,
    (store, mutation): (usize, Option<&PathMutation>),
    keys: &[&[u8]],
    body: impl FnOnce(&mut inf_store::StoreMut<'_>) -> R,
) -> Option<R> {
    ks.idx_bracket_enter(ns(store)).expect("the guard is free");
    let Ok(bracket) = ks.idx_bracket_begin(ns(store), keys, mutation) else {
        ks.idx_bracket_exit(ns(store));
        return None;
    };
    let answer = body(&mut ks.db_mut(store));
    ks.idx_bracket_commit(ns(store), bracket);
    ks.idx_bracket_exit(ns(store));
    Some(answer)
}

/// The `JSON.SET`, `DEL` or `SET` of `key`: `false` where it was refused.
fn applied(
    target: &mut inf_store::StoreMut<'_>,
    key: &[u8],
    value: Option<&Value>,
    now: Nanos,
) -> bool {
    match value {
        Some(Value::Doc { a, b, s }) => {
            let idoc = JsonParser::new().parse(json(*a, *b, *s).as_bytes()).expect("a document");
            let doc = CanonicalDoc::validate(&idoc).expect("canonical");
            target.json_set(key, &doc, Default::default(), now).is_ok()
        }
        Some(Value::Str) => target.set(key, b"plain", SetOptions::default(), now).is_ok(),
        None => {
            target.del(key, now);
            true
        }
    }
}

/// A path write's image of a stored document, as the plane commits it:
/// `false` where it was refused, or the key held none.
fn replaced(target: &mut inf_store::StoreMut<'_>, key: &[u8], value: &Value, now: Nanos) -> bool {
    let Value::Doc { a, b, s } = value else { panic!("a path write of a string") };
    let idoc = JsonParser::new().parse(json(*a, *b, *s).as_bytes()).expect("a document");
    let doc = CanonicalDoc::validate(&idoc).expect("canonical");
    matches!(target.json_replace(key, &doc, now), Ok(true))
}

/// The write of `key` on `lane`. The patch is the plane's: in place, or,
/// its probe declined, the general lane's image in the same bracket.
fn lane_applied(
    target: &mut inf_store::StoreMut<'_>,
    key: &[u8],
    value: Option<&Value>,
    (lane, now): (Lane, Nanos),
) -> bool {
    match (lane, value) {
        (Lane::Root, _) => applied(target, key, value, now),
        (Lane::Pruned(_), Some(value)) => replaced(target, key, value, now),
        (Lane::InPlace, Some(value)) => {
            let program = compile(Lane::PATCHED.as_bytes()).expect("a path");
            let incr = ApplyOp::NumIncrBy(Number::I64(0));
            match target.json_patch_scalar(key, &program, &incr, now) {
                Ok(Some(ScalarPatch::Number(_))) => true,
                Ok(Some(ScalarPatch::Unsupported(_))) => replaced(target, key, value, now),
                Err(_) => false,
                other => panic!("a stored `0` probed: {other:?}"),
            }
        }
        (Lane::Pruned(_) | Lane::InPlace, None) => panic!("a path write's deletion"),
    }
}

impl Judge {
    fn new() -> Judge {
        Judge {
            now: NOW,
            lane: Lane::Root,
            volatile: Default::default(),
            docs: Default::default(),
            indexes: Vec::new(),
            next_id: 1,
            next_generation: 1,
        }
    }

    /// `key`'s new state, or its end: its deadline goes with it, but a path
    /// write's.
    fn store_doc(&mut self, store: usize, key: u8, value: Option<Value>) {
        if self.lane == Lane::Root || value.is_none() {
            self.volatile[store].remove(&key);
        }
        match value {
            Some(value) => self.docs[store].insert(key, value),
            None => self.docs[store].remove(&key),
        };
    }

    fn phases(&self, ks: &Keyspace) -> Phases {
        let phase = |ix: &Index| (ix.id, ks.idx_phase(ns(ix.store), IndexId(ix.id)));
        self.indexes.iter().map(phase).collect()
    }

    fn pick(&self, pick: usize) -> Option<usize> {
        (!self.indexes.is_empty()).then(|| pick % self.indexes.len())
    }

    /// What an index on `path` of `store` holds converged; `None` where a
    /// document of the store passes what it alone can hold.
    fn expected(&self, store: usize, path: Path) -> Option<BTreeSet<(Vec<u8>, u64)>> {
        let hasher = KeyHasher::default();
        let mut out = BTreeSet::new();
        for (&key, value) in &self.docs[store] {
            if let Some(entry) = value.entry_key(path, Half::Insert)? {
                let pk = PkRef::from_key_hash(hasher.hash(&key_bytes(key))).to_raw();
                out.insert((entry, pk));
            }
        }
        Some(out)
    }

    /// The paths of `store`'s kept indexes that neither hold nor build: an
    /// insert half counts them (ADR-0227 D18).
    fn kept_paths(&self, phases: &Phases, store: usize) -> Vec<Path> {
        let waits = |phase: Option<AttachState>| {
            matches!(
                phase,
                Some(AttachState::Queued | AttachState::Parked(_) | AttachState::Vetoed(_))
            )
        };
        let of_store = self.indexes.iter().filter(|ix| ix.store == store && ix.kept);
        of_store.filter(|ix| waits(phases[&ix.id])).map(|ix| ix.path).collect()
    }

    /// The paths of `store`'s indexes whose phase `measured` selects.
    fn paths(
        &self,
        phases: &Phases,
        store: usize,
        measured: fn(Option<AttachState>) -> bool,
    ) -> Vec<Path> {
        let of_store = self.indexes.iter().filter(|ix| ix.store == store);
        of_store.filter(|ix| measured(phases[&ix.id])).map(|ix| ix.path).collect()
    }

    /// Whether a write of `new` over `key` in `store` is refused: a closed
    /// index stands in the store, or the converged cannot hold the old state
    /// together (the removal half) or the new one (the insert half). The
    /// building index's stop is noted, never the write's (ADR-0227 D17).
    fn refusal_owed(&self, before: &Phases, store: usize, key: u8, new: Option<&Value>) -> bool {
        let closed = self.closed_met(store);
        let mut held = self.paths(before, store, is_holder);
        let step1 = held.iter().copied().filter(|path| !self.lane.prunes(*path));
        let old_unfit =
            self.docs[store].get(&key).is_some_and(|old| !old.fits(Half::Removal, step1));
        // A kept builder is held at step 4, its stop the write's refusal, unless
        // its own key's old state noted it at step 1 (ADR-0227 D18).
        let builder = self.builder(before, store).filter(|ix| ix.kept);
        if let Some(ix) = builder.filter(|ix| !self.old_unfit_with(before, ix, key)) {
            held.push(ix.path);
        }
        held.extend(self.kept_paths(before, store));
        closed || old_unfit || new.is_some_and(|new| !new.fits(self.lane.new_half(), held))
    }

    /// Whether the kept that neither hold nor build alone owe a write's
    /// refusal: the new state fits the rest of the held share without them.
    fn kept_owed(&self, before: &Phases, store: usize, new: Option<&Value>) -> bool {
        let kept = self.kept_paths(before, store);
        let mut held = self.paths(before, store, is_holder);
        held.extend(self.builder(before, store).filter(|ix| ix.kept).map(|ix| ix.path));
        new.is_some_and(|new| {
            !kept.is_empty()
                && new.fits(Half::Insert, held.iter().copied())
                && !new.fits(Half::Insert, held.into_iter().chain(kept))
        })
    }

    /// Whether the write meets a closed index of `store`: the rebuild window
    /// refuses it at its begin, but where its prune proves the index
    /// untouched (ADR-0227 D13).
    fn closed_met(&self, store: usize) -> bool {
        let met = |ix: &&Index| ix.store == store && ix.closed && !self.lane.prunes(ix.path);
        self.indexes.iter().any(|ix| met(&ix))
    }

    /// The building index of `store`, kept or not.
    fn builder(&self, before: &Phases, store: usize) -> Option<&Index> {
        self.indexes.iter().find(|ix| ix.store == store && is_building(before[&ix.id]))
    }

    /// Whether the key's old state passes the converged ones and `ix` together
    /// at step 1, which measures no pruned index (ADR-0227 D6).
    fn old_unfit_with(&self, before: &Phases, ix: &Index, key: u8) -> bool {
        if self.lane.prunes(ix.path) {
            return false;
        }
        let mut together = self.paths(before, ix.store, is_holder);
        together.retain(|path| !self.lane.prunes(*path));
        together.push(ix.path);
        let old = self.docs[ix.store].get(&key);
        old.is_some_and(|old| !old.fits(Half::Removal, together.iter().copied()))
    }

    /// Whether the key-bytes cap alone owes a write's refusal: of the old
    /// state or of the new under the converged.
    fn key_sum_owed(&self, before: &Phases, store: usize, key: u8, new: Option<&Value>) -> bool {
        let old = self.docs[store].get(&key);
        let holders = self.paths(before, store, is_holder);
        old.is_some_and(|old| old.key_sum_alone(Half::Removal, holders.iter().copied()))
            || new.is_some_and(|new| new.key_sum_alone(Half::Insert, holders))
    }

    /// Whether every index the write measures holds each state alone, so a
    /// stop of it is the sum's.
    fn each_alone(&self, before: &Phases, store: usize, key: u8, new: Option<&Value>) -> bool {
        let old = self.docs[store].get(&key);
        let measured = self.paths(before, store, |phase| is_holder(phase) || is_building(phase));
        measured.into_iter().all(|path| {
            old.is_none_or(|old| old.fits(Half::Removal, [path]))
                && new.is_none_or(|new| new.fits(Half::Insert, [path]))
        })
    }

    /// The building index of `store` that the key's old state or a
    /// document's new one passes on what the converged ones left: noted at
    /// step 1 or at its admit, and parked by the write (ADR-0227 D17).
    fn noted(&self, before: &Phases, store: usize, key: u8, new: Option<&Value>) -> Option<u32> {
        let ix = self.builder(before, store)?;
        let mut together = self.paths(before, store, is_holder);
        together.push(ix.path);
        let old_unfit = self.old_unfit_with(before, ix, key);
        // At step 4 the build measures on what the holders and the kept left.
        together.extend(self.kept_paths(before, store));
        // A kept builder's stop at step 4 refuses: an admitted write never notes it there.
        let new = new.filter(|value| matches!(value, Value::Doc { .. }) && !ix.kept);
        let new_unfit = new.is_some_and(|new| !new.fits(self.lane.new_half(), together));
        (old_unfit || new_unfit).then_some(ix.id)
    }

    /// `paths`' rows of `key`'s stored state; none for no document.
    fn old_rows(&self, store: usize, key: u8, paths: &[Path]) -> Cost {
        let old = self.docs[store].get(&key);
        // Step 1 measured each such state, or the bracket would not be open.
        old.and_then(|old| old.summed(paths.iter().copied())).unwrap_or_default()
    }

    /// Step 1 over two keys (ADR-0227 D15, D17, D18): the converged indexes'
    /// rows of both old states on one sum, a stop refusing; then the
    /// builder's on top, key by key, its stop a note, or for a kept one a
    /// refusal where it is a cap's sum over the two keys.
    fn begin_two(&self, before: &Phases, store: usize, keys: [u8; 2]) -> Begin {
        let holders = self.paths(before, store, is_holder);
        let olds = keys.map(|key| self.docs[store].get(&key));
        let mut sum = Cost::default();
        for old in olds.into_iter().flatten() {
            let Some(rows) = old.summed(holders.iter().copied()) else { return Begin::Refused };
            sum = sum.plus(rows);
        }
        if !sum.under_caps() {
            return Begin::Refused;
        }
        let Some(ix) = self.builder(before, store) else { return Begin::Open { noted: false } };
        for old in olds.into_iter().flatten() {
            let rows = old.cost(ix.path);
            if rows.matches > MATCHES_MAX {
                return Begin::Open { noted: true };
            }
            sum = sum.plus(rows);
            if !sum.under_caps() {
                return if ix.kept { Begin::Refused } else { Begin::Open { noted: true } };
            }
        }
        Begin::Open { noted: false }
    }

    /// Step 4 over two keys' new states, in order (ADR-0227 D5, D15, D17):
    /// each on its own meter at B, the held roles first, the kept counted only
    /// past T; the held sum carries the rows staged before it, the build's
    /// its own on top. The bound adds the later keys' old rows. A held stop
    /// refuses the key, and the keys before it stand; the build's notes it.
    fn admit_two(
        &self,
        before: &Phases,
        store: usize,
        writes: &[(u8, Value); 2],
        noted: bool,
    ) -> Admitted {
        let holders = self.paths(before, store, is_holder);
        let kept = self.kept_paths(before, store);
        let mut build = self.builder(before, store).filter(|_| !noted);
        let mut out = Admitted { applied: 0, noted, summed: false };
        let (mut staged, mut apart) = (Cost::default(), Cost::default());
        let b = LIMITS.insert_entries_max;
        for (at, (key, new)) in writes.iter().enumerate() {
            // `JSON.SET` over a string answers `WRONGTYPE` before its admit.
            if self.docs[store].get(key) == Some(&Value::Str) {
                return out;
            }
            let held_paths: Vec<Path> = holders
                .iter()
                .copied()
                .chain(build.filter(|ix| ix.kept).map(|ix| ix.path))
                .collect();
            let n = (holders.len() + kept.len() + usize::from(build.is_some())) as u64;
            let counted = if n * new.tape_bytes() > T { kept.as_slice() } else { &[] };
            let measured = held_paths.iter().chain(counted).copied();
            let Some(held) = new.summed(measured) else { return out };
            if held.charges > b || !held.under_caps() {
                return out;
            }
            if !staged.plus(held).under_caps() {
                out.summed = true;
                return out;
            }
            let later: Vec<u8> = writes[at + 1..].iter().map(|(key, _)| *key).collect();
            let builder = build.filter(|ix| !ix.kept);
            if let Some(ix) = builder {
                let own = new.cost(ix.path);
                let alone = own.matches <= MATCHES_MAX
                    && held.charges + own.charges <= b
                    && held.plus(own).under_caps();
                // A cap stops a push: a build that pushes no row passes the
                // sums, whatever the held and its own share hold together.
                let summed = staged.plus(held).plus(apart).plus(own);
                if !alone || (own.entries > 0 && !summed.under_caps()) {
                    out.summed |= alone;
                    (out.noted, build, apart) = (true, None, Cost::default());
                }
            }
            // The bound: the held rows staged, with every later key's old ones.
            let rows = new.summed(held_paths.iter().copied()).expect("measured");
            let pending: Cost = later
                .iter()
                .map(|&key| self.old_rows(store, key, &held_paths))
                .fold(Cost::default(), Cost::plus);
            let bound = staged.plus(rows).plus(pending);
            if !bound.under_caps() {
                out.summed = true;
                return out;
            }
            if let Some(ix) = build.filter(|ix| !ix.kept) {
                let own = new.cost(ix.path);
                let paths = [ix.path];
                let owed = later.iter().map(|&key| self.old_rows(store, key, &paths));
                let pending = owed.fold(Cost::default(), Cost::plus);
                if !bound.plus(apart).plus(own).plus(pending).under_caps() {
                    out.summed = true;
                    (out.noted, build, apart) = (true, None, Cost::default());
                } else {
                    apart = apart.plus(own);
                }
            }
            staged = staged.plus(rows);
            out.applied = at + 1;
        }
        out
    }

    fn step(&mut self, ks: &mut Keyspace, mv: &Move, engaged: &mut Engaged) -> TestCaseResult {
        let before = self.phases(ks);
        match *mv {
            Move::Set { store, key, a, b, s } => {
                let value = Value::Doc { a, b, s };
                self.write(ks, &before, (store, key), Some(value), false, engaged)?;
            }
            Move::Short { store, key, a, b, s } => {
                let value = Value::Doc { a, b, s };
                self.write(ks, &before, (store, key), Some(value), true, engaged)?;
            }
            Move::Two { store, keys, docs } => {
                let [(a, b, s), (c, d, t)] = docs;
                let one = (keys[0], Value::Doc { a, b, s });
                let two = (keys[1], Value::Doc { a: c, b: d, s: t });
                self.two(ks, &before, store, [one, two], engaged)?;
            }
            Move::Rename { store, source, target } => {
                self.rename(ks, &before, store, (source, target), engaged)?;
            }
            Move::Str { store, key } => {
                self.write(ks, &before, (store, key), Some(Value::Str), false, engaged)?;
            }
            Move::Del { store, key } => {
                self.write(ks, &before, (store, key), None, false, engaged)?;
            }
            Move::Expire { store, key, persist } => {
                // `PERSIST` takes one of the store's volatile keys where it has
                // one: a key of 64 drawn at random is seldom volatile.
                let volatile = &self.volatile[store];
                let at = usize::from(key) % volatile.len().max(1);
                let key =
                    if persist { volatile.iter().nth(at).copied().unwrap_or(key) } else { key };
                self.expire(ks, &before, (store, key), persist, engaged)?
            }
            Move::Prune { store, key, field, a, b, s } => {
                let Some(value) = with_field(self.docs[store].get(&key), field, (a, b, s)) else {
                    return self.judge(ks, engaged);
                };
                self.path_write(ks, &before, (store, key), Lane::Pruned(field), value, engaged)?
            }
            Move::Patch { store, key } => {
                let Some(old @ Value::Doc { a, .. }) = self.docs[store].get(&key).cloned() else {
                    return self.judge(ks, engaged);
                };
                if a.zeros > 0 {
                    self.path_write(ks, &before, (store, key), Lane::InPlace, old, engaged)?;
                }
            }
            Move::Died { store, key, a, b, s } => {
                self.died(ks, (store, key), Lane::Root, (a, b, s), engaged)?
            }
            Move::Void { store, key, field, a, b, s } => {
                self.died(ks, (store, key), Lane::Pruned(field), (a, b, s), engaged)?
            }
            Move::Gate { store, key, volatile } => {
                self.gate(ks, &before, (store, key, volatile), engaged)?;
            }
            Move::Evict { expiry: true } => {
                self.now = Nanos(self.now.0 + LATER_NS);
                let victims = self.victims();
                reap_all(ks, self.now)?;
                self.deaths(ks, &before, &victims, engaged)?;
            }
            Move::Evict { expiry: false } => {
                let victims = self.victims();
                let mut run = ks.death_run();
                evict_pass(ks, self.now, &mut run);
                ks.death_run_end(run);
                let dead = self.probe(ks, &victims);
                self.deaths(ks, &before, &dead, engaged)?;
            }
            Move::Run { per_store } => self.run(ks, &before, per_store, engaged)?,
            Move::GateTwo { store, pick, gap, docs } => {
                // The first key is one of the store's volatile keys where it
                // has one: a key of 64 drawn at random is seldom volatile.
                let volatile = &self.volatile[store];
                let at = usize::from(pick) % volatile.len().max(1);
                let first = volatile.iter().nth(at).copied().unwrap_or(pick);
                let [(a, b, s), (c, d, t)] = docs;
                let one = (first, Value::Doc { a, b, s });
                let two = ((first + gap) % KEYS, Value::Doc { a: c, b: d, s: t });
                self.gate_two(ks, &before, store, [one, two], engaged)?;
            }
            Move::AliasOver { store } => self.alias_over(ks, store, engaged)?,
            Move::Create { store, path } => self.create(ks, store, path),
            Move::Drop { pick } => {
                if let Some(at) = self.pick(pick) {
                    let ix = self.indexes.remove(at);
                    ks.idx_drop_finish(IndexId(ix.id)).expect("a live index drops");
                }
            }
            Move::Rebuild { pick } => self.rebuild(ks, &before, pick, engaged),
            Move::Lose { store, key } => self.lose(ks, &before, store, key, engaged),
            Move::Mark { pick, cell, stale } => {
                self.mark(ks, &before, pick, cell, stale, engaged)?
            }
            Move::Restart { pick } => self.restart(ks, &before, pick, engaged),
            Move::Tick => self.tick(ks, &before, SLICE, engaged)?,
            Move::Flush => {
                ks.flush_all(self.now);
                for docs in &mut self.docs {
                    docs.clear();
                }
                for volatile in &mut self.volatile {
                    volatile.clear();
                }
            }
        }
        self.judge(ks, engaged)
    }

    /// One write of `key`; `armed`, under `idx_admit_build_refuse` armed for
    /// its command and read back by `fault::fired` (ADR-0227 D10, D17).
    fn write(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        (store, key): (usize, u8),
        value: Option<Value>,
        armed: bool,
        engaged: &mut Engaged,
    ) -> Result<bool, TestCaseError> {
        let owed = self.refusal_owed(before, store, key, value.as_ref());
        let alone = self.each_alone(before, store, key, value.as_ref());
        let key_sum = self.key_sum_owed(before, store, key, value.as_ref());
        // `JSON.SET` over a string is `WRONGTYPE`: nothing changes.
        let wrongtype = matches!(value, Some(Value::Doc { .. }))
            && self.docs[store].get(&key) == Some(&Value::Str);
        if let Some(new) = &value {
            let measured =
                self.paths(before, store, |phase| is_holder(phase) || is_building(phase));
            engaged.past_t += u64::from(measured.len() as u64 * new.tape_bytes() > T);
        }
        if armed {
            fault::arm(IDX_ADMIT_BUILD_REFUSE, FaultSpec::Always);
        }
        let (key_b, lane) = (key_bytes(key), (self.lane, self.now));
        let mutation = self.lane.mutation();
        let written = in_bracket(ks, (store, mutation.as_ref()), &[&key_b], |target| {
            lane_applied(target, &key_b, value.as_ref(), lane)
        });
        let written = written.unwrap_or(false);
        let fired = fault::fired(IDX_ADMIT_BUILD_REFUSE);
        fault::disarm(IDX_ADMIT_BUILD_REFUSE);
        if !written {
            prop_assert_eq!(fired, 0, "the write refused for the build's scratch");
            prop_assert!(owed || wrongtype, "a write refused that every measured index holds");
            engaged.summed_stop += u64::from(owed && alone);
            engaged.key_sum += u64::from(owed && key_sum);
            engaged.kept_refuses += u64::from(self.kept_owed(before, store, value.as_ref()));
            return Ok(false);
        }
        prop_assert!(!wrongtype, "`JSON.SET` over a string applied");
        prop_assert!(!owed, "a write admitted that the measured indexes cannot hold together");
        let queued = self
            .indexes
            .iter()
            .any(|ix| ix.store == store && matches!(before[&ix.id], Some(AttachState::Queued)));
        engaged.queued_unmeasured += u64::from(queued);
        // The point stands for the growth of a never-kept builder's rows at
        // step 4, which is checked before each row's push: fired, the build
        // stopped there for its shortage, before any sum of it could.
        let noted = if fired > 0 {
            let builder = self.builder(before, store).filter(|ix| !ix.kept);
            prop_assert!(builder.is_some(), "the build's point fired with no never-kept builder");
            builder.map(|ix| (ix.id, StopCause::Shortage))
        } else {
            let noted = self.noted(before, store, key, value.as_ref());
            noted.map(|id| (id, StopCause::OwnMeasure))
        };
        self.store_doc(store, key, value);
        let mut after = self.phases(ks);
        if let Some((id, cause)) = noted {
            self.noted_parked((before, &mut after), id, cause)?;
            if cause == StopCause::Shortage {
                engaged.short_parks += 1;
            } else {
                engaged.noted_parks += 1;
                engaged.summed_stop += u64::from(alone);
                let building = self.indexes.iter().find(|ix| ix.id == id).map(|ix| ix.path);
                let together = self.paths(before, store, is_holder).into_iter().chain(building);
                if let Some(new) = self.docs[store].get(&key) {
                    engaged.key_sum += u64::from(new.key_sum_alone(Half::Insert, together));
                }
            }
        }
        prop_assert!(unmoved(before, &after), "a write moved an index's state: {:?}", after);
        Ok(true)
    }

    /// `EXPIRE k` (dead at the next move that lets time pass) or `PERSIST k`
    /// in its bracket: never refused but beside a closed index, and no index
    /// moves (ADR-0227 D15: `EXPIRE` and `PERSIST` change no document).
    fn expire(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        (store, key): (usize, u8),
        persist: bool,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let closed = self.indexes.iter().any(|ix| ix.store == store && ix.closed);
        let (key_b, now) = (key_bytes(key), self.now);
        let at = (!persist).then_some(InternalDeadline::At(Nanos(now.0 + SOON_NS)));
        let answer = in_bracket(ks, (store, None), &[&key_b], |db| {
            db.expire(&key_b, at, ExpireCond::Always, now)
        });
        let Some(applied) = answer else {
            prop_assert!(closed, "`EXPIRE` or `PERSIST` refused beside no closed index");
            return Ok(());
        };
        let live = self.docs[store].contains_key(&key);
        if persist {
            let had = self.volatile[store].remove(&key);
            prop_assert!(!had || applied, "`PERSIST` of a volatile key not applied");
        } else {
            prop_assert_eq!(applied, live, "`EXPIRE`'s answer");
            if live {
                self.volatile[store].insert(key);
            }
        }
        let measured = self.paths(before, store, |phase| is_holder(phase) || is_building(phase));
        if applied && !measured.is_empty() {
            *(if persist { &mut engaged.persists } else { &mut engaged.expires }) += 1;
        }
        let after = self.phases(ks);
        prop_assert!(unmoved(before, &after), "`EXPIRE` moved an index's state: {:?}", after);
        Ok(())
    }

    /// A path write of `value` on `lane`: step 1 and, below T, step 4 measure
    /// no pruned index; past T step 4 counts each (ADR-0227 D6, D15).
    fn path_write(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        (store, key): (usize, u8),
        lane: Lane,
        value: Value,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let counted = ks.idx_counters_total().prune_counted;
        let live = self.paths(before, store, |phase| is_holder(phase) || is_building(phase));
        self.lane = lane;
        let written = self.write(ks, before, (store, key), Some(value), false, engaged);
        self.lane = Lane::Root;
        if written? && live.iter().any(|&path| lane.prunes(path)) {
            *(if lane == Lane::InPlace { &mut engaged.patched } else { &mut engaged.pruned }) += 1;
            engaged.pruned_counted += u64::from(ks.idx_counters_total().prune_counted > counted);
        }
        Ok(())
    }

    /// A write over the key's own expired document: `EXPIRE`d first where it
    /// had no deadline, then the clock moved past it, then the write, then
    /// every other key the clock killed reaped. The root write is any
    /// write's (ADR-0227 D17: the body's death is a change); the pruned one
    /// is void.
    fn died(
        &mut self,
        ks: &mut Keyspace,
        (store, key): (usize, u8),
        lane: Lane,
        (a, b, s): (Arr, Arr, Strs),
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let Some(old @ Value::Doc { .. }) = self.docs[store].get(&key).cloned() else {
            return Ok(());
        };
        if !self.volatile[store].contains(&key) {
            let before = self.phases(ks);
            self.expire(ks, &before, (store, key), false, engaged)?;
            if !self.volatile[store].contains(&key) {
                return Ok(());
            }
            self.judge(ks, engaged)?;
        }
        self.now = Nanos(self.now.0 + LATER_NS);
        let before = self.phases(ks);
        match lane {
            Lane::Root => {
                self.died_set(ks, &before, (store, key), Value::Doc { a, b, s }, engaged)?
            }
            Lane::Pruned(field) => {
                let value = with_field(Some(&old), field, (a, b, s)).expect("a document");
                self.void(ks, &before, (store, key), field, (old, value), engaged)?;
            }
            Lane::InPlace => unreachable!("no patch over an expired document"),
        }
        self.judge(ks, engaged)?;
        let (before, victims) = (self.phases(ks), self.victims());
        reap_all(ks, self.now)?;
        self.deaths(ks, &before, &victims, engaged)
    }

    /// `JSON.SET k $` over its expired document: the body reaps it, then
    /// admits the new state. Refused there, the key is gone all the same, a
    /// change, so a step-1 note parks (ADR-0227 D17).
    fn died_set(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        (store, key): (usize, u8),
        value: Value,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let held = keys_of(ks, store);
        if self.write(ks, before, (store, key), Some(value), false, engaged)? {
            engaged.died_sets += 1;
            return Ok(());
        }
        if keys_of(ks, store) == held {
            return Ok(());
        }
        let noted = self.builder(before, store).filter(|ix| self.old_unfit_with(before, ix, key));
        let noted = noted.map(|ix| ix.id);
        self.store_doc(store, key, None);
        let mut after = self.phases(ks);
        if let Some(id) = noted {
            self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
        }
        prop_assert!(unmoved(before, &after), "a refused write moved a state: {:?}", after);
        Ok(())
    }

    /// The pruned `JSON.SET` over the key's own expired document: the body
    /// reaps it and nothing is written. The pruned indexes' entries leave by
    /// the void prune's hook, each index on its own caps; the others' by the
    /// diff, a step-1 note parking (ADR-0227 D4, D17).
    fn void(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        (store, key): (usize, u8),
        field: Path,
        (old, value): (Value, Value),
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let lane = Lane::Pruned(field);
        self.lane = lane;
        let closed = self.closed_met(store);
        let parks = self.builder(before, store).filter(|ix| {
            let alone = !old.fits(Half::Removal, [ix.path]);
            if lane.prunes(ix.path) { alone } else { self.old_unfit_with(before, ix, key) }
        });
        let parks = parks.map(|ix| ix.id);
        self.lane = Lane::Root;
        let voids = ks.idx_counters_total().prune_void;
        let (key_b, now, mutation) = (key_bytes(key), self.now, lane.mutation());
        let Value::Doc { a, b, s } = value else { unreachable!("a document") };
        let idoc = JsonParser::new().parse(json(a, b, s).as_bytes()).expect("a document");
        let doc = CanonicalDoc::validate(&idoc).expect("canonical");
        let answer = in_bracket(ks, (store, mutation.as_ref()), &[&key_b], |target| {
            target.json_replace(&key_b, &doc, now)
        });
        let Some(answer) = answer else {
            prop_assert!(closed, "a void prune refused at step 1 beside no closed index");
            return Ok(());
        };
        prop_assert_eq!(answer, Ok(false), "the body reaps the expired document");
        engaged.voids += u64::from(ks.idx_counters_total().prune_void > voids);
        self.store_doc(store, key, None);
        let mut after = self.phases(ks);
        if let Some(id) = parks {
            engaged.hook_parks += 1;
            self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
        }
        prop_assert!(unmoved(before, &after), "a void prune moved a state: {:?}", after);
        Ok(())
    }

    /// `JSON.SET k $` whose OOM gate, inside its bracket, evicts every
    /// volatile key it reaches, `k` too: the command answers `-OOM` and
    /// writes nothing, so only the hooks move a state (ADR-0227 D9, D17).
    /// Half the draws make `k` volatile first, so its own death at its gate is
    /// drawn wherever it holds a value; in the others a held `k` survives the
    /// gate, and the commit re-reads it from the store.
    fn gate(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        (store, key, volatile): (usize, u8, bool),
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let held = self.docs[store].contains_key(&key);
        if held && volatile {
            self.expire(ks, before, (store, key), false, engaged)?;
        }
        let key_b = key_bytes(key);
        ks.idx_bracket_enter(ns(store)).expect("the guard is free");
        let Ok(bracket) = ks.idx_bracket_begin(ns(store), &[&key_b], None) else {
            ks.idx_bracket_exit(ns(store));
            let owed = self.refusal_owed(before, store, key, None);
            prop_assert!(owed, "a gate's command refused at step 1 that its holders hold");
            return Ok(());
        };
        let victims = self.victims();
        pressure(ks, 1);
        let answer = ks.free_for_write(self.now);
        pressure(ks, 0);
        ks.idx_bracket_commit(ns(store), bracket);
        ks.idx_bracket_exit(ns(store));
        prop_assert!(answer.is_err(), "a 1-byte limit answers -OOM");
        let dead = self.probe(ks, &victims);
        engaged.gate_deaths += u64::from(!dead.is_empty());
        engaged.gate_own_key += u64::from(dead.contains(&(store, key)));
        let survives = held && !dead.contains(&(store, key));
        engaged.gate_own_survives += u64::from(survives);
        self.deaths(ks, before, &dead, engaged)
    }

    /// `JSON.SET` of two keys in one bracket whose OOM gate, between step 1
    /// and the first write, evicts every volatile key, then lets the writes
    /// run as a gate that freed its room would. A written key's death at the
    /// gate forgets its old rows and its hook runs as another key's, so step
    /// 4 measures both new states on what the store holds after the gate
    /// (ADR-0227 D4, D5, D15, D17). Step 1 measured the old states before it.
    fn gate_two(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        store: usize,
        writes: [(u8, Value); 2],
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let closed = self.indexes.iter().any(|ix| ix.store == store && ix.closed);
        let begin = self.begin_two(before, store, writes.each_ref().map(|(key, _)| *key));
        let keys = writes.each_ref().map(|(key, _)| key_bytes(*key));
        ks.idx_bracket_enter(ns(store)).expect("the guard is free");
        let Ok(bracket) = ks.idx_bracket_begin(ns(store), &[&keys[0], &keys[1]], None) else {
            ks.idx_bracket_exit(ns(store));
            let refused = closed || begin == Begin::Refused;
            prop_assert!(refused, "two gated keys refused at step 1 that their holders hold");
            return Ok(());
        };
        let victims = self.victims();
        pressure(ks, 1);
        let answer = ks.free_for_write(self.now);
        pressure(ks, 0);
        let dead = self.probe(ks, &victims);
        let parks = self.death_parks(before, &dead, &[]);
        for &(of, key) in &dead {
            self.store_doc(of, key, None);
        }
        // A builder the hook parked left the bracket as a noted one does.
        let hooked = self.builder(before, store).is_some_and(|ix| parks.contains(&ix.id));
        let noted = matches!(begin, Begin::Open { noted: true }) || hooked;
        let owed = self.admit_two(before, store, &writes, noted);
        let now = self.now;
        let target = &mut ks.db_mut(store);
        let written = writes.iter().zip(&keys);
        let count =
            written.take_while(|((_, value), key)| applied(target, key, Some(value), now)).count();
        ks.idx_bracket_commit(ns(store), bracket);
        ks.idx_bracket_exit(ns(store));
        prop_assert!(answer.is_err(), "a 1-byte limit answers -OOM");
        prop_assert!(!closed, "two gated keys admitted beside a closed index");
        prop_assert!(begin != Begin::Refused, "two gated keys admitted past their holders' sums");
        prop_assert_eq!(count, owed.applied, "two gated keys: the keys applied");
        engaged.gate_deaths += u64::from(!dead.is_empty());
        engaged.gate_first_key += u64::from(dead.contains(&(store, writes[0].0)) && count > 0);
        engaged.deaths += dead.len() as u64;
        let builder = self.builder(before, store).map(|ix| ix.id);
        let mut parked = parks;
        if let Some(id) = builder.filter(|id| owed.noted && count > 0 && !parked.contains(id)) {
            parked.push(id);
        }
        for (key, value) in writes.into_iter().take(count) {
            self.store_doc(store, key, Some(value));
        }
        let mut after = self.phases(ks);
        for id in parked {
            self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
        }
        prop_assert!(unmoved(before, &after), "two gated keys moved a state: {:?}", after);
        for of in 0..STORES {
            prop_assert_eq!(keys_of(ks, of), self.docs[of].len(), "store {}'s keys", of);
        }
        Ok(())
    }

    /// The store's alias family written whole, then its last member given a
    /// deadline and evicted: its hook's walk meets the other members, more
    /// than a view holds, so it is `Over` (ADR-0227 D9). It runs only where no
    /// key is volatile, so the member's death is the pass's one and leaves the
    /// other moves' victims alone, and the family is written before any
    /// member is volatile: no write over a member walks its group.
    fn alias_over(
        &mut self,
        ks: &mut Keyspace,
        store: usize,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        if !self.victims().is_empty() {
            return Ok(());
        }
        let dying = KEYS + ALIAS_MEMBERS - 1;
        for member in KEYS..=dying {
            if self.docs[store].contains_key(&member) {
                continue;
            }
            let before = self.phases(ks);
            if !self.write(ks, &before, (store, member), Some(ALIAS_DOC), false, engaged)? {
                return Ok(());
            }
        }
        let before = self.phases(ks);
        self.expire(ks, &before, (store, dying), false, engaged)?;
        if !self.volatile[store].contains(&dying) {
            return Ok(());
        }
        let before = self.phases(ks);
        let victims = [(store, dying)];
        let walks_over = ks.idx_counters_total().alias_walk_over;
        let mut run = ks.death_run();
        evict_pass(ks, self.now, &mut run);
        ks.death_run_end(run);
        let dead = self.probe(ks, &victims);
        prop_assert_eq!(&dead, &victims, "the family's member outlived its eviction");
        let walks_over = ks.idx_counters_total().alias_walk_over - walks_over;
        let live = self.paths(&before, store, |phase| is_holder(phase) || is_building(phase));
        prop_assert!(walks_over <= 1, "{} walks `Over` for one member's death", walks_over);
        prop_assert!(live.is_empty() || walks_over == 1, "a member's walk past a view not `Over`");
        self.deaths(ks, &before, &dead, engaged)
    }

    /// A run of deaths at a budget of one charge: every death that charges
    /// spends it, so a run makes one at least and no second that charges
    /// (ADR-0227 D15). An eviction pass is one loop; an expiry tick one a
    /// store, on the one budget. What the run left dies after it. Two
    /// documents of the first store a holder measures are made volatile
    /// first, so a run that charges is cut with a victim left; never alias
    /// members, which `AliasOver` alone gives a deadline.
    fn run(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        per_store: bool,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let held = (0..STORES).find(|&store| !self.paths(before, store, is_holder).is_empty());
        if let Some(store) = held {
            let docs = self.docs[store].range(..KEYS);
            let docs = docs.filter(|(_, value)| matches!(value, Value::Doc { .. }));
            let keys: Vec<u8> = docs.map(|(&key, _)| key).take(2).collect();
            for key in keys {
                self.expire(ks, before, (store, key), false, engaged)?;
            }
        }
        let victims = self.victims();
        let charges = |&(store, key): &(usize, u8)| {
            let measured = self.paths(before, store, |p| is_holder(p) || is_building(p));
            matches!(self.docs[store].get(&key), Some(Value::Doc { .. })) && !measured.is_empty()
        };
        let charging: Vec<(usize, u8)> = victims.iter().copied().filter(charges).collect();
        ks.death_run_for_test(1);
        let mut run = ks.death_run();
        let died = if per_store {
            self.now = Nanos(self.now.0 + LATER_NS);
            let held = |ks: &Keyspace| (0..STORES).map(|store| keys_of(ks, store)).sum::<usize>();
            let was = held(ks);
            ks.expire_tick(self.now, ExpiryBudget::UNBOUNDED, &mut run);
            was - held(ks)
        } else {
            evict_pass(ks, self.now, &mut run);
            let dead = self.probe(ks, &victims);
            let charged = dead.iter().filter(|victim| charging.contains(victim)).count();
            prop_assert!(charged <= 1, "a run spent made a second death that charges");
            dead.len()
        };
        let spent = run.is_spent();
        ks.death_run_end(run);
        ks.death_run_for_test(DEATH_RUN_CHARGES_MAX);
        prop_assert!(died <= 1 + victims.len() - charging.len(), "a run of {} deaths", died);
        if per_store {
            prop_assert!(victims.is_empty() || died >= 1, "a run made no death");
        }
        engaged.runs_cut += u64::from(spent && died < victims.len());
        let dead = if per_store {
            reap_all(ks, self.now)?;
            victims
        } else {
            self.probe(ks, &victims)
        };
        self.deaths(ks, before, &dead, engaged)
    }

    /// Every volatile key of every store.
    fn victims(&self) -> Vec<(usize, u8)> {
        let of = |store: usize| self.volatile[store].iter().map(move |&key| (store, key));
        (0..STORES).flat_map(of).collect()
    }

    /// The live `victims` no longer held: none expired, so the read reaps none.
    fn probe(&self, ks: &mut Keyspace, victims: &[(usize, u8)]) -> Vec<(usize, u8)> {
        let gone =
            |&&(store, key): &&(usize, u8)| !ks.db_mut(store).exists(&key_bytes(key), self.now);
        victims.iter().filter(gone).copied().collect()
    }

    /// `dead` died outside any bracket's diff: each hook measures its state
    /// under the holders and the builder on one meter at the ceiling, each
    /// index on its own caps, so a builder that alone cannot hold one parks
    /// by its own measure and no holder stops (I-M; ADR-0227 D9, D15). A
    /// family member's hook is `Over` where its walk meets more members than
    /// a view holds: nothing is measured (ADR-0227 D9).
    fn deaths(
        &mut self,
        ks: &Keyspace,
        before: &Phases,
        dead: &[(usize, u8)],
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let overs = self.overs(dead);
        let parks = self.death_parks(before, dead, &overs);
        for &(store, key) in dead {
            self.store_doc(store, key, None);
        }
        let mut after = self.phases(ks);
        for store in overs {
            self.over_stopped(store, (before, &mut after), engaged)?;
        }
        for id in parks {
            engaged.hook_parks += 1;
            self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
        }
        engaged.deaths += dead.len() as u64;
        prop_assert!(unmoved(before, &after), "a death moved an index's state: {:?}", after);
        for store in 0..STORES {
            let held = keys_of(ks, store);
            prop_assert_eq!(held, self.docs[store].len(), "store {}'s keys after deaths", store);
        }
        Ok(())
    }

    /// The builders the hooks of `dead` park by their own measure: each that
    /// alone cannot hold a dying state of its store, read before they die. A
    /// store whose hook is `Over` measures nothing.
    fn death_parks(&self, before: &Phases, dead: &[(usize, u8)], overs: &[usize]) -> Vec<u32> {
        let mut parks = Vec::new();
        for store in (0..STORES).filter(|store| !overs.contains(store)) {
            let Some(ix) = self.builder(before, store) else { continue };
            let mut states = dead.iter().filter(|(of, _)| *of == store);
            let docs = &self.docs[store];
            let unfit = |&(_, key): &(usize, u8)| {
                docs.get(&key).is_some_and(|old| !old.fits(Half::Removal, [ix.path]))
            };
            if states.any(unfit) {
                parks.push(ix.id);
            }
        }
        parks
    }

    /// The stores where a dying family member's walk is `Over`: its store
    /// holds more of the other members than a view holds. Read before they
    /// die; a member dies only alone in its store (`alias_over`).
    fn overs(&self, dead: &[(usize, u8)]) -> Vec<usize> {
        let mut out = Vec::new();
        for &(store, key) in dead.iter().filter(|(_, key)| *key >= KEYS) {
            let member = |other: &&u8| **other >= KEYS && **other != key;
            if self.docs[store].keys().filter(member).count() > IDX_ALIAS_GROUP_MAX {
                out.push(store);
            }
        }
        out
    }

    /// A hook's `Over` in `store` (ADR-0227 D9, D12, D18): each holder vetoed,
    /// the builder parked by it, neither by its own measure, so *kept* stays;
    /// a queued, parked or vetoed index is in no plan. `after` reads them as
    /// unmoved.
    fn over_stopped(
        &mut self,
        store: usize,
        (before, after): (&Phases, &mut Phases),
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let over = ParkedBy::Stop(StopCause::Over);
        let mut stopped = 0u64;
        for ix in self.indexes.iter_mut().filter(|ix| ix.store == store) {
            let (judged, phase) = match before[&ix.id] {
                Some(AttachState::Converged) => {
                    (Stopped::Vetoed, AttachState::Vetoed(StopCause::Over))
                }
                Some(AttachState::Building(_)) => {
                    (Stopped::Parked(over), AttachState::Parked(over))
                }
                _ => continue,
            };
            prop_assert_eq!(after[&ix.id], Some(phase), "index {} after an `Over`", ix.id);
            ix.stopped = Some(judged);
            after.insert(ix.id, before[&ix.id]);
            stopped += 1;
        }
        engaged.alias_overs += u64::from(stopped > 0);
        Ok(())
    }

    /// The builder `id` a command noted, parked by `cause` at its end since
    /// a key changed (ADR-0227 D17): the judge's record follows, and `after`
    /// reads it as unmoved.
    fn noted_parked(
        &mut self,
        (before, after): (&Phases, &mut Phases),
        id: u32,
        cause: StopCause,
    ) -> TestCaseResult {
        let parked = ParkedBy::Stop(cause);
        prop_assert_eq!(after[&id], Some(AttachState::Parked(parked)), "index {} noted", id);
        let ix = self.indexes.iter_mut().find(|ix| ix.id == id).expect("live");
        (ix.stopped, ix.kept) = (Some(Stopped::Parked(parked)), false);
        after.insert(id, before[&id]);
        Ok(())
    }

    /// `JSON.SET` of two keys in one bracket, as `MULTI` runs it: a refused
    /// key's command answers an error, the keys before it stand.
    fn two(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        store: usize,
        writes: [(u8, Value); 2],
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let closed = self.indexes.iter().any(|ix| ix.store == store && ix.closed);
        let begin = self.begin_two(before, store, writes.each_ref().map(|(key, _)| *key));
        let owed = match begin {
            Begin::Refused => Admitted::default(),
            Begin::Open { noted } => self.admit_two(before, store, &writes, noted),
        };
        let keys = writes.each_ref().map(|(key, _)| key_bytes(*key));
        let now = self.now;
        let answer = in_bracket(ks, (store, None), &[&keys[0], &keys[1]], |target| {
            let written = writes.iter().zip(&keys);
            written.take_while(|((_, value), key)| applied(target, key, Some(value), now)).count()
        });
        let Some(count) = answer else {
            let refused = closed || begin == Begin::Refused;
            prop_assert!(refused, "two keys refused at step 1 that their holders hold together");
            return Ok(());
        };
        prop_assert!(!closed, "two keys admitted beside a closed index");
        prop_assert!(begin != Begin::Refused, "two keys admitted past their holders' sums");
        prop_assert_eq!(count, owed.applied, "two keys in one bracket: the keys applied");
        engaged.two_keys += u64::from(count == 2);
        engaged.shares_summed += u64::from(owed.summed);
        let noted = (owed.noted && count > 0).then(|| self.builder(before, store).map(|ix| ix.id));
        for (key, value) in writes.into_iter().take(count) {
            self.store_doc(store, key, Some(value));
        }
        let mut after = self.phases(ks);
        if let Some(id) = noted.flatten() {
            self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
        }
        prop_assert!(unmoved(before, &after), "two keys moved an index's state: {:?}", after);
        Ok(())
    }

    /// `RENAME source target` in one bracket over both keys: step 1 is two
    /// keys' (`begin_two`), and it is refused only there. The target's
    /// document is the source's; past T a never-kept build in the bracket is
    /// owed its count, which parks it or leaves it walking (`move_judged`).
    fn rename(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        store: usize,
        (source, target): (u8, u8),
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let closed = self.indexes.iter().any(|ix| ix.store == store && ix.closed);
        let begin = self.begin_two(before, store, [source, target]);
        // The builder's entry at the target, and the target's old state:
        // the commit diffs the old rows against the new.
        let held_before = self.builder(before, store).map(|ix| held_at(ks, store, ix.id, target));
        let old_target = self.docs[store].get(&target).cloned();
        let (from, to) = (key_bytes(source), key_bytes(target));
        let now = self.now;
        let answer = in_bracket(ks, (store, None), &[&from, &to], |db| db.rename(&from, &to, now));
        let Some(answer) = answer else {
            let refused = closed || begin == Begin::Refused;
            prop_assert!(refused, "a `RENAME` refused that its holders hold together");
            return Ok(());
        };
        prop_assert!(!closed, "a `RENAME` admitted beside a closed index");
        let Begin::Open { noted } = begin else {
            return Err(TestCaseError::fail("a `RENAME` admitted past its holders' sums"));
        };
        let moved = self.docs[store].get(&source).cloned();
        prop_assert_eq!(answer, Ok(moved.is_some()), "a `RENAME`'s answer");
        let mut after = self.phases(ks);
        let Some(value) = moved else {
            prop_assert!(unmoved(before, &after), "a `RENAME` of nothing moved a state");
            return Ok(());
        };
        let build = self.builder(before, store);
        let builder = build.map(|ix| ix.id);
        // A never-kept build left in the bracket is owed the moved state's
        // count (ADR-0227 D15's move); a kept builder's moved state was
        // admitted at B with the kept counted, and takes none (rule 5).
        let never_kept = build.filter(|ix| !ix.kept);
        let walks_on = never_kept.is_some() && !noted && matches!(value, Value::Doc { .. });
        engaged.move_under_build += u64::from(walks_on);
        let judged = never_kept
            .filter(|_| walks_on)
            .map(|ix| (ix.id, self.move_judged(before, store, ix.path, &value)));
        let walking =
            build.filter(|ix| is_building(after[&ix.id])).map(|ix| (ix.id, ix.path, ix.kept));
        let volatile = self.volatile[store].contains(&source);
        self.store_doc(store, source, None);
        self.store_doc(store, target, Some(value.clone()));
        if volatile {
            self.volatile[store].insert(target);
        }
        if let Some(id) = builder.filter(|_| noted) {
            self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
        }
        if let Some((id, judged)) = judged {
            let parked = matches!(after[&id], Some(AttachState::Parked(_)));
            engaged.move_noted += u64::from(parked);
            Judge::move_parks(judged, parked, engaged)?;
            if parked {
                self.noted_parked((before, &mut after), id, StopCause::OwnMeasure)?;
            }
        }
        // `move_carries`: the builder the move leaves walking holds the moved
        // entry at the target at once, a kept one's staged with the holders'
        // rows (ADR-0227 D15, D18); its walk may have passed the target. The
        // target's old entry equal to it, the diff leaves the tree as it was. A
        // state it alone cannot hold is its walk's to park.
        if let Some((id, path, kept)) = walking
            && let Some(entry) = value.entry_key(path, Half::Insert)
            && let Some(old_entry) =
                old_target.map_or(Some(None), |old| old.entry_key(path, Half::Insert))
        {
            let pk = PkRef::from_key_hash(KeyHasher::default().hash(&key_bytes(target))).to_raw();
            let moved: BTreeSet<_> = if old_entry == entry {
                held_before.unwrap_or_default()
            } else {
                entry.into_iter().map(|key| (key, pk)).collect()
            };
            engaged.move_kept_rows += u64::from(kept && !moved.is_empty());
            let held = held_at(ks, store, id, target);
            prop_assert_eq!(held, moved, "a builder's entry missing at a `RENAME`'s target");
        }
        prop_assert!(unmoved(before, &after), "a `RENAME` moved an index's state: {:?}", after);
        Ok(())
    }

    /// What a `RENAME`'s count owes the store's never-kept build `build` over
    /// the moved `value` (ADR-0227 D15's move), by the judge's own count over
    /// its own states: nothing under T, nothing where a holder's stop ends it;
    /// else the build's note is required where it holds the state beside no
    /// largest set of the waiting kept that the holders hold it with, and
    /// forbidden where it holds it beside every one.
    fn move_judged(&self, before: &Phases, store: usize, build: Path, value: &Value) -> MoveJudged {
        let holders = self.paths(before, store, is_holder);
        let kept = self.kept_paths(before, store);
        let indexes = u64::try_from(holders.len() + kept.len() + 1).expect("few indexes");
        if indexes * value.tape_bytes() <= T {
            return MoveJudged::Uncounted;
        }
        if !value.fits(Half::Insert, holders.iter().copied()) {
            return MoveJudged::Stands;
        }
        let with = |set: u32| {
            let chosen = kept.iter().enumerate().filter(move |(at, _)| set >> at & 1 == 1);
            holders.iter().copied().chain(chosen.map(|(_, path)| *path))
        };
        let all = (1u32 << kept.len()) - 1;
        let fitting: Vec<u32> =
            (0..=all).filter(|&set| value.fits(Half::Insert, with(set))).collect();
        let largest = fitting
            .iter()
            .filter(|&&set| !fitting.iter().any(|&other| other != set && other & set == set));
        let beside: Vec<bool> =
            largest.map(|&set| value.fits(Half::Insert, with(set).chain([build]))).collect();
        MoveJudged::Counted {
            required: beside.iter().all(|fits| !fits),
            forbidden: beside.iter().all(|fits| *fits),
            skipped: !fitting.contains(&all),
        }
    }

    /// The count's verdict against the build's phase after the `RENAME`.
    fn move_parks(judged: MoveJudged, parked: bool, engaged: &mut Engaged) -> TestCaseResult {
        match judged {
            MoveJudged::Uncounted => {
                prop_assert!(!parked, "a `RENAME` under T parked its build");
            }
            // A holder's stop: nothing noted, the stage as built.
            MoveJudged::Stands => {}
            MoveJudged::Counted { required, forbidden, skipped } => {
                engaged.move_counted += 1;
                engaged.move_skipped += u64::from(skipped);
                let red = "a builder converged over a moved document it was not counted for";
                prop_assert!(!required || parked, "{}", red);
                let red = "a build parked for a moved document it holds beside the rest";
                prop_assert!(!forbidden || !parked, "{}", red);
            }
        }
        Ok(())
    }

    fn create(&mut self, ks: &mut Keyspace, store: usize, path: Path) {
        if self.indexes.iter().filter(|ix| ix.store == store).count() >= LIVE_MAX {
            return;
        }
        let (id, generation) = (self.next_id, self.next_generation);
        (self.next_id, self.next_generation) = (id + 1, generation + 1);
        ks.idx_create(IndexSpec {
            id: IndexId(id),
            generation,
            ns: ns(store),
            name: format!("idx-{id}").into_bytes(),
            program: compile(path.source().as_bytes()).expect("a path").as_bytes().to_vec(),
            key_type: path.key_type(),
            state: IndexState::Declared,
        })
        .expect("declare");
        let ix = Index {
            id,
            store,
            path,
            generation,
            kept: false,
            closed: false,
            stopped: None,
            restart_owed: false,
        };
        self.indexes.push(ix);
    }

    fn rebuild(&mut self, ks: &mut Keyspace, before: &Phases, pick: usize, engaged: &mut Engaged) {
        let Some(at) = self.pick(pick) else { return };
        let id = self.indexes[at].id;
        let catalog = ks.idx_registry().get_by_id(IndexId(id)).expect("live").state;
        if catalog != IndexState::Ready {
            return;
        }
        let generation = self.next_generation;
        self.next_generation += 1;
        ks.idx_rebuild(IndexId(id), generation).expect("a ready index rebuilds");
        engaged.rebuild_walking += u64::from(matches!(before[&id], Some(AttachState::Building(_))));
        let ix = &mut self.indexes[at];
        (ix.generation, ix.stopped, ix.restart_owed) = (generation, None, false);
    }

    fn lose(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        store: usize,
        key: u8,
        engaged: &mut Engaged,
    ) {
        let key = key_bytes(key);
        ks.idx_bracket_enter(ns(store)).expect("the guard is free");
        let refused = match ks.idx_bracket_begin(ns(store), &[key.as_slice()], None) {
            Ok(bracket) => {
                // The command's span ends without its commit: the exit loses it.
                std::mem::forget(bracket);
                false
            }
            Err(_) => true,
        };
        ks.idx_bracket_exit(ns(store));
        if refused {
            return;
        }
        for ix in self.indexes.iter_mut().filter(|ix| ix.store == store) {
            match before[&ix.id] {
                Some(AttachState::Building(_)) => {
                    engaged.loss_walking += 1;
                    ix.stopped = Some(Stopped::Parked(ParkedBy::Stop(StopCause::Loss)));
                    ix.closed = true;
                    // The replica's state is the registry's: a replica that
                    // read `Ready` asks the node-wide rebuild instead.
                    let replica = ks.idx_registry().cell_state(IndexId(ix.id));
                    ix.restart_owed = replica != Some(IndexState::Ready);
                }
                Some(AttachState::Converged) => {
                    ix.stopped = Some(Stopped::Vetoed);
                    ix.closed = true;
                }
                _ => {}
            }
        }
    }

    fn mark(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        pick: usize,
        cell: u16,
        stale: bool,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        let Some(at) = self.pick(pick) else { return Ok(()) };
        let ix = &mut self.indexes[at];
        let generation = if stale { ix.generation - 1 } else { ix.generation };
        let marked = ks.idx_park_by_mark((ns(ix.store), IndexId(ix.id), generation), CellId(cell));
        let Some(phase) = before[&ix.id] else { return Ok(()) };
        prop_assert_eq!(marked, !stale, "a mark parks the copy of its generation alone");
        if stale {
            return Ok(());
        }
        let by = match phase {
            AttachState::Parked(ParkedBy::Stop(StopCause::Loss)) => {
                engaged.mark_over_loss += 1;
                ParkedBy::Mark(CellId(cell))
            }
            AttachState::Parked(first) => {
                engaged.mark_keeps_cause += 1;
                first
            }
            AttachState::Building(_) => {
                engaged.mark_walking += 1;
                ParkedBy::Mark(CellId(cell))
            }
            _ => ParkedBy::Mark(CellId(cell)),
        };
        // A mark drops the restart owed (ADR-0227 D21 rule 3).
        (ix.stopped, ix.kept, ix.restart_owed) = (Some(Stopped::Parked(by)), false, false);
        Ok(())
    }

    fn restart(&mut self, ks: &mut Keyspace, before: &Phases, pick: usize, engaged: &mut Engaged) {
        let Some(at) = self.pick(pick) else { return };
        let ix = &mut self.indexes[at];
        let owed = matches!(
            before[&ix.id],
            Some(
                AttachState::Parked(ParkedBy::Stop(StopCause::Loss))
                    | AttachState::Vetoed(StopCause::Loss)
            )
        );
        if !owed {
            return;
        }
        engaged.restart += 1;
        engaged.restart_converged +=
            u64::from(before[&ix.id] == Some(AttachState::Vetoed(StopCause::Loss)));
        ks.idx_restart(ns(ix.store), IndexId(ix.id));
        (ix.stopped, ix.restart_owed) = (None, false);
    }

    fn tick(
        &mut self,
        ks: &mut Keyspace,
        before: &Phases,
        budget: BackfillBudget,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        // The tick's restarts come before its picks (ADR-0216 D5; ADR-0227
        // D21 rule 9): each restart owed is queued, then judged as queued.
        let mut requeued = before.clone();
        for ix in self.indexes.iter_mut().filter(|ix| ix.restart_owed) {
            requeued.insert(ix.id, Some(AttachState::Queued));
            (ix.stopped, ix.restart_owed) = (None, false);
            engaged.tick_restart += 1;
        }
        let before = &requeued;
        let counted = ks.idx_counters_total().prune_counted;
        let struck = |ks: &Keyspace, ix: &Index| {
            ks.idx_counters(ns(ix.store), IndexId(ix.id)).map_or(0, |c| c.kept_struck)
        };
        let struck_before: Vec<u64> = self.indexes.iter().map(|ix| struck(ks, ix)).collect();
        ks.idx_backfill_tick(self.now, budget);
        engaged.count_owed += u64::from(ks.idx_counters_total().prune_counted > counted);
        let after = self.phases(ks);
        // A strike's bit goes where the walk that struck it ends: a walk of
        // its store converged in this tick, and it was kept (ADR-0227 D18).
        for (at, was) in struck_before.into_iter().enumerate() {
            let ix = &self.indexes[at];
            if struck(ks, ix) == was {
                continue;
            }
            let ended = self.indexes.iter().any(|other| {
                other.store == ix.store
                    && is_building(before[&other.id])
                    && after[&other.id] == Some(AttachState::Converged)
            });
            prop_assert!(ix.kept && ended, "index {}'s bit taken by no walk's end", ix.id);
            engaged.struck += 1;
            self.indexes[at].kept = false;
        }
        let queued = |phase: Option<AttachState>| matches!(phase, None | Some(AttachState::Queued));
        for at in 0..self.indexes.len() {
            let (id, store) = (self.indexes[at].id, self.indexes[at].store);
            let (was, now) = (before[&id], after[&id]);
            if queued(was) && !queued(now) {
                self.began(before, at, budget, engaged)?;
            }
            match now {
                Some(AttachState::Converged) if was != Some(AttachState::Converged) => {
                    let ix = &mut self.indexes[at];
                    (ix.kept, ix.closed) = (true, false);
                }
                Some(AttachState::Parked(ParkedBy::Stop(cause)))
                    if self.indexes[at].stopped.is_none() =>
                {
                    let path = self.indexes[at].path;
                    prop_assert_eq!(cause, StopCause::OwnMeasure, "index {} parked by a tick", id);
                    // A walk counts its store's converged indexes before it,
                    // and the kept it has not struck.
                    let kept = self.kept_paths(before, store);
                    let walked = self.paths(&after, store, is_holder).into_iter().chain(kept);
                    let walked = walked.chain([path]);
                    let walked: Vec<Path> = walked.collect();
                    let unfit: Vec<&Value> = self.docs[store]
                        .values()
                        .filter(|value| !value.fits(Half::Insert, walked.iter().copied()))
                        .collect();
                    prop_assert!(
                        !unfit.is_empty(),
                        "index {} parked with every document fitting",
                        id
                    );
                    engaged.own_measure += 1;
                    let alone = unfit.iter().all(|value| value.fits(Half::Insert, [path]));
                    engaged.summed_stop += u64::from(alone);
                    let ix = &mut self.indexes[at];
                    (ix.stopped, ix.kept) = (Some(Stopped::Parked(ParkedBy::Stop(cause))), false);
                }
                _ => {}
            }
        }
        // The fleet's flip on a one-cell node: the catalog follows the cell.
        for ix in &self.indexes {
            let registry = ks.idx_registry();
            let ready = registry.cell_state(IndexId(ix.id)) == Some(IndexState::Ready);
            let catalog = registry.get_by_id(IndexId(ix.id)).expect("live").state;
            if ready && catalog == IndexState::Backfilling {
                let flip = ks.idx_set_catalog_state(IndexId(ix.id), IndexState::Ready);
                flip.expect("Backfilling → Ready");
            }
        }
        Ok(())
    }

    /// The index at `at` began its walk in this tick: its store built
    /// nothing, and it was first in the store's turn among the queued.
    fn began(
        &self,
        before: &Phases,
        at: usize,
        budget: BackfillBudget,
        engaged: &mut Engaged,
    ) -> TestCaseResult {
        // A tick of more than one slice may end a walk and begin the next.
        if budget.max_steps > 1 {
            return Ok(());
        }
        let ix = &self.indexes[at];
        let store = || self.indexes.iter().filter(|other| other.store == ix.store);
        let building =
            store().any(|other| matches!(before[&other.id], Some(AttachState::Building(_))));
        prop_assert!(!building, "two indexes of one store building");
        let turn = |other: &Index| (!other.closed, !other.kept, other.id);
        let waiting: Vec<&Index> = store()
            .filter(|other| matches!(before[&other.id], None | Some(AttachState::Queued)))
            .collect();
        let first = waiting.iter().map(|other| turn(other)).min().expect("it waited");
        prop_assert_eq!(turn(ix), first, "a kept or closed one waited behind a lower id");
        engaged.turn_contested += u64::from(waiting.len() > 1);
        let lowest = waiting.iter().map(|other| other.id).min().expect("it waited");
        engaged.turn_not_by_id += u64::from(lowest != ix.id);
        Ok(())
    }

    /// The properties every move leaves holding.
    fn judge(&self, ks: &Keyspace, engaged: &mut Engaged) -> TestCaseResult {
        let mut walks = [0usize; STORES];
        for ix in &self.indexes {
            let Some(phase) = ks.idx_phase(ns(ix.store), IndexId(ix.id)) else {
                prop_assert!(ix.stopped.is_none(), "index {} stopped with no store", ix.id);
                continue;
            };
            let tree = entries(ks, ix.store, ix.id);
            let spec = ks.idx_registry().get_by_id(IndexId(ix.id)).expect("live");
            prop_assert_eq!(spec.generation, ix.generation, "the catalog's generation moved");
            match (ix.stopped, phase) {
                (Some(Stopped::Parked(by)), AttachState::Parked(cause)) => {
                    prop_assert_eq!(cause, by, "index {}'s cause", ix.id);
                    if matches!(by, ParkedBy::Mark(_)) {
                        prop_assert!(tree.is_empty(), "a slice walked after its copy's park");
                    }
                }
                (Some(Stopped::Vetoed), AttachState::Vetoed(_)) => {}
                (None, AttachState::Queued) => {
                    prop_assert!(tree.is_empty(), "queued index {} holds entries", ix.id);
                }
                (None, AttachState::Building(_)) => walks[ix.store] += 1,
                (None, AttachState::Converged) => {
                    let expected = self.expected(ix.store, ix.path);
                    let Some(expected) = expected else {
                        return Err(TestCaseError::fail(format!("{} converged unfit", ix.id)));
                    };
                    engaged.served_entries += u64::from(!expected.is_empty());
                    prop_assert_eq!(
                        &tree,
                        &expected,
                        "converged index {} differs from its documents",
                        ix.id
                    );
                    let rows = ks.idx_sidecar_candidates(ns(ix.store));
                    let row = rows.iter().find(|row| row.0 == IndexId(ix.id));
                    prop_assert_eq!(row.map(|row| row.1), Some(ix.generation), "the generation");
                }
                (stopped, phase) => {
                    prop_assert!(
                        false,
                        "index {}: judged {:?}, engine {:?}",
                        ix.id,
                        stopped,
                        phase
                    );
                }
            }
        }
        prop_assert!(walks.iter().all(|&n| n <= 1), "two indexes of one store building");
        for store in 0..STORES {
            let phases = self.phases(ks);
            let holders = self.paths(&phases, store, is_holder);
            for (key, value) in &self.docs[store] {
                let fits = value.fits(Half::Insert, holders.iter().copied());
                prop_assert!(
                    fits,
                    "store {}'s key {} passes its converged indexes together",
                    store,
                    key
                );
            }
        }
        Ok(())
    }

    /// Ticked to rest, no index waits or walks: each converged or stopped.
    fn rest(&mut self, ks: &mut Keyspace, engaged: &mut Engaged) -> TestCaseResult {
        let moving = |phase: &Option<AttachState>| {
            matches!(phase, None | Some(AttachState::Queued | AttachState::Building(_)))
        };
        for _ in 0..REST_TICKS {
            let before = self.phases(ks);
            if !before.values().any(moving) {
                break;
            }
            self.tick(ks, &before, BackfillBudget::default(), engaged)?;
            self.judge(ks, engaged)?;
        }
        for (id, phase) in self.phases(ks) {
            prop_assert!(!moving(&phase), "index {} never converged at rest: {:?}", id, phase);
        }
        // A release build counts what a debug build asserts.
        let defects = ks.idx_counters_total().attach_defects;
        prop_assert_eq!(defects, 0, "a state's call its edge does not leave");
        let removals = ks.idx_counters_total().meter_removal_degraded;
        prop_assert_eq!(removals, 0, "a holder's removal meter spent");
        Ok(())
    }
}

/// `old` with `field` replaced from `doc`; `None` where `old` is no document.
fn with_field(old: Option<&Value>, field: Path, (a, b, s): (Arr, Arr, Strs)) -> Option<Value> {
    let Some(&Value::Doc { a: mut a0, b: mut b0, s: mut s0 }) = old else { return None };
    match field {
        Path::A => a0 = a,
        Path::B => b0 = b,
        Path::S => s0 = s,
    }
    Some(Value::Doc { a: a0, b: b0, s: s0 })
}

/// The node's limit: 1 byte under `volatile-ttl`, so every pass evicts each
/// volatile key it reaches; 0 lifts it.
fn pressure(ks: &mut Keyspace, limit_bytes: u64) {
    let policy =
        if limit_bytes == 0 { EvictionPolicy::NoEviction } else { EvictionPolicy::VolatileTtl };
    ks.set_pressure(PressureConfig { limit_bytes, policy, samples: 5 });
}

/// A MAINTAIN tick's eviction pass at a 1-byte limit, on `run`.
fn evict_pass(ks: &mut Keyspace, now: Nanos, run: &mut inf_store::DeathRun) {
    pressure(ks, 1);
    let budget = EvictBudget { max_evictions: 1_000 };
    ks.evict_tick(now, budget, &mut TrimAllowance::tick(), run);
    pressure(ks, 0);
}

/// Expiry ticks at `now` until every wheel has caught up: each a run.
fn reap_all(ks: &mut Keyspace, now: Nanos) -> TestCaseResult {
    for _ in 0..REST_TICKS {
        if ks.expiry_settled(now) {
            return Ok(());
        }
        let mut run = ks.death_run();
        ks.expire_tick(now, ExpiryBudget::UNBOUNDED, &mut run);
        ks.death_run_end(run);
    }
    prop_assert!(ks.expiry_settled(now), "the wheels never caught up");
    Ok(())
}

fn keys_of(ks: &Keyspace, store: usize) -> usize {
    ks.db(store).map_or(0, CellStore::len)
}

/// No state moved, but a store's materialization installing its indexes.
fn unmoved(before: &Phases, after: &Phases) -> bool {
    before.iter().all(|(id, &was)| match was {
        None => matches!(after[id], None | Some(AttachState::Queued)),
        Some(_) => after[id] == was,
    })
}

/// Judges `share`'s cases: which they are, and what they reached, in sum.
fn judge_share(share: u32) -> (Vec<u32>, Engaged) {
    let config = Config { cases: CASES, failure_persistence: None, ..Config::default() };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let engaged = RefCell::new(Engaged::default());
    let (drawn, red) = (Cell::new(0), Cell::new(false));
    let judged_cases = RefCell::new(Vec::new());
    let schedule = prop::collection::vec(arb_move(), 1..=MOVES_MAX);
    runner
        .run(&schedule, |moves| {
            let case: u32 = drawn.replace(drawn.get() + 1);
            // Past a red the runner shrinks it: each schedule it tries is judged.
            let shrinks = red.replace(true);
            if !shrinks && case % SHARES != share {
                red.set(false);
                return Ok(());
            }
            judged_cases.borrow_mut().push(case);
            let judged = judge_schedule(&moves, &mut engaged.borrow_mut());
            red.set(shrinks || judged.is_err());
            judged
        })
        .expect("every move judged");
    (judged_cases.into_inner(), engaged.into_inner())
}

/// One case: its moves on a new keyspace, each judged, then the rest.
fn judge_schedule(moves: &[Move], engaged: &mut Engaged) -> TestCaseResult {
    let cfg = StoreConfig {
        doc_max_path_matches: u32::try_from(MATCHES_MAX).expect("small"),
        ..StoreConfig::default()
    };
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0));
    let mut ks = Keyspace::new(cfg, &census.0);
    for store in 0..STORES {
        ks.db_mut(store).maint_limits_for_test(LIMITS);
    }
    let mut judge = Judge::new();
    for mv in moves {
        judge.step(&mut ks, mv, engaged)?;
    }
    judge.rest(&mut ks, engaged)
}

// nextest-long: 25 s
#[test]
fn a_schedule_keeps_every_index_state_judged() {
    let engaged = std::thread::scope(|threads| {
        let shares: Vec<_> =
            (0..SHARES).map(|share| threads.spawn(move || judge_share(share))).collect();
        let (mut cases, mut sum) = (Vec::new(), Engaged::default());
        for share in shares {
            match share.join() {
                Ok((judged, engaged)) => {
                    cases.extend(judged);
                    sum.add(&engaged);
                }
                Err(red) => std::panic::resume_unwind(red),
            }
        }
        cases.sort_unstable();
        assert!(cases.into_iter().eq(0..CASES), "the shares judge each case once");
        sum
    });
    let floors = [
        ("turn_contested", engaged.turn_contested),
        ("turn_not_by_id", engaged.turn_not_by_id),
        ("queued_unmeasured", engaged.queued_unmeasured),
        ("mark_walking", engaged.mark_walking),
        ("mark_over_loss", engaged.mark_over_loss),
        ("mark_keeps_cause", engaged.mark_keeps_cause),
        ("loss_walking", engaged.loss_walking),
        ("restart", engaged.restart),
        ("restart_converged", engaged.restart_converged),
        ("tick_restart", engaged.tick_restart),
        ("rebuild_walking", engaged.rebuild_walking),
        ("own_measure", engaged.own_measure),
        ("noted_parks", engaged.noted_parks),
        ("served_entries", engaged.served_entries),
        ("count_owed", engaged.count_owed),
        ("past_t", engaged.past_t),
        ("summed_stop", engaged.summed_stop),
        ("key_sum", engaged.key_sum),
        ("kept_refuses", engaged.kept_refuses),
        ("short_parks", engaged.short_parks),
        ("two_keys", engaged.two_keys),
        ("shares_summed", engaged.shares_summed),
        ("move_under_build", engaged.move_under_build),
        ("move_counted", engaged.move_counted),
        ("move_noted", engaged.move_noted),
        ("expires", engaged.expires),
        ("persists", engaged.persists),
        ("pruned", engaged.pruned),
        ("pruned_counted", engaged.pruned_counted),
        ("patched", engaged.patched),
        ("died_sets", engaged.died_sets),
        ("voids", engaged.voids),
        ("gate_deaths", engaged.gate_deaths),
        ("deaths", engaged.deaths),
        ("gate_first_key", engaged.gate_first_key),
        ("alias_overs", engaged.alias_overs),
    ];
    for (name, count) in floors {
        assert!(count > 0, "VACUOUS: {name} never reached ({engaged:?})");
    }
    let (counted, noted) = (engaged.move_counted, engaged.move_noted);
    println!("move_counted: {counted} move_noted: {noted} move_skipped: {}", engaged.move_skipped);
    // A run's cut, a gate's own key and its survival: each drawn often, not
    // once; a move that leaves a builder kept, under fewer draws.
    let floors = [
        ("gate_own_key", engaged.gate_own_key, 50),
        ("gate_own_survives", engaged.gate_own_survives, 50),
        ("runs_cut", engaged.runs_cut, 50),
        ("move_kept_rows", engaged.move_kept_rows, 10),
    ];
    for (name, count, floor) in floors {
        println!("floor {name}: {count} (at least {floor})");
        let red = format!("VACUOUS: {name} reached {count} times, under {floor}");
        assert!(count >= floor, "{red} ({engaged:?})");
    }
}

/// The judge's arithmetic is the evaluator's: each shape's charges and
/// matches as `eval` takes them, the match cap where `eval` refuses, and the
/// tape bytes the canonical document's. Red here, the property's judge is
/// wrong, not the engine.
#[test]
fn the_judge_charges_as_the_evaluator() {
    let shapes = [
        (0, 0, 0, 0, Strs::NONE),
        (1, 0, 0, 1, Strs { count: 1, len: STR_LEN_MIN }),
        (3, 2, 5, 7, Strs { count: 2, len: 31 }),
        (600, 0, 0, 552, Strs { count: 3, len: 32 }),
        (0, 1_170, 0, 0, Strs::NONE),
        (1_016, 0, 0, 0, Strs { count: 2, len: STR_LEN_MAX }),
    ];
    for (a_zeros, a_nulls, b_zeros, b_nulls, s) in shapes {
        let a = Arr { zeros: a_zeros, nulls: a_nulls };
        let b = Arr { zeros: b_zeros, nulls: b_nulls };
        let value = Value::Doc { a, b, s };
        let idoc = JsonParser::new().parse(json(a, b, s).as_bytes()).expect("a document");
        assert_eq!(idoc.len() as u64, value.tape_bytes(), "{value:?}'s tape bytes");
        let doc = CanonicalDoc::validate(&idoc).expect("canonical");
        let mut text = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::Utf8, IndexScalar::Utf8(&s.text()), &mut text)
            .expect("a key");
        let s_bytes = u64::from(s.count) * text.as_bytes().len() as u64;
        assert_eq!(value.cost(Path::S).key_bytes, s_bytes, "{s:?}'s key bytes");
        for path in [Path::A, Path::B, Path::S] {
            let program = compile(path.source().as_bytes()).expect("a path");
            let cost = value.cost(path);
            #[allow(clippy::disallowed_methods, reason = "meter: the judge's, read against eval's")]
            let mut meter = EntryMeter::new();
            let left = meter.left();
            let unbounded = EvalLimits { max_matches: u32::MAX };
            let evaluation =
                eval(&program, doc.tape().root(), &unbounded, &mut meter).expect("under 2²²");
            let charges = cost.charges - value.text_charges(path);
            assert_eq!(left - meter.left(), charges, "{value:?} under {path:?}: charges");
            assert_eq!(evaluation.values().len() as u64, cost.matches, "{value:?}: matches");
            if cost.matches > 0 {
                let max_matches = u32::try_from(cost.matches - 1).expect("small");
                let capped = EvalLimits { max_matches };
                #[allow(clippy::disallowed_methods, reason = "meter: the cap, against eval's")]
                let mut meter = EntryMeter::new();
                let refused = eval(&program, doc.tape().root(), &capped, &mut meter);
                assert!(matches!(refused, Err(EvalError::TooManyMatches)), "{value:?}: the cap");
            }
        }
    }
}
