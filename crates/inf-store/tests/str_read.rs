//! `StoreMut::read_str` (ADR-0249 D1): a string within the bound is
//! `get_str`'s read, and a longer one is only measured.

use inf_foundation::time::Nanos;
use inf_store::{
    CountedAs, EvictionPolicy, Keyspace, KeyspaceSeed, OpenAsk, PressureConfig, Refused, SetExpire,
    SetOptions, StoreConfig, StoreMut, StrRead, StreamKind, StreamLimits,
};
use proptest::prelude::*;

const NOW: Nanos = Nanos(1_000_000_000);
const MOST: usize = 64;

fn fresh(policy: EvictionPolicy) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let mut ks = Keyspace::new(config(), &census);
    ks.set_pressure(PressureConfig { limit_bytes: 0, policy, samples: 5 });
    ks
}

fn config() -> StoreConfig {
    StoreConfig { evict_seed: 0x57A6_0EAD, ..StoreConfig::default() }
}

/// [`fresh`] with a table of `streams_max` stream records, so an open can be admitted.
fn streaming(policy: EvictionPolicy, streams_max: u32) -> Keyspace {
    let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
    let limits = StreamLimits { streams_max, stalled_ms: 10_000, pause_ms: 1_000 };
    let seed = KeyspaceSeed::Uncataloged { cfg: config(), specs: Vec::new() };
    let mut ks = seed.build(&census, Some(limits)).expect("a keyspace with its hold table");
    ks.set_pressure(PressureConfig { limit_bytes: 0, policy, samples: 5 });
    ks
}

fn set(store: &mut StoreMut<'_>, key: &[u8], text: &[u8], expire: SetExpire, now: Nanos) {
    store.set(key, text, SetOptions { expire, ..SetOptions::default() }, now).expect("set");
}

#[test]
fn the_bound_is_the_longest_text() {
    let mut ks = fresh(EvictionPolicy::AllKeysLfu);
    let mut store = ks.db_mut(0);
    for length in [0, 1, MOST - 1, MOST] {
        set(&mut store, b"k", &vec![b't'; length], SetExpire::Clear, NOW);
        let read = store.read_str(b"k", NOW, MOST);
        assert_eq!(read, Ok(StrRead::Text(&vec![b't'; length])), "{length} B");
    }
    for length in [MOST + 1, 70_000] {
        set(&mut store, b"k", &vec![b't'; length], SetExpire::Clear, NOW);
        assert_eq!(store.read_str(b"k", NOW, MOST), Ok(StrRead::Over(length)));
        let read = store.read_str(b"k", NOW, length);
        assert_eq!(read, Ok(StrRead::Text(&vec![b't'; length])), "a bound of the told length");
    }
    set(&mut store, b"k", b"", SetExpire::Clear, NOW);
    assert_eq!(store.read_str(b"k", NOW, 0), Ok(StrRead::Text(b"")), "nothing is over no bytes");
}

#[test]
fn an_expired_string_is_a_miss_whatever_its_length() {
    let mut ks = fresh(EvictionPolicy::AllKeysLru);
    let mut store = ks.db_mut(0);
    let deadline = Nanos(NOW.0 + 1_000_000);
    set(&mut store, b"k", &[b't'; MOST + 1], SetExpire::At(deadline), NOW);
    assert_eq!(store.read_str(b"k", NOW, MOST), Ok(StrRead::Over(MOST + 1)), "before it");
    let before = store.stats();
    assert_eq!(store.read_str(b"k", Nanos(deadline.0 + 1_000_000), MOST), Ok(StrRead::Miss));
    let after = store.stats();
    assert_eq!(after.keyspace_misses, before.keyspace_misses + 1);
    assert_eq!(after.expired_lazy, before.expired_lazy + 1, "the read reaped it");
}

/// How a string over the bound is served, and what it leaves beside `get_str`'s hits and marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Served {
    /// By `get_str`: the reference.
    Plain,
    /// Measured, looked up for an open, and opened.
    Opened(CountedAs),
    /// The same, its cell full: refused.
    Refused,
    /// Refused, then answered whole by a read of the told length.
    RefusedThenWhole,
    /// Looked up for an open that its caller never asks for.
    Dropped,
}

/// A string over the bound is counted and marked once, by whichever step serves it: an open
/// admitted leaves what `get_str` leaves, one refused or never asked for leaves nothing, and a
/// refused one's whole answer pays by itself. A read that names its key twice pays twice.
#[test]
fn a_string_over_the_bound_is_counted_where_it_is_served() {
    const READS: u32 = 400;
    let left = |served: Served, naming: usize| {
        let free = if matches!(served, Served::Opened(_)) { READS } else { 0 };
        let mut ks = streaming(EvictionPolicy::AllKeysLfu, 1 + free);
        let mut store = ks.db_mut(0);
        set(&mut store, b"other", b"o", SetExpire::Clear, NOW);
        let other = store.open_body(b"other", NOW, CountedAs::StatementRead).expect("stored");
        let ask = OpenAsk { kind: StreamKind::Read, versions: &[other], own_bytes: 0 };
        store.open_stream(&ask, &mut |_| {}).expect("the first record");
        set(&mut store, b"k", &[b't'; MOST + 1], SetExpire::Clear, NOW);
        assert_eq!(store.stats().keyspace_hits, 0, "a statement's open and a write count none");
        for _ in 0..READS {
            if served == Served::Plain {
                (0..naming).for_each(|_| assert!(store.get_str(b"k", NOW).is_ok()));
                continue;
            }
            assert_eq!(store.read_str(b"k", NOW, MOST), Ok(StrRead::Over(MOST + 1)));
            let counted_as = match served {
                Served::Opened(counted_as) => counted_as,
                _ => CountedAs::KeyRead,
            };
            let body = store.open_body(b"k", NOW, counted_as).expect("stored");
            let versions = vec![body; naming];
            let ask = OpenAsk { kind: StreamKind::Read, versions: &versions, own_bytes: 0 };
            match served {
                Served::Plain | Served::Dropped => continue,
                Served::Opened(_) => {
                    store.open_stream(&ask, &mut |_| {}).expect("a record free");
                }
                Served::Refused | Served::RefusedThenWhole => {
                    let refused = store.open_stream(&ask, &mut |_| {});
                    assert_eq!(refused.err(), Some(Refused::Count), "no record is free");
                }
            }
            if served == Served::RefusedThenWhole {
                let whole = store.read_str(b"k", NOW, MOST + 1);
                assert!(matches!(whole, Ok(StrRead::Text(_))));
            }
        }
        (store.stats().keyspace_hits, store.object_freq(b"k", NOW))
    };
    let nothing = left(Served::Dropped, 1);
    let [once, twice] = [1, 2].map(|naming| left(Served::Plain, naming));
    assert_eq!((nothing.0, once.0, twice.0), (0, u64::from(READS), 2 * u64::from(READS)));
    assert!(nothing.1 < once.1 && once.1 < twice.1, "the frequency tells the marks apart");
    let rows = [
        (Served::Opened(CountedAs::KeyRead), 1, once),
        (Served::Opened(CountedAs::KeyRead), 2, twice),
        (Served::Opened(CountedAs::StatementRead), 1, nothing),
        (Served::Refused, 1, nothing),
        (Served::RefusedThenWhole, 1, once),
    ];
    for (served, naming, want) in rows {
        assert_eq!(left(served, naming), want, "{served:?}, its key named {naming} times");
    }
}

/// A document is no string, however long: `Over` would answer its length.
#[cfg(feature = "doc")]
#[test]
fn a_document_is_the_wrong_type_at_every_length() {
    use inf_doc::model::{Value, encode};
    use inf_store::{JsonSetOptions, OpError};
    for length in [1, 4 * MOST] {
        let value = Value::Obj(vec![("s".into(), Value::Str("t".repeat(length)))]);
        let idoc = encode(&value).expect("encodes");
        let doc = inf_doc::CanonicalDoc::validate(&idoc).expect("canonical");
        // The bounded read, and `get_str` beside it, as often as a frequency
        // that counts by chance needs to show its marks.
        let [bounded, plain] = [true, false].map(|bounded| {
            let mut ks = fresh(EvictionPolicy::AllKeysLfu);
            let mut store = ks.db_mut(0);
            store.json_set(b"k", &doc, JsonSetOptions::default(), NOW).expect("set");
            let set = store.object_freq(b"k", NOW);
            for _ in 0..400 {
                if bounded {
                    assert_eq!(store.read_str(b"k", NOW, MOST), Err(OpError::WrongType));
                } else {
                    assert_eq!(store.get_str(b"k", NOW), Err(OpError::WrongType));
                }
            }
            (store.stats().keyspace_hits, set, store.object_freq(b"k", NOW))
        });
        assert_eq!(bounded, plain, "the hits and the marks `get_str` leaves");
        assert!(
            plain.0 == 400 && plain.2 > plain.1.map(|set| set + 1),
            "each was counted and marked: {plain:?}"
        );
    }
}

#[derive(Clone, Debug)]
enum Op {
    Set { key: u8, length: usize, ttl_ms: Option<u64> },
    Del(u8),
    Read(u8),
    Wait(u64),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let key = 0u8..12;
    let length = prop_oneof![0..=MOST, MOST - 1..=MOST + 1, MOST..4 * MOST];
    let op = prop_oneof![
        4 => (key.clone(), length, prop::option::of(1u64..40))
            .prop_map(|(key, length, ttl_ms)| Op::Set { key, length, ttl_ms }),
        1 => key.clone().prop_map(Op::Del),
        8 => key.prop_map(Op::Read),
        1 => (1u64..20).prop_map(Op::Wait),
    ];
    prop::collection::vec(op, 1..120)
}

/// The keys that stand once the store has evicted half of its records.
fn survivors(ks: &mut Keyspace, policy: EvictionPolicy, now: Nanos) -> Vec<u8> {
    let live = ks.report().records_live_bytes;
    let limit_bytes = ks.used_bytes() - live / 2;
    ks.set_pressure(PressureConfig { limit_bytes, policy, samples: 5 });
    while ks.over_limit() {
        ks.free_for_write(now).expect("records to evict");
        ks.refresh_pressure();
    }
    (0..12).filter(|key| ks.db_mut(0).exists(&[*key], now)).collect()
}

proptest! {
    /// Beside a store that reads by `get_str` where the string is within the
    /// bound and not at all where it is over: the same answers, counts and
    /// frequencies, and the same records evicted after, so an `Over` leaves
    /// no trace and a `Text` leaves `get_str`'s.
    #[test]
    fn a_read_over_the_bound_leaves_no_trace(
        ops in ops(),
        policy in prop_oneof![Just(EvictionPolicy::AllKeysLru), Just(EvictionPolicy::AllKeysLfu)],
    ) {
        let (mut read, mut model) = (fresh(policy), fresh(policy));
        let mut lengths = std::collections::BTreeMap::new();
        let mut now = NOW;
        for op in ops {
            match op {
                Op::Set { key, length, ttl_ms } => {
                    let at = ttl_ms.map(|ms| Nanos(now.0 + ms * 1_000_000));
                    let expire = at.map_or(SetExpire::Clear, SetExpire::At);
                    for ks in [&mut read, &mut model] {
                        set(&mut ks.db_mut(0), &[key], &vec![key; length], expire, now);
                    }
                    lengths.insert(key, (length, at.unwrap_or(Nanos(u64::MAX))));
                }
                Op::Del(key) => {
                    for ks in [&mut read, &mut model] {
                        ks.db_mut(0).del(&[key], now);
                    }
                    lengths.remove(&key);
                }
                Op::Read(key) => {
                    let mut store = read.db_mut(0);
                    let answer = store.read_str(&[key], now, MOST);
                    let live = lengths.get(&key).filter(|(_, deadline)| now <= *deadline);
                    match live {
                        Some(&(length, _)) if length > MOST => {
                            prop_assert_eq!(answer, Ok(StrRead::Over(length)));
                        }
                        _ => {
                            let mut twin = model.db_mut(0);
                            let text = twin.get_str(&[key], now).expect("a string");
                            let want = text.map_or(StrRead::Miss, StrRead::Text);
                            prop_assert_eq!(answer, Ok(want));
                        }
                    }
                }
                Op::Wait(ms) => now = Nanos(now.0 + ms * 1_000_000),
            }
            prop_assert_eq!(
                format!("{:?}", read.db_mut(0).stats()),
                format!("{:?}", model.db_mut(0).stats())
            );
        }
        for key in 0..12 {
            let of = |ks: &mut Keyspace| ks.db_mut(0).object_freq(&[key], now);
            prop_assert_eq!(of(&mut read), of(&mut model), "key {}", key);
        }
        prop_assert_eq!(survivors(&mut read, policy, now), survivors(&mut model, policy, now));
    }
}
