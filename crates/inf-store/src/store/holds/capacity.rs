//! An open's capacity test at its producer cell (ADR-0229 D9): one
//! decision of the Prepared, its clauses read-only and decided before any
//! act, then the acts in order. A refused open takes no record, hold or own
//! bytes, returns no hold and ends no stream.
//!
//! - Clause 2, the count clause: a record is free, or the stale order's
//!   head is stalled.
//! - Clause 3, the reference clause, for n references: holds + n ≤ L, or
//!   the stalled prefix's references cover the excess.
//! - Clause 4, the retained clause, for own bytes: they fit the cap after
//!   every Queued version and the stalled Held ones.
//!
//! Clause 1, every other refusal the op can meet, is the caller's and runs
//! first. The acts: the count clause's victim ends; the record is taken;
//! the reference clause's owners end, the stalest first, each drained
//! before the next; the capture takes its holds; the own bytes are charged
//! and the reader's cap rule frees Queued, then stalled versions.

use super::{
    Body, CellHolds, CellLend, Entry, EntryId, EntryState, OpenBody, Own, OwnerId, OwnerMark,
    StaleOrder, StreamKind, StreamOwner, entry, table_mut,
};
use crate::limits::REPLY_HOLD_REFERENCES_MAX;
use crate::store::ArenaKind;
use inf_foundation::bounded::SlabReserved;

use super::retained;
#[cfg(feature = "test-support")]
use super::{EffectOwner, RetainedEffect};

/// What an open asks of its producer cell's table.
#[derive(Clone, Copy, Debug)]
pub struct OpenAsk<'k> {
    /// A [`StreamKind::Snapshot`] takes its one hold from the reserve
    /// outside L, so the reference clause never refuses it.
    pub kind: StreamKind,
    /// The live bodies its capture takes, one a naming of a key: n, at
    /// most 1,024, each from [`crate::StoreMut::open_body`] in this
    /// Prepared, so a hold names the body's version and no other.
    pub versions: &'k [OpenBody],
    /// The bytes the read will own (a cold value, a copy), zero for none.
    pub own_bytes: u64,
}

/// The clause that refused an open. Each is the one line, `-TRYAGAIN
/// reply capacity in use`, sent where `StreamReady` would be; a retry is
/// admitted when a holder ends or stalls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// S records in use and no read stream stalled, or the pass spent its
    /// FABRIC-IN budget; every open where no table exists.
    Count,
    /// Past L, and stalled streams' references do not cover the excess.
    Reference,
    /// Its own bytes do not fit after Queued and stalled versions.
    Retained,
}

/// One clause's refusals (ADR-0249 D9): how many, and the longest stretch of
/// them on the stall clock. A stretch opens at a refusal where none stands
/// and ends when an open passes the clause asking at least the least it
/// refused, so opens the clause admits beside a wider one it keeps refusing
/// end nothing. Read by no rule. This module alone writes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refusals {
    count: u64,
    stretch: Option<Stretch>,
    worst_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stretch {
    first_ms: u64,
    least: u64,
}

impl Refusals {
    /// The refusals over the cell's life.
    #[must_use]
    pub fn count(self) -> u64 {
        self.count
    }

    /// The most a stretch lasted, from its first refusal to its last: 0 for a
    /// lone one, and still while nobody asks. Past the stalled threshold a
    /// cap refused for longer than a stalled reader can hold it.
    #[must_use]
    pub fn stall_ms_max(self) -> u64 {
        self.worst_ms
    }

    fn refused(&mut self, asked: u64, stall_ms: u64) {
        self.count += 1;
        let stretch = self.stretch.get_or_insert(Stretch { first_ms: stall_ms, least: asked });
        stretch.least = stretch.least.min(asked);
        self.worst_ms = self.worst_ms.max(stall_ms - stretch.first_ms);
    }

    fn passed(&mut self, asked: u64) {
        // The plant: an admission ends nothing.
        if cfg!(inf_canary_reply_refusal_stretch_kept) {
            return;
        }
        self.stretch = self.stretch.filter(|stretch| asked < stretch.least);
    }
}

/// Which cap ended a stream in another stream's Prepared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndCause {
    /// The count clause's victim, the stalled head.
    Count,
    /// An owner the reference clause took holds of.
    Reference,
}

/// A stream a cap ended in an open's Prepared: its holds are returned, its
/// own bytes freed and its record free. Its producer frees the slot the
/// record's index names and sends nothing: its consumer learns by the
/// generation at its next step (ADR-0229 D9, a cap's end).
#[derive(Debug, PartialEq, Eq)]
pub struct Ended {
    owner: OwnerId,
    pub cause: EndCause,
}

impl Ended {
    /// The ended record's slot, the producer slot to free.
    #[must_use]
    pub fn index(&self) -> u32 {
        self.owner.index()
    }

    /// Whether `owner`, a slot's handle, is the stream that ended.
    #[must_use]
    pub fn names(&self, owner: &StreamOwner) -> bool {
        owner.id() == self.owner
    }
}

impl CellHolds {
    /// Clause 2: a free record, the stalled head as its victim, or the
    /// refusal, which is every open's where no table exists.
    fn count_decides(&self) -> Result<Option<OwnerId>, Refused> {
        // The plant: the test removed, so open S + 1 meets the slab's bound.
        if cfg!(inf_canary_reply_stream_open_past_cap) {
            return Ok(None);
        }
        match self.count_clause() {
            super::CountClause::Free => Ok(None),
            // The plant: the release removed, so an open at S is refused
            // over a stalled head.
            super::CountClause::Victim(_)
                if cfg!(inf_canary_reply_stream_open_refused_over_victim) =>
            {
                Err(Refused::Count)
            }
            super::CountClause::Victim(head) => Ok(Some(head.id())),
            super::CountClause::Refused => Err(Refused::Count),
        }
    }

    /// The references an open takes: n, or none for a snapshot's reserve
    /// hold.
    fn references_asked(ask: &OpenAsk<'_>) -> u32 {
        if ask.kind == StreamKind::Snapshot
            && !cfg!(inf_canary_reply_stream_snapshot_takes_reference)
        {
            return 0;
        }
        u32::try_from(ask.versions.len()).unwrap_or(u32::MAX)
    }

    /// Clause 3: holds + n ≤ L on one add and one compare; past it the
    /// stalled prefix is walked from the head, summing references (a
    /// stream with none is passed), until the excess is covered. Writes
    /// nothing; the head, when it is the count clause's victim, is summed
    /// once.
    fn references_fit(&self, n: u32) -> bool {
        let excess = (self.references + n).saturating_sub(REPLY_HOLD_REFERENCES_MAX);
        if excess == 0 {
            return true;
        }
        // The plant: the walk removed, so the capture is refused at L over
        // a stalled holder.
        if cfg!(inf_canary_reply_stream_reference_refused_over_stalled) {
            return false;
        }
        let Some(table) = &self.table else {
            return false;
        };
        let threshold = !cfg!(inf_canary_reply_stream_reference_victim_live);
        let mut covered = 0u32;
        let mut at = table.order.head();
        while let Some(here) = at
            && table.order.stalled_at(here, threshold)
        {
            covered += table.order.references_at(here);
            if covered >= excess {
                return true;
            }
            at = table.order.next(here);
        }
        // The plant: the refusal dropped, so the capture passes L.
        cfg!(inf_canary_reply_stream_reference_refusal_admits)
    }

    /// Whether the entry at `at`, Held, is room for a reader's step: no
    /// `Asked` holder and its stamp the threshold old, in a drained pass.
    pub(super) fn retained_stalled(&self, at: EntryId) -> bool {
        let Some(table) = &self.table else {
            return false;
        };
        let it = entry(&table.entries, at);
        let asked_read = !cfg!(inf_canary_reply_stream_asked_is_room);
        table.order.entry_stalled(it.fresh_ms, it.asked, asked_read)
    }

    /// Clause 4: the own bytes' charge fits the cap after every Queued
    /// version is freed and the stalled Held ones revoked, the least fresh
    /// first, passing an entry an `Asked` stream holds. Writes nothing.
    fn own_bytes_fit(&self, own_bytes: u64) -> bool {
        // The plant: the clause removed (and the act's rule unrestricted).
        if own_bytes == 0 || cfg!(inf_canary_reply_stream_open_revokes_live) {
            return true;
        }
        let charge = Self::charge(own_bytes);
        let over = (self.retained_charge_bytes + charge).saturating_sub(self.retained_cap_bytes);
        if over == 0 {
            return true;
        }
        // The plant: the clause's sum removed, so the read is refused over
        // stalled versions.
        if cfg!(inf_canary_reply_stream_own_refused_over_stalled) {
            return false;
        }
        let Some(table) = &self.table else {
            return false;
        };
        let mut room = 0u64;
        let mut at = table.queue.head;
        while let Some(here) = at {
            let it = entry(&table.entries, here);
            room += it.charge_bytes;
            if room >= over {
                return true;
            }
            at = it.next;
        }
        let mut at = table.held.head;
        while let Some(here) = at {
            let it = entry(&table.entries, here);
            // The Held order is by stamp: past the first one under the
            // threshold every later one is fresher.
            if !table.order.entry_stalled(it.fresh_ms, 0, false) {
                break;
            }
            if self.retained_stalled(here) {
                room += it.charge_bytes;
                if room >= over {
                    return true;
                }
            }
            at = it.next;
        }
        false
    }

    /// The reader's cap rule's next victim: the oldest Queued version, else
    /// the least fresh stalled Held one (the plant: any Held one).
    fn reader_victim(&self) -> Option<EntryId> {
        let table = self.table.as_ref()?;
        if let Some(queued) = table.queue.head {
            return Some(queued);
        }
        let unrestricted = cfg!(inf_canary_reply_stream_open_revokes_live);
        let mut at = table.held.head;
        while let Some(here) = at {
            if unrestricted || self.retained_stalled(here) {
                return Some(here);
            }
            at = entry(&table.entries, here).next;
        }
        None
    }

    /// Counts an open's clauses, in the order they decide: those it passed,
    /// then the one that refused it, each by what the open asked of it.
    fn count_clauses(&mut self, ask: &OpenAsk<'_>, refused: Option<Refused>) {
        self.counts.opens_decided += 1;
        let stall_ms = self.stall_ms();
        let own_bytes = if ask.own_bytes == 0 { 0 } else { Self::charge(ask.own_bytes) };
        let clauses = [
            (Refused::Count, &mut self.counts.opens_refused, 1),
            (
                Refused::Reference,
                &mut self.counts.captures_refused,
                u64::from(Self::references_asked(ask)),
            ),
            (Refused::Retained, &mut self.counts.own_bytes_refused, own_bytes),
        ];
        for (clause, refusals, asked) in clauses {
            if refused == Some(clause) {
                refusals.refused(asked, stall_ms);
                return;
            }
            refusals.passed(asked);
        }
    }
}

impl CellLend<'_> {
    /// An open's capacity test, then its acts, in its producer's Prepared
    /// (ADR-0229 D9). `ended` hears of each stream a cap ended, after its
    /// record is free, so its producer frees the slot.
    pub(crate) fn open(
        &mut self,
        own: &mut Own<'_>,
        ask: &OpenAsk<'_>,
        ended: &mut impl FnMut(Ended),
    ) -> Result<StreamOwner, Refused> {
        let decided = self.decide(ask, ended);
        self.holds.count_clauses(ask, decided.err());
        let victim = match decided {
            Ok(victim) => victim,
            Err(refused) => {
                self.refused_takes_for_plant(ask, refused);
                retained!(
                    self.holds,
                    RetainedEffect::Refused {
                        clause: refused,
                        references: CellHolds::references_asked(ask),
                        own_bytes: ask.own_bytes,
                    }
                );
                return Err(refused);
            }
        };
        if let Some(head) = victim {
            self.end_capped(head, EndCause::Count, ended);
        }
        let owner = table_mut(&mut self.holds.table)
            .order
            .open(ask.kind)
            .expect("the count clause found a record free or ended its head");
        let snapshot = ask.kind == StreamKind::Snapshot;
        debug_assert!(!snapshot || ask.versions.len() == 1, "a snapshot holds one version");
        if !snapshot {
            let n = CellHolds::references_asked(ask);
            self.end_reference_owners(n, Some(owner.id()), ended);
        }
        // `admit` precedes the open's own `alloc` and its links.
        retained!(
            self.holds,
            RetainedEffect::Opened {
                owner: EffectOwner::of(owner.id()),
                kind: ask.kind,
                store: own.key.store,
                instance: own.key.instance.get(),
            }
        );
        for body in ask.versions {
            self.holds.capture(&owner, body.version(), body.log_key, snapshot);
        }
        if ask.own_bytes > 0 {
            self.charge_own(own, &owner, ask.own_bytes);
        }
        Ok(owner)
    }

    /// The three clauses, read-only, in order: the count clause's victim,
    /// or the refusal. Each plant here acts before a later clause decides.
    fn decide(
        &mut self,
        ask: &OpenAsk<'_>,
        ended: &mut impl FnMut(Ended),
    ) -> Result<Option<OwnerId>, Refused> {
        let mut victim = self.holds.count_decides()?;
        // The plant: the count clause's end before the reference clause.
        if cfg!(inf_canary_reply_stream_count_acts_before_reference)
            && let Some(head) = victim.take()
        {
            self.end_capped(head, EndCause::Count, ended);
        }
        let n = CellHolds::references_asked(ask);
        if !self.holds.references_fit(n) {
            // The plant: the returns before the clause's sum.
            if cfg!(inf_canary_reply_stream_refused_capture_returns) {
                self.end_reference_owners(n, None, ended);
            }
            return Err(Refused::Reference);
        }
        // The plant: the count clause's end before the retained clause.
        if cfg!(inf_canary_reply_stream_count_acts_before_retained)
            && let Some(head) = victim.take()
        {
            self.end_capped(head, EndCause::Count, ended);
        }
        if !self.holds.own_bytes_fit(ask.own_bytes) {
            return Err(Refused::Retained);
        }
        Ok(victim)
    }

    /// The plants of a refused open that takes: its capture moved before the
    /// count or the reference clause, or its charge before the retained one,
    /// and left behind by the refusal. A refused open has no record, so the
    /// holds go on the head's list.
    fn refused_takes_for_plant(&mut self, ask: &OpenAsk<'_>, clause: Refused) {
        let captures = match clause {
            Refused::Count => cfg!(inf_canary_reply_stream_refused_open_captures),
            Refused::Reference => cfg!(inf_canary_reply_stream_reference_refusal_keeps_hold),
            Refused::Retained => false,
        };
        let head = self.holds.table.as_ref().and_then(|table| table.order.head());
        if let Some(head) = head.filter(|_| captures) {
            let owner = StaleOrder::handle(head);
            for body in ask.versions {
                self.holds.capture(&owner, body.version(), body.log_key, false);
            }
        }
        if clause == Refused::Retained && cfg!(inf_canary_reply_stream_refused_own_charges) {
            self.holds.retained_charge_bytes += CellHolds::charge(ask.own_bytes);
        }
    }

    /// The reference clause's acts: from the order's head, each stalled
    /// owner that holds a reference ends, the stalest first, each drained
    /// before the next, until the n references fit. The opener, at the
    /// tail, is never reached by a stalled walk.
    fn end_reference_owners(
        &mut self,
        n: u32,
        opener: Option<OwnerId>,
        ended: &mut impl FnMut(Ended),
    ) {
        let threshold = !cfg!(inf_canary_reply_stream_reference_victim_live);
        let mut at = table_mut(&mut self.holds.table).order.head();
        while self.holds.references + n > REPLY_HOLD_REFERENCES_MAX {
            let order = &table_mut(&mut self.holds.table).order;
            let Some(here) = at.filter(|&here| order.stalled_at(here, threshold)) else {
                break;
            };
            if Some(here) == opener {
                break;
            }
            at = order.next(here);
            if order.references_at(here) == 0 {
                continue;
            }
            table_mut(&mut self.holds.table).order.set_mark(here, OwnerMark::Revoked);
            retained!(self.holds, RetainedEffect::Revoked { owner: EffectOwner::of(here) });
            // The plant: the end removed, so the owner keeps its record and
            // slot after its holds return.
            if cfg!(inf_canary_reply_stream_capped_keeps_slot) {
                let mut victim = StaleOrder::handle(here);
                self.return_only(&mut victim);
                continue;
            }
            self.end_capped(here, EndCause::Reference, ended);
        }
    }

    /// A cap's end of the stream at `at`, in another stream's Prepared: its
    /// one `end`, then its producer is told.
    fn end_capped(&mut self, at: OwnerId, cause: EndCause, ended: &mut impl FnMut(Ended)) {
        // The `Ended` that `end_stream` pushes names this cap.
        #[cfg(feature = "test-support")]
        {
            self.holds.effects.capped = Some(cause);
        }
        self.holds.end_stream(StaleOrder::handle(at));
        let counts = &mut self.holds.counts;
        match cause {
            EndCause::Count => counts.count_releases += 1,
            EndCause::Reference => counts.reference_releases += 1,
        }
        counts.streams_capped += 1;
        ended(Ended { owner: at, cause });
    }

    /// The plant's half end: the holds return and the record stays.
    fn return_only(&mut self, victim: &mut StreamOwner) {
        #[cfg(feature = "test-support")]
        self.holds.push_returns(victim);
        let table = table_mut(&mut self.holds.table);
        let references = table.order.references_at(victim.id());
        let settled = table.return_holds(victim);
        self.holds.holds_live -= settled;
        self.holds.references -= references;
    }

    /// The own bytes are charged (ADR-0229 D9 rule 3): one entry, Held,
    /// named by the owner record, at the stall clock; then the reader's cap
    /// rule frees Queued versions, then stalled Held ones, each where it
    /// lies, until the account is at its cap. The retained clause found
    /// that room.
    fn charge_own(&mut self, own: &mut Own<'_>, owner: &StreamOwner, bytes: u64) {
        retained!(
            self.holds,
            RetainedEffect::OwnCharged { owner: EffectOwner::of(owner.id()), bytes }
        );
        let charge = CellHolds::charge(bytes);
        let seq = self.holds.next_retire;
        self.holds.next_retire += 1;
        let table = table_mut(&mut self.holds.table);
        let fresh = Entry {
            key: own.key.version(ArenaKind::Record, 0),
            holds: 0,
            asked: 0,
            state: EntryState::Held,
            body: Some(Body::Own(owner.id())),
            charge_bytes: charge,
            fresh_ms: table.order.stall_ms(),
            retire_seq: seq,
            prev: None,
            next: None,
        };
        let at = match table.entries.reserve() {
            SlabReserved::Slot(slot) => Some(slot.publish(fresh)),
            SlabReserved::Full | SlabReserved::Exhausted => None,
        };
        let at = at.expect("an own-bytes charge finds a free hold entry");
        table.held.insert_ordered(&mut table.entries, at);
        table.order.set_own(owner.id(), Some(at));
        self.holds.retained_charge_bytes += charge;
        self.holds.retained_high_water_bytes =
            self.holds.retained_high_water_bytes.max(self.holds.retained_charge_bytes);
        while self.holds.retained_charge_bytes > self.holds.retained_cap_bytes {
            let Some(victim) = self.holds.reader_victim() else {
                debug_assert!(false, "the retained clause found the room");
                break;
            };
            let (key, body, _) = self.holds.take_retained(victim);
            self.free_where_it_lies(Some(&mut *own), key, body);
        }
    }
}

#[cfg(test)]
mod tests {
    // The capacity test's clauses and acts (ADR-0229 D9), each read against
    // a schedule worked out by hand from the rule: the test's own stall
    // clock, its own log of opens, pulls and marks, no model.

    use inf_foundation::CellId;
    use inf_foundation::bounded::CapCensus;
    use inf_foundation::time::Nanos;

    use super::{EndCause, Ended, OpenAsk, Refusals, Refused};
    use crate::limits::{
        REPLY_HOLD_REFERENCES_MAX as L, REPLY_RETAINED_BYTES_MAX,
        REPLY_RETAINED_CHARGE_BYTES_MIN as MIN,
    };
    use crate::store::{
        CellHolds, CountedAs, Lent, OpenBody, Pulled, SetOptions, StoreConfig, StreamKind,
        StreamLimits, StreamOwner,
    };
    use crate::{Keyspace, KeyspaceSeed};

    const NOW: Nanos = Nanos(1);
    const DB: Lent = Lent::Db(0);
    const WIDE: usize = 1_024;
    /// The streams that hold L references, 1,024 each at most, and one more. L follows from what a
    /// hold occupies, so a store built without documents has a larger L and more of them.
    const FILLED: u32 = L.div_ceil(WIDE as u32) + 1;

    /// A cell of `streams_max` records, its retained cap `cap_bytes`.
    fn cell(streams_max: u32, cap_bytes: u64) -> Keyspace {
        let census = CapCensus::new(CellId(0)).0;
        let limits = StreamLimits { streams_max, stalled_ms: 10_000, pause_ms: 1_000 };
        let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() };
        let mut ks = seed.build(&census, Some(limits)).expect("a keyspace with its hold table");
        ks.db_mut(0).lend.holds.retained_cap_bytes = cap_bytes;
        ks
    }

    fn holds(ks: &mut Keyspace) -> &mut CellHolds {
        &mut *ks.db_mut(0).lend.holds
    }

    fn set(ks: &mut Keyspace, key: &[u8], len: usize) {
        let mut store = ks.lend(DB).expect("db 0");
        store.set(key, &vec![b'v'; len], SetOptions::default(), NOW).expect("set");
    }

    /// `count` keys stored under `prefix`.
    fn stored(ks: &mut Keyspace, prefix: &str, count: usize) -> Vec<Vec<u8>> {
        let keys: Vec<Vec<u8>> = (0..count).map(|i| format!("{prefix}{i}").into_bytes()).collect();
        for key in &keys {
            set(ks, key, 8);
        }
        keys
    }

    fn versions(ks: &mut Keyspace, keys: &[Vec<u8>]) -> Vec<OpenBody> {
        let mut store = ks.lend(DB).expect("db 0");
        let mut body =
            |key: &Vec<u8>| store.open_body(key, NOW, CountedAs::KeyRead).expect("stored");
        keys.iter().map(&mut body).collect()
    }

    /// An open of `kind` capturing `versions`, with the streams a cap ended.
    fn open_ask(
        ks: &mut Keyspace,
        kind: StreamKind,
        versions: &[OpenBody],
        own_bytes: u64,
    ) -> (Result<StreamOwner, Refused>, Vec<Ended>) {
        let ask = OpenAsk { kind, versions, own_bytes };
        let mut ended = Vec::new();
        let opened = ks.lend(DB).expect("db 0").open_stream(&ask, &mut |end| ended.push(end));
        (opened, ended)
    }

    /// A read of `keys` that owns `own_bytes`.
    fn open(
        ks: &mut Keyspace,
        keys: &[Vec<u8>],
        own_bytes: u64,
    ) -> (Result<StreamOwner, Refused>, Vec<Ended>) {
        let versions = versions(ks, keys);
        open_ask(ks, StreamKind::Read, &versions, own_bytes)
    }

    fn admitted(ks: &mut Keyspace, keys: &[Vec<u8>], own_bytes: u64) -> StreamOwner {
        let (opened, ended) = open(ks, keys, own_bytes);
        assert!(ended.is_empty(), "an open with room ends no stream");
        opened.expect("an open with room")
    }

    /// Reads that hold L references at t = 0: one of 1,024 keys a stream,
    /// the last of the rest, fewer than 1,024. The keys past L are left
    /// unheld for the test's own opens.
    fn hold_l(ks: &mut Keyspace, extra: usize) -> (Vec<StreamOwner>, Vec<Vec<u8>>) {
        let l = L as usize;
        assert!(l % WIDE > 1, "the last holder is narrow: L is no multiple of 1,024");
        let keys = stored(ks, "k", l + extra);
        let holders = keys[..l].chunks(WIDE).map(|chunk| admitted(ks, chunk, 0)).collect();
        assert_eq!(holds(ks).references(), L);
        (holders, keys[l..].to_vec())
    }

    fn at(ks: &mut Keyspace, ms: u64) {
        holds(ks).run_to_ms(ms);
    }

    /// Past L, a capture ends stalled holders alone, the stalest first: at
    /// 9,999 ms of a holder's last served step it is refused and takes,
    /// returns and ends nothing; at 10,000 ms the stalest holder ends in
    /// its Prepared, record free, and the capture takes its holds.
    #[test]
    fn a_capture_past_l_ends_a_stalled_holder_and_never_a_live_one() {
        let mut ks = cell(16, REPLY_RETAINED_BYTES_MAX);
        let (holders, free) = hold_l(&mut ks, WIDE);
        let opened = u32::try_from(holders.len()).expect("a few");
        at(&mut ks, 9_999);
        let (refused, ended) = open(&mut ks, &free, 0);
        assert_eq!(refused, Err(Refused::Reference), "refused over live holders");
        assert!(ended.is_empty(), "a refused capture ends no stream");
        assert_eq!(holds(&mut ks).references(), L, "a refused capture returns no hold");
        at(&mut ks, 10_000);
        let (opened_now, ended) = open(&mut ks, &free, 0);
        let _reader = opened_now.expect("admitted over the stalled holder");
        assert_eq!(holds(&mut ks).stream_records().0, opened, "the victim's record is free");
        assert_eq!(ended.len(), 1, "the stalest holder alone ends");
        assert!(ended[0].names(&holders[0]), "the stalest holder alone ends");
        assert_eq!(ended[0].cause, EndCause::Reference);
        assert_eq!(holds(&mut ks).references(), L, "its references made the room");
        let counts = holds(&mut ks).counts();
        assert_eq!((counts.captures_refused.count(), counts.reference_releases), (1, 1));
        assert_eq!(counts.streams_capped, 1);
    }

    /// A stalled holder of fewer references than a capture's excess is no
    /// room: the capture is refused and the holder keeps its holds and its
    /// record.
    #[test]
    fn a_capture_past_l_is_refused_when_stalled_holders_cover_too_little() {
        // S past 1,024: a capture the clause wrongly admits finds hold
        // records in the reserve, so the oracle reads the references.
        let mut ks = cell(2 * WIDE as u32, REPLY_RETAINED_BYTES_MAX);
        let (holders, free) = hold_l(&mut ks, WIDE);
        let (narrow, wide) = holders.split_last().expect("holders");
        at(&mut ks, 5_000);
        for holder in wide {
            assert_eq!(ks.pull(DB, holder), Pulled::Sources);
        }
        at(&mut ks, 10_000);
        let (refused, ended) = open(&mut ks, &free, 0);
        let references = holds(&mut ks).references();
        assert!(references <= L, "a capture never passes L: {references}");
        assert!(references >= L, "a refused capture returns no hold: {references}");
        assert_eq!(refused, Err(Refused::Reference), "the stalled holder covers too little");
        assert!(ended.is_empty(), "a refused capture returns nothing and ends no stream");
        assert_eq!(ks.pull(DB, narrow), Pulled::Sources, "the stalled holder keeps its holds");
    }

    /// An open of `keys` and `own_bytes` that `clause` refuses, and what the
    /// cell holds after it: no record, no hold and no byte more.
    fn refused_takes_nothing(ks: &mut Keyspace, keys: &[Vec<u8>], own_bytes: u64, clause: Refused) {
        let records = holds(ks).stream_records().0;
        let (held, references) = (holds(ks).hold_records().0, holds(ks).references());
        let charged = holds(ks).retained_charge_bytes();
        let (refused, ended) = open(ks, keys, own_bytes);
        assert_eq!(refused, Err(clause), "engagement: that clause refuses it");
        assert!(ended.is_empty(), "{clause:?}: a refused open ends no stream");
        assert_eq!(holds(ks).stream_records().0, records, "{clause:?}: a refused open's record");
        let holds_now = (holds(ks).hold_records().0, holds(ks).references());
        assert_eq!(holds_now, (held, references), "{clause:?}: a refused open's holds");
        assert_eq!(
            holds(ks).retained_charge_bytes(),
            charged,
            "{clause:?}: a refused open's own bytes"
        );
    }

    /// A refused open takes nothing, whichever clause refuses it: at S
    /// records with none stalled no hold of its, at L references no hold
    /// either, and over the retained cap no charge of its own bytes.
    #[test]
    fn a_refused_open_takes_nothing() {
        let mut ks = cell(2, REPLY_RETAINED_BYTES_MAX);
        let keys = stored(&mut ks, "k", 3);
        let _live = [admitted(&mut ks, &keys[..1], 0), admitted(&mut ks, &keys[1..2], 0)];
        refused_takes_nothing(&mut ks, &keys[2..], 0, Refused::Count);

        // S past 1,024: a hold the clause's refusal leaves behind finds its
        // record, so the oracle reads it.
        let mut ks = cell(2 * WIDE as u32, REPLY_RETAINED_BYTES_MAX);
        let (_live, free) = hold_l(&mut ks, WIDE);
        refused_takes_nothing(&mut ks, &free, 0, Refused::Reference);

        let mut ks = cell(16, 2 * MIN);
        let _live = admitted(&mut ks, &[], 2 * MIN);
        refused_takes_nothing(&mut ks, &[], MIN, Refused::Retained);
    }

    /// The count clause's victim ends only once every clause has decided:
    /// an open the reference or the retained clause refuses ends no stream,
    /// and an open all three admit ends the stalled head and takes its
    /// record.
    #[test]
    fn the_count_clause_acts_only_once_every_clause_decided() {
        let mut ks = cell(FILLED, 2 * MIN);
        let l = L as usize;
        let keys = stored(&mut ks, "k", l + 2);
        let head = admitted(&mut ks, &keys[..1], 0);
        let rest: Vec<StreamOwner> =
            keys[1..l].chunks(WIDE).map(|chunk| admitted(&mut ks, chunk, 0)).collect();
        assert_eq!(holds(&mut ks).stream_records(), (FILLED, FILLED), "S records in use");
        at(&mut ks, 5_000);
        for holder in &rest {
            assert_eq!(ks.pull(DB, holder), Pulled::Sources);
        }
        at(&mut ks, 10_000);
        let (refused, ended) = open(&mut ks, &keys[l..], 0);
        assert!(ended.is_empty(), "a refusal by the reference clause ends no stream");
        let reason = "the stalled head passes the count clause; one reference covers not two";
        assert_eq!(refused, Err(Refused::Reference), "{reason}");
        let (refused, ended) = open(&mut ks, &[], 3 * MIN);
        assert!(ended.is_empty(), "a refusal by the retained clause ends no stream");
        assert_eq!(refused, Err(Refused::Retained), "own bytes past the cap");
        let (opened, ended) = open(&mut ks, &[], 0);
        let _opener = opened.expect("admitted over the stalled head");
        assert_eq!(ended.len(), 1, "the stalled head ends");
        assert!(ended[0].names(&head), "the stalled head ends");
        assert_eq!(ended[0].cause, EndCause::Count);
        assert_eq!(holds(&mut ks).stream_records(), (FILLED, FILLED), "the opener took its record");
        let counts = holds(&mut ks).counts();
        let refused = [counts.opens_refused, counts.captures_refused, counts.own_bytes_refused];
        assert_eq!(refused.map(Refusals::count), [0, 1, 1]);
        assert_eq!(counts.count_releases, 1);
        let decided = rest.len() as u64 + 4;
        assert_eq!(counts.opens_decided, decided, "one an open, admitted or refused");
    }

    /// A reader's step takes Queued and stalled versions alone: own bytes
    /// past the cap are refused while the Held versions' readers pulled
    /// within 10 s, and a version an `Asked` stream holds is no room however
    /// old its stamp.
    #[test]
    fn the_retained_clause_takes_stalled_versions_alone() {
        let mut ks = cell(16, 2 * MIN);
        let keys = stored(&mut ks, "v", 2);
        let asked = admitted(&mut ks, &keys[..1], 0);
        let stalled = admitted(&mut ks, &keys[1..], 0);
        holds(&mut ks).stream_asked(&asked);
        set(&mut ks, &keys[0], 9);
        set(&mut ks, &keys[1], 9);
        assert_eq!(holds(&mut ks).retained_charge_bytes(), 2 * MIN, "both versions Held");
        at(&mut ks, 9_999);
        let (refused, _) = open(&mut ks, &[], MIN);
        assert_eq!(refused, Err(Refused::Retained), "refused while live readers hold the cap");
        at(&mut ks, 10_000);
        let (opened, _) = open(&mut ks, &[], MIN);
        let owner = opened.expect("admitted over the stalled version");
        assert_eq!(ks.pull(DB, &asked), Pulled::Sources, "an Asked holder keeps its version");
        assert_eq!(ks.pull(DB, &stalled), Pulled::Released, "the stalled version is revoked");
        assert_eq!(holds(&mut ks).retained_charge_bytes(), 2 * MIN);
        holds(&mut ks).end_stream(owner);
        assert_eq!(holds(&mut ks).retained_charge_bytes(), MIN, "own bytes leave at the end");
    }

    /// A Keep is a served step at every clause of an open (ADR-0249 D9): it
    /// reads the sources, relinks its stream and stamps each entry it holds,
    /// so the retained clause takes the version of the stream not kept, and
    /// the count clause ends that stream; a lost source it answers `Released`.
    #[test]
    fn a_kept_stream_is_stalled_at_no_clause() {
        let mut ks = cell(16, 2 * MIN);
        let keys = stored(&mut ks, "v", 2);
        let kept = admitted(&mut ks, &keys[..1], 0);
        let stalled = admitted(&mut ks, &keys[1..], 0);
        set(&mut ks, &keys[0], 9);
        set(&mut ks, &keys[1], 9);
        assert_eq!(holds(&mut ks).retained_charge_bytes(), 2 * MIN, "both versions Held");
        at(&mut ks, 5_000);
        holds(&mut ks).stream_asked(&kept);
        assert_eq!(ks.keep(DB, &kept), Pulled::Sources);
        at(&mut ks, 10_000);
        let (opened, _) = open(&mut ks, &[], MIN);
        let _owner = opened.expect("admitted over the stalled version");
        assert_eq!(ks.pull(DB, &kept), Pulled::Sources, "a kept stream keeps its version");
        assert_eq!(ks.keep(DB, &stalled), Pulled::Released, "a Keep learns the loss");

        let mut ks = cell(2, REPLY_RETAINED_BYTES_MAX);
        let (kept, stalled) = (admitted(&mut ks, &[], 0), admitted(&mut ks, &[], 0));
        at(&mut ks, 5_000);
        assert_eq!(ks.keep(DB, &kept), Pulled::Sources);
        at(&mut ks, 9_999);
        assert_eq!(open(&mut ks, &[], 0).0, Err(Refused::Count), "neither is stalled");
        at(&mut ks, 10_000);
        let (opened, ended) = open(&mut ks, &[], 0);
        let _owner = opened.expect("admitted over the stalled stream");
        assert_eq!(ended.len(), 1);
        assert!(ended[0].names(&stalled), "the count's victim is the stream not kept");
        assert_eq!(ks.keep(DB, &kept), Pulled::Sources);
    }

    /// The three clauses' stretches: the count's, the reference's, the
    /// retained's.
    fn stretches(ks: &mut Keyspace) -> [u64; 3] {
        let counts = holds(ks).counts();
        [counts.opens_refused, counts.captures_refused, counts.own_bytes_refused]
            .map(Refusals::stall_ms_max)
    }

    /// A clause's refusals are one stretch until it admits what it refused:
    /// the stretch reads from its first refusal to its last, nothing while
    /// nobody asks, and a refusal after the admission opens another.
    #[test]
    fn an_admission_ends_a_clauses_stretch_of_refusals() {
        let mut ks = cell(1, REPLY_RETAINED_BYTES_MAX);
        let first = admitted(&mut ks, &[], 0);
        let refuse = |ks: &mut Keyspace, ms| {
            at(ks, ms);
            assert_eq!(open(ks, &[], 0).0, Err(Refused::Count), "{ms} ms: the one record is held");
        };
        refuse(&mut ks, 0);
        assert_eq!(stretches(&mut ks), [0, 0, 0], "a lone refusal");
        refuse(&mut ks, 9_999);
        assert_eq!(stretches(&mut ks), [9_999, 0, 0]);
        at(&mut ks, 10_000);
        assert_eq!(stretches(&mut ks), [9_999, 0, 0], "still while nobody asks");
        let (second, ended) = open(&mut ks, &[], 0);
        let second = second.expect("admitted over the stalled stream");
        assert!(ended[0].names(&first));
        at(&mut ks, 25_000);
        assert_eq!(ks.pull(DB, &second), Pulled::Sources);
        refuse(&mut ks, 30_000);
        assert_eq!(stretches(&mut ks), [9_999, 0, 0], "the admission at 10,000 ended the first");
        refuse(&mut ks, 34_999);
        assert_eq!(stretches(&mut ks), [9_999, 0, 0], "a shorter stretch");
        assert_eq!(holds(&mut ks).counts().opens_refused.count(), 4);
    }

    /// An open that passes the reference clause asking less than the least it
    /// refused ends no stretch, for that admission is no answer to the wider
    /// one; an open that asks as much ends it, whichever later clause refuses
    /// it. An open the clause refuses says nothing of the clauses behind it.
    #[test]
    fn a_narrower_admission_ends_no_stretch_of_captures() {
        let mut ks = cell(16, MIN);
        let (mut holders, free) = hold_l(&mut ks, WIDE);
        let refuse = |ks: &mut Keyspace, ms, n: usize| {
            at(ks, ms);
            let refused = open(ks, &free[..n], 0).0;
            assert_eq!(refused, Err(Refused::Reference), "{ms} ms: {n} references past L");
        };
        let first = holders.remove(0);
        holds(&mut ks).end_stream(first);
        let _four_short = admitted(&mut ks, &free[..WIDE - 4], 0);
        let singles = |ks: &mut Keyspace, n: usize| {
            (0..n).map(|_| admitted(ks, &free[..1], 0)).collect::<Vec<_>>()
        };
        let mut narrow = singles(&mut ks, 3);
        assert_eq!(holds(&mut ks).references(), L - 1);
        refuse(&mut ks, 0, 8);
        refuse(&mut ks, 1_000, 3);
        narrow.extend(singles(&mut ks, 1));
        refuse(&mut ks, 5_000, 8);
        assert_eq!(
            stretches(&mut ks),
            [0, 5_000, 0],
            "one reference admitted beside three refused"
        );
        narrow.into_iter().for_each(|one| holds(&mut ks).end_stream(one));
        let (refused, _) = open(&mut ks, &free[..3], 2 * MIN);
        assert_eq!(refused, Err(Refused::Retained), "three references pass; the bytes do not");
        let _narrow = singles(&mut ks, 4);
        refuse(&mut ks, 9_000, 3);
        assert_eq!(stretches(&mut ks), [0, 5_000, 0], "the open that passed three ended the first");
        let (refused, _) = open(&mut ks, &free[..2], 2 * MIN);
        assert_eq!(refused, Err(Refused::Reference), "the bytes are not decided");
        at(&mut ks, 9_500);
        assert_eq!(open(&mut ks, &[], 2 * MIN).0, Err(Refused::Retained));
        assert_eq!(stretches(&mut ks), [0, 5_000, 4_500], "the bytes were refused since 5,000");
    }

    /// A snapshot's hold is from the reserve, so its admission past L ends no
    /// stretch of captures refused there.
    #[test]
    fn a_snapshot_ends_no_stretch_of_captures() {
        let mut ks = cell(16, REPLY_RETAINED_BYTES_MAX);
        let (_holders, free) = hold_l(&mut ks, 1);
        assert_eq!(open(&mut ks, &free, 0).0, Err(Refused::Reference));
        let version = versions(&mut ks, &free);
        let (snapshot, _) = open_ask(&mut ks, StreamKind::Snapshot, &version, 0);
        let _snapshot = snapshot.expect("a snapshot's hold is from the reserve");
        at(&mut ks, 4_000);
        assert_eq!(open(&mut ks, &free, 0).0, Err(Refused::Reference));
        assert_eq!(stretches(&mut ks), [0, 4_000, 0]);
    }

    /// The retained clause's amount is the charge: own bytes under the least
    /// charge ask as much as it, and an open that owns none asks nothing.
    #[test]
    fn own_bytes_end_a_stretch_by_their_charge() {
        let mut ks = cell(16, 2 * MIN);
        let holder = admitted(&mut ks, &[], MIN + 1);
        let refuse = |ks: &mut Keyspace, ms, own_bytes| {
            at(ks, ms);
            assert_eq!(open(ks, &[], own_bytes).0, Err(Refused::Retained), "{ms} ms");
        };
        refuse(&mut ks, 0, MIN);
        let _owns_none = admitted(&mut ks, &[], 0);
        refuse(&mut ks, 3_000, MIN);
        assert_eq!(stretches(&mut ks), [0, 0, 3_000], "an open that owns nothing ends nothing");
        holds(&mut ks).end_stream(holder);
        let small = admitted(&mut ks, &[], 1);
        let _second = admitted(&mut ks, &[], 1);
        refuse(&mut ks, 9_000, MIN);
        assert_eq!(stretches(&mut ks), [0, 0, 3_000], "one byte is charged as the least charge");
        holds(&mut ks).end_stream(small);
    }

    /// FABRIC-IN's mark counts one a hold, so a key named twice is counted
    /// twice, and the serve takes both off.
    #[test]
    fn a_key_named_twice_is_counted_twice_by_the_mark() {
        let mut ks = cell(16, REPLY_RETAINED_BYTES_MAX);
        let keys = stored(&mut ks, "k", 1);
        let twice = versions(&mut ks, &[keys[0].clone(), keys[0].clone()]);
        let (opened, _) = open_ask(&mut ks, StreamKind::Read, &twice, 0);
        let owner = opened.expect("room");
        holds(&mut ks).stream_asked(&owner);
        assert_eq!(
            holds(&mut ks).asked_of(twice[0].version()),
            Some(2),
            "a key named twice is counted twice"
        );
        assert_eq!(ks.pull(DB, &owner), Pulled::Sources);
        assert_eq!(
            holds(&mut ks).asked_of(twice[0].version()),
            Some(0),
            "the serve takes both off"
        );
    }

    /// A write row's snapshot takes its hold from the reserve outside L: at
    /// L held by live reads, it is admitted and takes no reference.
    #[test]
    fn a_snapshot_takes_its_hold_from_the_reserve() {
        let mut ks = cell(16, REPLY_RETAINED_BYTES_MAX);
        let (_holders, free) = hold_l(&mut ks, 1);
        let version = versions(&mut ks, &free);
        let (opened, _) = open_ask(&mut ks, StreamKind::Snapshot, &version, 0);
        let _snapshot = opened.expect("a snapshot's hold is from the reserve");
        assert_eq!(holds(&mut ks).references(), L, "a reserve hold is no reference");
        assert_eq!(holds(&mut ks).hold_records().0, L + 1);
    }

    /// A write row's snapshot read is a read stream on the stale order: once
    /// stalled it is the count clause's victim like any read. Its one hold is
    /// from the reserve, so ending it frees no reference: a capture past L
    /// with the snapshot the only stalled stream is refused and ends nothing.
    #[test]
    fn a_stalled_snapshot_is_the_count_clauses_victim_and_frees_no_reference() {
        let mut ks = cell(FILLED, REPLY_RETAINED_BYTES_MAX);
        let source = stored(&mut ks, "s", 1);
        let version = versions(&mut ks, &source);
        let (opened, _) = open_ask(&mut ks, StreamKind::Snapshot, &version, 0);
        let snapshot = opened.expect("a snapshot at an empty table");
        at(&mut ks, 5_000);
        let (holders, free) = hold_l(&mut ks, 1);
        assert_eq!(holds(&mut ks).stream_records(), (FILLED, FILLED), "S records in use");
        at(&mut ks, 10_000);
        let (refused, ended) = open(&mut ks, &free, 0);
        assert!(ended.is_empty(), "a refused capture ends no stream");
        let reason = "the stalled snapshot passes the count clause; its reserve hold is no room";
        assert_eq!(refused, Err(Refused::Reference), "{reason}");
        let (opened, ended) = open(&mut ks, &[], 0);
        let _opener = opened.expect("admitted over the stalled snapshot");
        assert_eq!(ended.len(), 1, "the stalled snapshot alone ends");
        assert!(ended[0].names(&snapshot), "the stalled snapshot is the count clause's victim");
        assert_eq!(ended[0].cause, EndCause::Count);
        assert_eq!(holds(&mut ks).hold_records().0, L, "its reserve hold returned");
        for holder in &holders {
            assert_eq!(ks.pull(DB, holder), Pulled::Sources, "every live holder keeps its holds");
        }
    }

    /// A writer's cap rule revokes own bytes as any version, live or not:
    /// their entry is free in that step, counted as a live revocation, and
    /// the stream reads `Released` at its next step.
    #[test]
    fn revoked_own_bytes_leave_no_entry() {
        let mut ks = cell(16, 2 * MIN);
        let owner = admitted(&mut ks, &[], MIN);
        let keys = stored(&mut ks, "v", 2);
        at(&mut ks, 5);
        let reader = admitted(&mut ks, &keys, 0);
        set(&mut ks, &keys[0], 9);
        assert_eq!(holds(&mut ks).entries().0, 3, "own bytes, a Held and a live version");
        set(&mut ks, &keys[1], 9);
        assert_eq!(holds(&mut ks).entries().0, 2, "the revoked own bytes' entry is free");
        assert_eq!(holds(&mut ks).retained_charge_bytes(), 2 * MIN);
        assert_eq!(holds(&mut ks).counts().retained_live_revokes, 1, "own bytes pulled at 0");
        assert_eq!(ks.pull(DB, &owner), Pulled::Released, "its own bytes were revoked");
        assert_eq!(ks.pull(DB, &reader), Pulled::Sources);
        holds(&mut ks).end_stream(owner);
        holds(&mut ks).end_stream(reader);
        assert_eq!(holds(&mut ks).entries().0, 2, "both versions Queued");
    }
}
