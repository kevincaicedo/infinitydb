//! The maintenance meters (ADR-0227 D15): one meter a document state a half,
//! what stopped an evaluation, the half's sums held against the bracket's
//! caps, and T's skip. The one place the crate's index maintenance starts an
//! `EntryMeter`.

use inf_doc::MatchValue;
use inf_doc::limits::PATH_WALK_ENTRIES_MAX;
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, eval};

use super::attach::Measured;
use super::{BRACKET_ENTRY_CAP, IdxMaintRefusal, StopCause};
use crate::index_key::{
    IndexKeyBuf, IndexKeySink, IndexKeyType, IndexScalar, KeySkip, index_key_encode,
};
use crate::limits::{BRACKET_KEY_BYTES_MAX, PRUNE_COUNT_BYTES_MAX, WALK_TICK_CHARGES_MAX};
use crate::store::StoreConfig;

/// What one store's maintenance measures under: B, the insert half's meter,
/// the bracket's two caps (ADR-0227 D15, D5) and a walk's units a tick (its
/// A1). Shipped, B is the store's namespace's path entry limit, 2²² where it
/// sets none (ADR-0244 D1); a test lowers each through
/// `CellStore::maint_limits_for_test`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MaintLimits {
    /// B: the entries an insert half may charge one state.
    pub insert_entries_max: u64,
    /// The entries a phase's sums may hold.
    pub entries_max: usize,
    /// The encoded key bytes a phase's sums may hold.
    pub key_bytes_max: usize,
    /// The walk units a tick spends walking this store.
    pub walk_tick_units: u64,
    /// A removal half's meter: the ceiling, 2²², whatever B is. Lowered by a
    /// test alone, where a holder's removal can stop (ADR-0227 D15's I-M).
    pub removal_entries_max: u64,
}

impl MaintLimits {
    /// The shipped limits.
    pub const SHIPPED: MaintLimits = MaintLimits {
        insert_entries_max: PATH_WALK_ENTRIES_MAX,
        entries_max: BRACKET_ENTRY_CAP,
        key_bytes_max: BRACKET_KEY_BYTES_MAX,
        walk_tick_units: WALK_TICK_CHARGES_MAX,
        removal_entries_max: PATH_WALK_ENTRIES_MAX,
    };

    /// The limits a store built from `cfg` measures under: B is its
    /// namespace's path entry limit (ADR-0227 D15 at ADR-0244 D1), the rest
    /// shipped. The one constructor of a shipped store's limits.
    pub(crate) fn of(cfg: &StoreConfig) -> MaintLimits {
        // The planted canary keeps the ceiling, so a namespace's limit
        // reaches its commands and not its maintenance.
        if cfg!(inf_canary_ns_limit_unmaintained) {
            return MaintLimits::SHIPPED;
        }
        let insert_entries_max = u64::from(cfg.doc_max_path_entries.get());
        MaintLimits { insert_entries_max, ..MaintLimits::SHIPPED }
    }

    /// T (ADR-0227 D15): an evaluation of b tape bytes charges at most 2b,
    /// yields at most b entries and encodes at most 8b key bytes, so n
    /// evaluations with n × b at most T can pass neither B nor a cap.
    pub(crate) const fn count_threshold(&self) -> CountThreshold {
        // Widening: both caps are `usize` of at most 2⁶⁴.
        let (entries, keys) = (self.entries_max as u64, self.key_bytes_max as u64 / 8);
        let caps = if entries < keys { entries } else { keys };
        let half_b = self.insert_entries_max / 2;
        CountThreshold(if half_b < caps { half_b } else { caps })
    }

    /// Whether a removal half starts below the ceiling: only a test's, where
    /// a holder's removal stop is reachable (ADR-0227 D15's I-M).
    pub(crate) fn removal_lowered(&self) -> bool {
        self.removal_entries_max < PATH_WALK_ENTRIES_MAX
    }
}

/// T's `n`: the indexes a half's plan measures.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlanLen(pub(crate) usize);

/// T's `b`: the plain canonical image's tape bytes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TapeBytes(pub(crate) usize);

/// The plant: a removal that keeps its row, every second of a converged
/// tree's, by the count of those it made. Never on a build without its cfg.
pub(crate) const fn skips_delete(converged: bool, removes: u64) -> bool {
    cfg!(inf_canary_maint_skips_delete) && converged && removes % 2 == 1
}

/// D15's T, read from the limits alone.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CountThreshold(u64);

const _: () = assert!(
    MaintLimits::SHIPPED.count_threshold().0 == PRUNE_COUNT_BYTES_MAX,
    "T at the shipped limits is its limits row"
);

/// Whether a half owes its counts (ADR-0227 D15's skip): `indexes` rows over
/// a state of `tape_bytes` plain canonical bytes pass T. Below it no row can
/// stop, so every count is passed over. No overflow: ≤ 64 rows of < 2³² B.
pub(crate) fn count_owed(
    PlanLen(indexes): PlanLen,
    TapeBytes(tape_bytes): TapeBytes,
    CountThreshold(threshold): CountThreshold,
) -> bool {
    // The plant: no count is ever owed.
    if cfg!(inf_canary_prune_uncounted) {
        return false;
    }
    // The plant: T four times too loose, so a count that can stop is skipped.
    let threshold = if cfg!(inf_canary_prune_threshold_loose) { threshold * 4 } else { threshold };
    // Widening: a plan has ≤ 64 rows and a document < 2³² bytes.
    (indexes as u64) * (tape_bytes as u64) > threshold
}

/// Why one state's evaluation under one index stopped (the stop table of
/// ADR-0227 D15, D17, D18): its own measure, or a shortage.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum EvalStop {
    /// The state's meter is spent; it stays spent for every index after.
    Meter,
    /// This index's matches pass the match cap.
    MatchCap,
    /// The half's summed entries pass the entry cap.
    EntrySum,
    /// The half's summed key bytes pass the key-bytes cap.
    KeySum,
    /// The bracket's scratch cannot grow.
    Scratch,
    /// A tree's node ids or heap chunks cannot hold the need.
    Ids,
    /// The allocator refused a tree's chunk or a table of them.
    Capacity,
}

impl EvalStop {
    /// D14's refusal for the stop.
    pub(crate) fn refusal(self) -> IdxMaintRefusal {
        match self {
            EvalStop::Meter | EvalStop::MatchCap | EvalStop::EntrySum | EvalStop::KeySum => {
                IdxMaintRefusal::EntryFlood
            }
            EvalStop::Scratch | EvalStop::Capacity => IdxMaintRefusal::ReserveMemory,
            EvalStop::Ids => IdxMaintRefusal::ReserveIds,
        }
    }

    /// The cause a park or a note carries: its own measure, or a shortage.
    pub(crate) fn cause(self) -> StopCause {
        match self {
            EvalStop::Meter | EvalStop::MatchCap | EvalStop::EntrySum | EvalStop::KeySum => {
                StopCause::OwnMeasure
            }
            EvalStop::Scratch | EvalStop::Ids | EvalStop::Capacity => StopCause::Shortage,
        }
    }
}

impl From<EvalError> for EvalStop {
    fn from(error: EvalError) -> EvalStop {
        match error {
            EvalError::TooManyMatches => EvalStop::MatchCap,
            EvalError::TooManyEntries => EvalStop::Meter,
        }
    }
}

/// One document state's meter in one half, across every index the half
/// measures it under (ADR-0227 D15). Moved by `&mut`, never cloned, so an
/// index after another goes on from what the earlier left; once refused it
/// stays spent.
pub(crate) struct StateMeter {
    meter: EntryMeter,
    /// What it started at.
    start: u64,
    spent: bool,
    /// The charges its evaluations took: a walk's units (ADR-0227 D20).
    charged: u64,
}

impl StateMeter {
    /// An insert half's (`prospect`): the namespace's B.
    pub(crate) fn insert(entries_max: u64) -> StateMeter {
        #[allow(clippy::disallowed_methods, reason = "meter: one a state (ADR-0227 D15)")]
        let meter = EntryMeter::with_limit(entries_max);
        StateMeter { meter, start: entries_max, spent: false, charged: 0 }
    }

    /// The in-place lane's and a tail's post-image: the ceiling, since the
    /// state's cost was admitted under what B was then.
    pub(crate) fn insert_unchanged() -> StateMeter {
        StateMeter::insert(PATH_WALK_ENTRIES_MAX)
    }

    /// A removal half's (step 1, a hook, an alias member, a commit-half
    /// evaluation): the ceiling, 2²², whatever B is (ADR-0227 D15).
    pub(crate) fn removal(limits: &MaintLimits) -> StateMeter {
        StateMeter::removal_after(limits, HoldersCharged::default())
    }

    /// Step 1's building pass: the ceiling less what the holders' pass
    /// charged the same state, so the two passes spend one meter.
    pub(crate) fn removal_after(
        limits: &MaintLimits,
        HoldersCharged(charged): HoldersCharged,
    ) -> StateMeter {
        let (start, charged) = (limits.removal_entries_max, u64::from(charged));
        debug_assert!(charged <= start, "a pass charges at most its meter");
        let left = start.saturating_sub(charged);
        #[allow(clippy::disallowed_methods, reason = "meter: one a state (ADR-0227 D15)")]
        let meter = EntryMeter::with_limit(left);
        StateMeter { meter, start: left, spent: false, charged: 0 }
    }

    /// One index's evaluation of the state: refused at once where an earlier
    /// one spent the meter, and spending it for every later one where it does.
    fn evaluate(
        &mut self,
        run: impl FnOnce(&mut EntryMeter) -> Result<(), EvalStop>,
    ) -> Result<(), EvalStop> {
        self.begin_evaluation()?;
        let left = self.meter.left();
        let ran = run(&mut self.meter);
        // A refused charge spends nothing, so the meter only falls.
        self.charged += left - self.meter.left();
        self.spent = ran == Err(EvalStop::Meter);
        ran
    }

    /// The charges every evaluation of the state took, a refused one's too.
    pub(crate) fn charged(&self) -> u64 {
        self.charged
    }

    /// What a removal pass charged, for the same key's next pass alone.
    pub(crate) fn holders_charged(&self) -> HoldersCharged {
        // In range: a removal meter charges at most its start, the ceiling 2²².
        HoldersCharged(self.charged as u32)
    }

    /// Where the meter stands before a kept index of a move's count, for its
    /// skip (ADR-0227 D15's move, rule 4).
    pub(crate) fn mark(&self) -> MeterMark {
        MeterMark { left: self.meter.left(), spent: self.spent }
    }

    /// Puts the meter back where `mark` stood: what was charged since stays
    /// in `charged`, the work done, so a count's charges stay bounded by B
    /// and one rewind a skip (ADR-0227 D15's move, rule 4).
    pub(crate) fn skip(&mut self, MeterMark { left, spent }: MeterMark) {
        #[allow(
            clippy::disallowed_methods,
            reason = "meter: a skip's rewind to its mark, the work kept, under the count's line \
                      (ADR-0227 D15)"
        )]
        let meter = EntryMeter::with_limit(left);
        (self.meter, self.spent) = (meter, spent);
    }

    /// The next index's evaluation of the same state. The plant: one meter
    /// an evaluation, so nothing bounds a state's walks together.
    fn begin_evaluation(&mut self) -> Result<(), EvalStop> {
        if cfg!(inf_canary_maint_meter_per_eval) {
            *self = StateMeter::insert(self.start);
        }
        // The plant: a spent meter charged again.
        if self.spent && !cfg!(inf_canary_spent_unlatched) {
            return Err(EvalStop::Meter);
        }
        Ok(())
    }

    /// The building index measures on what the holders left. The plants: it
    /// starts anew, so a state spends 2 × B; it is not measured at all.
    pub(crate) fn share_with_building(&mut self) {
        if cfg!(inf_canary_building_meter_restarts) {
            *self = StateMeter::insert(self.start);
        }
        if cfg!(inf_canary_commit_uncounts_building) {
            *self = StateMeter::insert_unchanged();
        }
    }
}

/// What step 1's holders' pass charged one key's removal meter, at most the
/// ceiling 2²²: taken whole by the same key's building pass, through
/// [`StateMeter::removal_after`], and read by nothing else. It was charged on
/// the ceiling, not at B, and a hook can end what it measured before step 4,
/// so a move's count walks the holders again instead (ADR-0227 D15's move).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HoldersCharged(u32);

/// A meter's place before a kept index of a move's count: its entries left
/// and whether it was spent. Neither `Copy` nor `Clone`: one skip takes it
/// (ADR-0227 D15's move, rule 4).
pub(crate) struct MeterMark {
    left: u64,
    spent: bool,
}

/// A phase's sums over every index its states are measured under, pushed or
/// counted: what the bracket's two caps hold (ADR-0227 D5, D15).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PhaseSums {
    pub(crate) entries: usize,
    pub(crate) key_bytes: usize,
}

impl PhaseSums {
    /// Takes one encoded key of `len` bytes, or stops past a cap.
    pub(crate) fn take(&mut self, len: usize, limits: &MaintLimits) -> Result<(), EvalStop> {
        if self.entries >= limits.entries_max {
            return Err(EvalStop::EntrySum);
        }
        if self.key_bytes + len > limits.key_bytes_max {
            return Err(EvalStop::KeySum);
        }
        self.entries += 1;
        self.key_bytes += len;
        Ok(())
    }
}

/// Whether an evaluation's sparse/inexact skips are this index's maintenance
/// events (counted) or a read on another's behalf (silent).
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum Skips {
    Counted,
    Silent,
}

/// Streams one document state's encoded keys under `index` through `sink`,
/// charged to the state's `meter`. A path that names one value is read by
/// the evaluator's own searches with no match set beside them; the rest go
/// through the evaluator.
pub(crate) fn eval_keys(
    index: &mut Measured<'_>,
    meter: &mut StateMeter,
    root: MatchValue<'_>,
    limits: &EvalLimits,
    key_buf: &mut IndexKeyBuf,
    skips: Skips,
    mut sink: impl FnMut(&[u8]) -> Result<(), EvalStop>,
) -> Result<(), EvalStop> {
    let (path, key_type, counters) = index.parts();
    meter.evaluate(|meter| {
        let mut take = |value: MatchValue<'_>, meter: &mut EntryMeter| {
            match match_key(key_type, value, key_buf, meter)? {
                Ok(()) => sink(key_buf.as_bytes())?,
                Err(skip) if skips == Skips::Counted => counters.note_skip(skip),
                Err(_) => {}
            }
            Ok(())
        };
        if let Some(single) = path.single() {
            return match single.read(root, meter)? {
                // The evaluator's order: the match is charged, then refused.
                Some(_) if limits.max_matches == 0 => Err(EvalStop::MatchCap),
                Some(value) => take(value, meter),
                None => Ok(()),
            };
        }
        let evaluation = eval(path.program(), root, limits, meter)?;
        evaluation.values().iter().try_for_each(|&value| take(value, meter))
    })
}

/// Walks a state under an index whose entries it does not push (ADR-0227
/// D15's count): its charges on the state's meter, its entries and key bytes
/// into `sums`, nothing kept.
pub(crate) fn count_keys(
    index: &mut Measured<'_>,
    meter: &mut StateMeter,
    root: MatchValue<'_>,
    limits: (&EvalLimits, &MaintLimits),
    key_buf: &mut IndexKeyBuf,
    sums: &mut PhaseSums,
) -> Result<(), EvalStop> {
    index.counters().prune_counted += 1;
    let (eval_limits, caps) = limits;
    eval_keys(index, meter, root, eval_limits, key_buf, Skips::Silent, |encoded| {
        // The plant: a counted index's key bytes leave the sum.
        let len = if cfg!(inf_canary_count_key_bytes_unsummed) { 0 } else { encoded.len() };
        sums.take(len, caps)
    })
}

/// A matched value's key, a string's text charged to `meter` (containers are
/// never indexable: sparse semantics).
pub(crate) fn match_key(
    key_type: IndexKeyType,
    value: MatchValue<'_>,
    out: &mut IndexKeyBuf,
    meter: &mut EntryMeter,
) -> Result<Result<(), KeySkip>, EvalError> {
    let scalar = match value {
        MatchValue::Null => IndexScalar::Null,
        MatchValue::Bool(b) => IndexScalar::Bool(b),
        MatchValue::I64(v) => IndexScalar::I64(v),
        MatchValue::F64(f) => IndexScalar::F64(f),
        MatchValue::Str(text) => {
            return text.text_into(&mut IndexKeySink::new(key_type, out), meter);
        }
        MatchValue::Obj(_) | MatchValue::Arr(_) => return Ok(Err(KeySkip::Sparse)),
    };
    Ok(index_key_encode(key_type, scalar, out))
}

#[cfg(test)]
mod tests {
    use super::{
        CountThreshold, EvalStop, MaintLimits, PRUNE_COUNT_BYTES_MAX, PlanLen, StateMeter,
        TapeBytes, count_owed,
    };

    /// A stop on the meter is the state's: the next index is refused at once,
    /// unevaluated. A cap's stop is the index's own and spends nothing.
    #[test]
    fn a_spent_meter_stays_spent() {
        let mut meter = StateMeter::insert(8);
        assert_eq!(meter.evaluate(|_| Err(EvalStop::Meter)), Err(EvalStop::Meter));
        let mut ran = false;
        let next = meter.evaluate(|_| {
            ran = true;
            Ok(())
        });
        assert!(!ran && next == Err(EvalStop::Meter), "a spent meter charged again: {next:?}");
        let mut capped = StateMeter::insert(8);
        assert_eq!(capped.evaluate(|_| Err(EvalStop::EntrySum)), Err(EvalStop::EntrySum));
        assert_eq!(capped.evaluate(|_| Ok(())), Ok(()), "a cap's stop spends no meter");
    }

    #[test]
    fn t_is_the_entry_cap_at_the_shipped_limits_and_halves_a_lowered_b() {
        assert_eq!(MaintLimits::SHIPPED.count_threshold(), CountThreshold(PRUNE_COUNT_BYTES_MAX));
        assert_eq!(PRUNE_COUNT_BYTES_MAX, 65_536);
        let lowered = MaintLimits {
            insert_entries_max: 1_024,
            entries_max: 1_024,
            key_bytes_max: 8_192,
            ..MaintLimits::SHIPPED
        };
        assert_eq!(lowered.count_threshold(), CountThreshold(512));
        let keys = MaintLimits { key_bytes_max: 800, ..lowered };
        assert_eq!(keys.count_threshold(), CountThreshold(100), "the key-bytes cap over 8");
    }

    #[test]
    fn a_count_is_owed_past_t_alone() {
        let t = CountThreshold(65_536);
        assert!(!count_owed(PlanLen(4), TapeBytes(16_384), t), "at T exactly nothing can stop");
        assert!(count_owed(PlanLen(4), TapeBytes(16_385), t));
        assert!(!count_owed(PlanLen(0), TapeBytes(usize::MAX >> 32), t));
        assert!(
            count_owed(PlanLen(64), TapeBytes(u32::MAX as usize), t),
            "no overflow at the widest"
        );
    }
}
