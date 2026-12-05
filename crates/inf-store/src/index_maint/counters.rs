//! The maintenance counters an index and its store keep (ADR-0139 D8,
//! ADR-0223 D8).

#[cfg(feature = "doc")]
use crate::index_key::KeySkip;

/// Maintenance counters (ADR-0139 D8; skip vocabulary ADR-0074 D6).
/// Population: **cell** — one index on one store, or the store itself
/// for the death- and bracket-scoped events; the fold is the node.
/// Nothing skips, prunes, degrades or suppresses silently (L10).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IdxCounters {
    /// Sparse-index skips (missing path / type mismatch / null) — the
    /// DynamoDB *feature*, surfaced anyway.
    pub skipped_sparse: u64,
    pub skipped_inexact: u64,
    pub skipped_nan: u64,
    pub skipped_toolong: u64,
    pub maint_inserts: u64,
    pub maint_removes: u64,
    /// Brackets in which the static path-overlap prune skipped both
    /// evaluations for this index (§4.1 arithmetic made observable).
    pub maint_prunes: u64,
    pub degraded_trips: u64,
    /// Removals suppressed because another member of the ref's alias
    /// group holds the key (ADR-0139 D2 rule 2).
    pub alias_kept: u64,
    /// Enumerations that found at least one alias.
    pub alias_groups: u64,
    /// Scratch entries marked *held* — the alias marking's work. An
    /// equal run is marked once, so this is at most the entries the
    /// removals evaluated, however often a member repeats a value.
    pub alias_held_marks: u64,
    /// Deaths whose hash was in the open bracket's write set while their
    /// full key was not — the cases a hash-only coverage rule got wrong.
    pub cover_alias: u64,
    /// Documents overwritten by a value that is not a document whose hook
    /// ran: no open bracket covered the key (ADR-0139 A1, D4's overwrite
    /// row).
    pub cover_overwrite: u64,
    /// Enumerations that crossed a walk budget (`AliasWalk::Over`).
    pub alias_walk_over: u64,
    /// The longest probe chain an enumeration loaded, in control groups
    /// (a maximum, not a sum).
    pub alias_walk_groups_max: u64,
    /// Write-set keys that died at an eviction entry point inside their
    /// own bracket (ADR-0139 D4's forget).
    pub gate_forget: u64,
    /// Pruned brackets whose key died in the command body.
    pub prune_void: u64,
    /// Brackets whose scope ended with their mark still set: no commit ran,
    /// and the indexes they took part in closed (ADR-0139 A1.1).
    pub bracket_lost: u64,
    /// A gauge, not a count: indexes a lost bracket closed that no walk begun
    /// after the loss has ended yet (ADR-0139 A1.1's window).
    pub lost_rebuilding: u64,
    /// Brackets refused at `begin` because they met a closed index.
    pub window_refused: u64,
    /// Admits made on an indexed store (`prospect`, `admit_in_place`,
    /// `admit_move`): the placement's witness, since an exit before its
    /// write makes none (ADR-0223 D5).
    pub admit_calls: u64,
    /// Keys a commit-half found staged and not published: the stage
    /// dropped, the key evaluated from the store.
    pub staged_at_close: u64,
    /// Stages a second admit of the same key discarded before its own.
    pub stages_discarded: u64,
    /// Chunks the admits' reservations allocated (ADR-0139 D5): ≈ 0 a
    /// bracket in steady state, since a close keeps the chunk a pool needs.
    pub reserve_chunks: u64,
    /// Admits refused `Reserve` at their trees' reservation.
    pub reserve_refused: u64,
    /// Kept bits a walk's end took from the indexes it struck (ADR-0223
    /// D18).
    pub kept_struck: u64,
    /// Calls on an attach entry whose state their edge does not leave: a
    /// defect, counted in release builds, asserted in debug ones.
    pub attach_defects: u64,
    /// Insert halves a pruned index's count walked (ADR-0223 D15).
    pub prune_counted: u64,
    /// Admits step 4's measure refused (ADR-0223 D15, D14).
    pub meter_refused: u64,
}

impl IdxCounters {
    pub(crate) fn absorb(&mut self, other: &IdxCounters) {
        self.skipped_sparse += other.skipped_sparse;
        self.skipped_inexact += other.skipped_inexact;
        self.skipped_nan += other.skipped_nan;
        self.skipped_toolong += other.skipped_toolong;
        self.maint_inserts += other.maint_inserts;
        self.maint_removes += other.maint_removes;
        self.maint_prunes += other.maint_prunes;
        self.degraded_trips += other.degraded_trips;
        self.alias_kept += other.alias_kept;
        self.alias_groups += other.alias_groups;
        self.alias_held_marks += other.alias_held_marks;
        self.cover_alias += other.cover_alias;
        self.cover_overwrite += other.cover_overwrite;
        self.alias_walk_over += other.alias_walk_over;
        self.alias_walk_groups_max = self.alias_walk_groups_max.max(other.alias_walk_groups_max);
        self.gate_forget += other.gate_forget;
        self.prune_void += other.prune_void;
        self.bracket_lost += other.bracket_lost;
        self.lost_rebuilding += other.lost_rebuilding;
        self.window_refused += other.window_refused;
        self.admit_calls += other.admit_calls;
        self.staged_at_close += other.staged_at_close;
        self.stages_discarded += other.stages_discarded;
        self.reserve_chunks += other.reserve_chunks;
        self.reserve_refused += other.reserve_refused;
        self.kept_struck += other.kept_struck;
        self.attach_defects += other.attach_defects;
        self.prune_counted += other.prune_counted;
        self.meter_refused += other.meter_refused;
    }

    #[cfg(feature = "doc")]
    pub(super) fn note_walk(&mut self, groups: u32) {
        self.alias_walk_groups_max = self.alias_walk_groups_max.max(u64::from(groups));
    }

    #[cfg(feature = "doc")]
    pub(super) fn note_skip(&mut self, skip: KeySkip) {
        match skip {
            KeySkip::Sparse => self.skipped_sparse += 1,
            KeySkip::Inexact => self.skipped_inexact += 1,
            KeySkip::NotANumber => self.skipped_nan += 1,
            KeySkip::TooLong => self.skipped_toolong += 1,
        }
    }
}
