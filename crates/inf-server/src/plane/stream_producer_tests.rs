//! The producer's identities (ADR-0229 D4 as A1 reads it): each test drives the table through the
//! hold table's real owner records and reads the state before against after, the `ident` machine's
//! judgement of a move.

use std::panic::{AssertUnwindSafe, catch_unwind};

use inf_foundation::CellId;
use inf_foundation::bounded::CapCensus;
use inf_store::{Ended, StaleOrder, StreamKind, StreamLimits, StreamOwner};

use super::{OwnerGeneration, ProducerStreams, STREAM_OPENS_MAX, STREAM_SLOT_BITS};

const S: u32 = 4;

const LIMITS: StreamLimits = StreamLimits { streams_max: S, stalled_ms: 10_000, pause_ms: 1_000 };

/// A producer of S slots beside an order of S owner records.
fn producer() -> (ProducerStreams<u32>, StaleOrder) {
    let (census, _mark) = CapCensus::new(CellId(0));
    let order = StaleOrder::new(LIMITS, &census).expect("S records");
    (ProducerStreams::new(S).expect("S slots"), order)
}

/// The hold table's count clause as the capacity test: a free record, else
/// refused (no stream here is ever stalled).
fn take(order: &mut StaleOrder) -> impl FnOnce(&mut dyn FnMut(Ended)) -> Result<StreamOwner, ()> {
    |_ended| order.open(StreamKind::Read).ok_or(())
}

fn open(streams: &mut ProducerStreams<u32>, order: &mut StaleOrder) -> OwnerGeneration {
    streams.open(take(order), 7, &mut |_, _| {}).expect("a record is free")
}

fn end(streams: &mut ProducerStreams<u32>, order: &mut StaleOrder, generation: OwnerGeneration) {
    let (owner, _) = streams.end(generation).expect("a live stream ends");
    order.end(owner);
}

fn word_of(count: u64, index: u64) -> OwnerGeneration {
    let word = (count << STREAM_SLOT_BITS) | index;
    OwnerGeneration::named(core::num::NonZeroU64::new(word).expect("nonzero"))
}

#[test]
fn an_identity_is_the_counter_over_its_slot() {
    let (mut streams, mut order) = producer();
    let first = open(&mut streams, &mut order);
    let second = open(&mut streams, &mut order);
    assert_eq!(first, word_of(1, 0), "the first open: count 1 over slot 0");
    assert_eq!(second, word_of(2, 1), "the second: count 2 over slot 1");
    let slot = streams.step(second).expect("its own word finds its slot");
    assert_eq!(slot.sequence(), 0, "a stream's first step is sequence 0");
    assert_eq!(slot.source, 7);
    assert_eq!(streams.in_use(), (2, S));
    assert_eq!(streams.opened(), 2);
}

/// I28, the `ident` machine's `never_aliases` (plant `generation_wraps`):
/// a slot reused under a counter that rises answers a spent word `Stale`,
/// and at the counter's end the cell stops rather than mint a word again.
#[test]
fn a_spent_identity_never_names_its_slots_next_occupant() {
    let (mut streams, mut order) = producer();
    let spent = open(&mut streams, &mut order);
    end(&mut streams, &mut order, spent);
    let next = open(&mut streams, &mut order);
    assert_eq!(next.index(), spent.index(), "engagement: the slot is reused");
    assert!(streams.step(spent).is_none(), "a spent word answers Stale beside its slot's occupant");
    end(&mut streams, &mut order, next);
    streams.set_opened_for_test(STREAM_OPENS_MAX);
    let at_end = catch_unwind(AssertUnwindSafe(|| {
        let generation = open(&mut streams, &mut order);
        (generation, streams.step(spent).is_some())
    }));
    assert!(at_end.is_err(), "the open at the counter's end stops, never mints: {at_end:?}");
}

/// I29, `ident.stops_before_effects` (plant `exhaustion_after_effects`):
/// the open that finds the counter at its end takes no record.
#[test]
fn the_open_at_the_counters_end_stops_before_its_capacity_test() {
    let (mut streams, mut order) = producer();
    streams.set_opened_for_test(STREAM_OPENS_MAX - 1);
    let last = open(&mut streams, &mut order);
    assert_eq!(last, word_of(STREAM_OPENS_MAX, 0), "the counter's last open mints");
    end(&mut streams, &mut order, last);
    let stopped = catch_unwind(AssertUnwindSafe(|| open(&mut streams, &mut order)));
    assert!(stopped.is_err(), "the open at the counter's end stops the cell");
    assert_eq!(order.records().0, 0, "owner records in use at the stop: none");
    assert_eq!(streams.in_use().0, 0, "slots in use at the stop: none");
    assert_eq!(streams.opened(), STREAM_OPENS_MAX, "the counter did not move");
}

/// I30, `ident.unknown_is_stale` (plant `index_unchecked`): a step whose
/// index is S, or the field's largest, answers `Stale` and moves nothing.
#[test]
fn a_step_of_index_s_or_past_answers_stale() {
    let (mut streams, mut order) = producer();
    let live = open(&mut streams, &mut order);
    for index in [u64::from(S), (1 << STREAM_SLOT_BITS) - 1] {
        let answer = catch_unwind(AssertUnwindSafe(|| streams.step(word_of(1, index)).is_none()));
        assert!(matches!(answer, Ok(true)), "a step of index {index} answers Stale: {answer:?}");
    }
    assert!(streams.step(live).is_some(), "the live stream is unchanged");
    assert_eq!(streams.in_use(), (1, S));
}

/// I34 (canary `ident_refused_spends`): S + 1 opens at the count cap, none
/// stalled; the one refused moves no counter.
#[test]
fn an_open_refused_at_the_count_cap_moves_no_counter() {
    let (mut streams, mut order) = producer();
    for _ in 0..S {
        open(&mut streams, &mut order);
    }
    let before = streams.opened();
    let refused = streams.open(take(&mut order), 7, &mut |_, _| {});
    assert_eq!(refused, Err(()), "engagement: the open at S is refused");
    assert_eq!(streams.opened(), before, "a refused open spends no identity");
    assert_eq!(streams.in_use(), (S, S));
}

/// The count cap's end frees its victim's slot in the opener's Prepared (ADR-0249 D9): S slots are
/// in use after open S + 1, and the victim's word answers `Stale`.
#[cfg(feature = "doc")]
#[test]
fn an_open_over_a_stalled_head_leaves_s_slots_in_use() {
    use inf_foundation::time::Nanos;
    use inf_store::{FabricIn, Keyspace, KeyspaceSeed, Lent, OpenAsk, Refused, StoreConfig};

    let (census, _mark) = CapCensus::new(CellId(0));
    let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() };
    let mut ks = seed.build(&census, Some(LIMITS)).expect("a keyspace with its hold table");
    let mut streams = ProducerStreams::new(S).expect("S slots");
    let mut capped = Vec::new();
    let mut open = |ks: &mut Keyspace, streams: &mut ProducerStreams<u32>| {
        let ask = OpenAsk { kind: StreamKind::Read, versions: &[], own_bytes: 0 };
        let mut store = ks.lend(Lent::Db(0)).expect("db 0");
        let test = |mut ended: &mut dyn FnMut(Ended)| store.open_stream(&ask, &mut ended);
        streams.open(test, 7, &mut |generation, _| capped.push(generation))
    };
    let opened: Vec<OwnerGeneration> =
        (0..S).map(|_| open(&mut ks, &mut streams).expect("a record is free")).collect();
    assert_eq!(open(&mut ks, &mut streams), Err(Refused::Count), "engagement: none is stalled");
    for second in 0..=10 {
        ks.reply_pass(Nanos::from_secs(second), FabricIn::Drained);
    }
    let last = open(&mut ks, &mut streams).expect("admitted over the stalled head");
    assert_eq!(streams.streams_in_use(), S, "the slots in use after open S + 1");
    assert_eq!(capped, opened[..1], "the head alone ended");
    assert!(streams.step(opened[0]).is_none(), "the victim's word answers Stale");
    assert!(streams.step(last).is_some(), "the opener has its slot");
}

#[test]
fn a_table_of_no_slots_or_past_the_records_is_refused() {
    use inf_foundation::bounded::CapError;
    assert!(matches!(ProducerStreams::<()>::new(0), Err(CapError::Layout)));
    let past = inf_store::REPLY_STREAM_OWNERS_MAX + 1;
    assert!(matches!(ProducerStreams::<()>::new(past), Err(CapError::Layout)));
}
