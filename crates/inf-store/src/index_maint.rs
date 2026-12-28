//! At-mutation index maintenance (M4.5-S04; contract ADR-0072 D3/D5/D6/D7,
//! mechanics ADR-0227): the per-store **attach block** — every live index
//! on this store's namespace with its decoded program and its tree — plus
//! the bracket that makes index updates atomic with the mutation from
//! every observer's view (single-threaded cell, L1).
//!
//! The bracket (ADR-0227's table 1, ordering load-bearing): the write
//! set and the participating set are noted, the pre-image is evaluated
//! into per-store scratch and the `new` side's scratch is reserved → a
//! document funnel's admit stages its post-image and makes each tree its
//! inserts reach own what they can draw → the mutation applies (and stages)
//! → entry diff (deduplicated `(typed key, pk ref)` pairs) → tree ops, drawn
//! from what the trees own → the reservation closes. A bracket ends only in
//! its commit-half; there is no abort.
//!
//! **Identity (ADR-0227 D2).** The pk ref is the store's keyed hash of
//! the full key, so two keys can share one, and two such documents with
//! an equal indexed value share one tree entry. An entry is therefore a
//! fact about the ref's whole *alias group*: it is removed only after a
//! complete, bounded enumeration of the group (`index_alias`) found no
//! other member that holds the key. The tree's `remove` takes the
//! enumeration's view as a witness.
//!
//! **Coverage (ADR-0227 D4).** Record deaths run the death hook at the
//! death site — the last moment the dying document's values are
//! readable — unless the bracket's diff owns them. That is decided once,
//! from the entry point and the **full key**: an eviction entry point is
//! never covered (and makes the bracket forget what `old` claimed for a
//! write-set key); any other death is covered iff its full key is in the
//! write set and no index is pruned. The hook is `doc`-gated throughout:
//! a slim build compiles it out entirely (it refuses index-bearing
//! catalogs, ADR-0216 D11.5).

#[cfg(feature = "doc")]
use crate::index_key::KeySkip;

/// The maintenance rules this binary keeps its trees under: `1` = group
/// identity and coverage by entry point and full key (ADR-0227 D11); `2` =
/// a boot takes out the rows of the documents that died in it, so a tree
/// written under `1` can hold such rows since an earlier boot (ADR-0250 D7).
/// A sidecar written under any other value is discarded and rebuilt. Bump it
/// whenever a rules change alters the set a converged tree holds; the field
/// is three bits (`IdxSidecarRules`).
pub const IDX_MAINT_RULES_VERSION: u8 = 2;
/// [`IDX_MAINT_RULES_VERSION`] as the sidecar carries it — the store
/// hands this to the checkpoint writer and compares it at load.
pub const IDX_MAINT_RULES: inf_log::IdxSidecarRules =
    match inf_log::IdxSidecarRules::new(IDX_MAINT_RULES_VERSION) {
        Some(rules) => rules,
        None => panic!("the maintenance-rules version outgrew the sidecar's three bits"),
    };

pub use crate::limits::BRACKET_ENTRY_CAP;

/// Retained bracket scratch per store (ADR-0227 D10): a
/// pathological wildcard document grows the scratch to its match set —
/// up to [`BRACKET_ENTRY_CAP`] entries of up to `ORDERED_KEY_MAX` bytes
/// per phase — and the store must not keep paying for it in RSS. Past
/// these bounds the buffers shrink back when the bracket (or death
/// hook) closes; the retained scratch is attributed in
/// `doc_scratch_bytes` either way (L5). Encoded-key bytes per buffer.
pub const SCRATCH_RETAIN_BYTES: usize = 64 << 10;
/// Entries per scratch set past which the set shrinks back.
pub const SCRATCH_RETAIN_ENTRIES: usize = 4096;
/// Write sets up to this many keys are scanned linearly per death;
/// wider ones are sorted by hash at bracket open and binary-searched
/// (the crossover measured between 64 and 256 keys).
#[cfg(feature = "doc")]
const WRITE_SET_LINEAR_MAX: usize = 64;

mod bracket;
#[cfg(feature = "doc")]
pub use bracket::IndexBracket;
pub use bracket::{
    IdxMaintRefusal, IndexReplay, RebuildRecheck, RebuildRequest, RebuildStart, RebuildUnapplied,
};

/// Maintenance counters (ADR-0227 D8; skip vocabulary ADR-0074 D6).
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
    /// group holds the key (ADR-0227 D2 rule 2).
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
    /// ran: no open bracket covered the key (ADR-0227 D4's overwrite
    /// row).
    pub cover_overwrite: u64,
    /// Enumerations that crossed a walk budget (`AliasWalk::Over`).
    pub alias_walk_over: u64,
    /// Reads that met an entry whose alias group holds no record of its
    /// key, closing the index on this cell (`idx_stale_read`, ADR-0215 D5).
    pub stale_reads: u64,
    /// Reads whose alias walk passed each limit: groups, re-hashes and
    /// members (`alias_over_reads`, ADR-0215 D5). The index stays open.
    pub alias_over_reads_groups: u64,
    pub alias_over_reads_rehashes: u64,
    pub alias_over_reads_members: u64,
    /// The longest probe chain an enumeration loaded, in control groups
    /// (a maximum, not a sum).
    pub alias_walk_groups_max: u64,
    /// Write-set keys that died at an eviction entry point inside their
    /// own bracket (ADR-0227 D4's forget).
    pub gate_forget: u64,
    /// Pruned brackets whose key died in the command body.
    pub prune_void: u64,
    /// Brackets whose scope ended with their mark still set: no commit ran,
    /// and the indexes they took part in closed (ADR-0227 D13).
    pub bracket_lost: u64,
    /// A gauge, not a count: indexes a lost bracket closed that no walk begun
    /// after the loss has ended yet (ADR-0227 D13's window).
    pub lost_rebuilding: u64,
    /// Brackets refused at `begin` because they met a closed index.
    pub window_refused: u64,
    /// Admits made on an indexed store (`prospect`, `admit_in_place`,
    /// `admit_move`): the placement's witness, since an exit before its
    /// write makes none (ADR-0227 D5).
    pub admit_calls: u64,
    /// Keys a commit-half found staged and not published: the stage
    /// dropped, the key evaluated from the store.
    pub staged_at_close: u64,
    /// Stages a second admit of the same key discarded before its own.
    pub stages_discarded: u64,
    /// Chunks the admits' reservations allocated (ADR-0227 D5): ≈ 0 a
    /// bracket in steady state, since a close keeps the chunk a pool needs.
    pub reserve_chunks: u64,
    /// Brackets whose commit-half ran on an open bracket: the denominator of
    /// chunks a bracket (`reserve_chunks` over it), counted once a commit.
    pub bracket_commits: u64,
    /// Admits refused `Reserve` at their trees' reservation.
    pub reserve_refused: u64,
    /// Settles the planted admit tax ran (`inf_canary_admit_tax`): its
    /// reachability, which reads 0 in every other build, where it is absent.
    #[cfg(inf_canary_admit_tax)]
    pub admit_taxed: u64,
    /// Trees an admit's share skipped (ADR-0227 D5's skip): tier 1's need
    /// fit what the tree owned free, so nothing was taken and the close
    /// gives nothing back. A refused admit's skips count. Not rendered.
    pub reserve_skipped: u64,
    /// Kept bits a walk's end took from the indexes it struck (ADR-0227
    /// D18).
    pub kept_struck: u64,
    /// Calls on an attach entry whose state their edge does not leave: a
    /// defect, counted in release builds, asserted in debug ones.
    pub attach_defects: u64,
    /// Insert halves a pruned index's count walked (ADR-0227 D15).
    pub prune_counted: u64,
    /// Admits step 4's measure refused (ADR-0227 D15, D14).
    pub meter_refused: u64,
    /// Admits refused on the live lane, whatever the cause: the meter, the
    /// bound's flood, the held scratch's growth or a tree's reservation
    /// (ADR-0227 D8). A replay refuses none, though its reservation's stops
    /// count in `reserve_refused`: on the live lane, `meter_refused` and the
    /// live share of `reserve_refused` are its parts by cause.
    pub prospect_refused: u64,
    /// Holders a spent removal meter stopped, at step 1, a hook, an alias
    /// member or a commit-half evaluation (ADR-0227 D15): 0 on every cell
    /// unless a test lowered the removal start, since every stored state
    /// fits its holders (I-M).
    pub meter_removal_degraded: u64,
    /// Walks a loss parked that this cell's tick queued again at their
    /// generation (ADR-0216 D5).
    pub cell_restarts: u64,
    /// Rebuilds asked of the node: a loss on a `Ready` replica, a degrade of
    /// a converged tree (ADR-0216 D6).
    pub rebuild_requests: u64,
    /// The cell's own rebuild programs started (ADR-0216 D6).
    pub rebuild_attempts: u64,
    /// Those a validate leg or the writer refused: the request asked again
    /// after its cell's retry delay.
    pub rebuild_request_refused: u64,
    /// Those that found their request moved, under the ticket or at the
    /// send, and ended with nothing sent.
    pub rebuild_request_overtaken: u64,
    /// Copies a stop mark of their generation parked (ADR-0227 D21 rule 1).
    /// A copy whose bit is set is never read against the board (rule 2).
    pub stop_parked: u64,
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
        self.stale_reads += other.stale_reads;
        self.alias_over_reads_groups += other.alias_over_reads_groups;
        self.alias_over_reads_rehashes += other.alias_over_reads_rehashes;
        self.alias_over_reads_members += other.alias_over_reads_members;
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
        self.bracket_commits += other.bracket_commits;
        self.reserve_refused += other.reserve_refused;
        #[cfg(inf_canary_admit_tax)]
        {
            self.admit_taxed += other.admit_taxed;
        }
        self.reserve_skipped += other.reserve_skipped;
        self.kept_struck += other.kept_struck;
        self.attach_defects += other.attach_defects;
        self.prune_counted += other.prune_counted;
        self.meter_refused += other.meter_refused;
        self.prospect_refused += other.prospect_refused;
        self.meter_removal_degraded += other.meter_removal_degraded;
        self.cell_restarts += other.cell_restarts;
        self.rebuild_requests += other.rebuild_requests;
        self.rebuild_attempts += other.rebuild_attempts;
        self.rebuild_request_refused += other.rebuild_request_refused;
        self.rebuild_request_overtaken += other.rebuild_request_overtaken;
        self.stop_parked += other.stop_parked;
    }

    #[cfg(feature = "doc")]
    fn note_walk(&mut self, groups: u32) {
        self.alias_walk_groups_max = self.alias_walk_groups_max.max(u64::from(groups));
    }

    /// A spent removal meter stopped a holder (ADR-0227 D15): counted on the
    /// live lane alone, since no `idx_meter_*` counter moves in a replay
    /// (D19). The plant: a replay's counts as a live one.
    #[cfg(feature = "doc")]
    fn note_removal_degraded(&mut self, replay: IndexReplay) {
        if replay == IndexReplay::Off || cfg!(inf_canary_tail_counts_live) {
            self.meter_removal_degraded += 1;
        }
    }

    #[cfg(feature = "doc")]
    fn note_skip(&mut self, skip: KeySkip) {
        match skip {
            KeySkip::Sparse => self.skipped_sparse += 1,
            KeySkip::Inexact => self.skipped_inexact += 1,
            KeySkip::NotANumber => self.skipped_nan += 1,
            KeySkip::TooLong => self.skipped_toolong += 1,
        }
    }
}

#[cfg(feature = "doc")]
mod attach;
#[cfg(feature = "doc")]
pub use attach::{AttachState, ParkedBy, Requeue, StopCause, WalkToken};
#[cfg(feature = "doc")]
pub(crate) use attach::{ServingIndex, StoreTurn, WalkBegin, WalkEnd};
#[cfg(feature = "doc")]
mod meter;
#[cfg(feature = "doc")]
pub use meter::MaintLimits;
#[cfg(feature = "doc")]
pub(crate) use meter::match_key;
#[cfg(feature = "doc")]
mod prune;
#[cfg(feature = "doc")]
mod verdict;
#[cfg(feature = "doc")]
pub(crate) use prune::programs_disjoint;
#[cfg(feature = "doc")]
pub use prune::{PathMutation, WriteClass};

#[cfg(feature = "doc")]
mod imp;

#[cfg(feature = "doc")]
pub(crate) use imp::{
    AdmitLane, AliasCtx, CellIndexes, DeathHook, IdxAdmit, InPlaceAdmit, InsertEnd,
};

/// Slim-build stub: no `doc`, no documents, no maintainable projections
/// (a slim build refuses index-bearing catalogs — ADR-0216 D11.5). The
/// inlined `false` folds every call site away, so slim binaries carry
/// zero added instructions (the S04 degenerate-case AC).
#[cfg(not(feature = "doc"))]
#[derive(Default)]
pub(crate) struct CellIndexes;

#[cfg(not(feature = "doc"))]
impl CellIndexes {
    // Unit-struct value, but constructed like the doc-lane type so the
    // one call site reads identically under both cfgs.
    #[inline]
    pub(crate) fn new(_cfg: &crate::store::StoreConfig) -> CellIndexes {
        CellIndexes
    }

    #[inline]
    pub(crate) fn memory(&self) -> crate::index_registry::IndexMemory {
        crate::index_registry::IndexMemory::default()
    }

    #[inline]
    pub(crate) fn scratch_bytes(&self) -> u64 {
        0
    }

    #[inline]
    pub(crate) fn counters_fold(&self) -> IdxCounters {
        IdxCounters::default()
    }

    #[inline]
    pub(crate) fn truncate_all(&mut self, _issuer: &mut crate::instance::InstanceIssuer) {}

    /// No index, so no rebuild is asked.
    #[inline]
    pub(crate) fn rebuild_any_asked(&self) -> bool {
        false
    }

    /// No index, so no request is stuck or waiting.
    #[inline]
    pub(crate) fn rebuild_gauges(&self) -> (u64, u64) {
        (0, 0)
    }
}

#[cfg(all(test, feature = "doc"))]
mod tests {
    use super::imp::SCRATCH_RETAINED_MAX;
    use crate::index_key::IndexKeyType;
    use crate::index_registry::IndexId;
    use crate::instance::InstanceIssuer;
    use crate::store::{CellStore, StoreConfig};
    use inf_doc::PathProgram;
    use inf_doc::path::compile;
    use inf_foundation::time::Nanos;

    const NOW: Nanos = Nanos(1_000_000_000);

    fn program(text: &str) -> PathProgram {
        compile(text.as_bytes()).expect("valid path")
    }

    /// Coverage is by **full key** on both membership paths (ADR-0227
    /// D4): a set past `WRITE_SET_LINEAR_MAX` is sorted by hash at open
    /// and binary-searched; a set within it is scanned. Every noted key
    /// is covered; a key whose hash is in the set while its bytes are not
    /// — a real alias, forced by the collision oracle — is hooked and
    /// counted, on both sides of the crossover.
    #[test]
    fn write_set_coverage_is_by_full_key_across_the_membership_crossover() {
        use super::WRITE_SET_LINEAR_MAX;
        use super::imp::DeathHook;
        use crate::index_key::IndexKeyType;
        use crate::index_registry::IndexId;
        use crate::store::StoreConfig;
        use crate::tiered::shadow::forced_collision_pair;
        let mut issuer = InstanceIssuer::new();
        let mut keyspace_store = crate::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        store.idx_mut().install(
            (IndexId(1), 1, IndexKeyType::I64),
            program("$.n").as_bytes(),
            false,
            &mut issuer,
            &Default::default(),
        );
        store.idx_mut().set_converged(IndexId(1));
        let (member, alias) = forced_collision_pair(7);
        assert_eq!(store.hash_key(&member), store.hash_key(&alias));
        for n in [1usize, WRITE_SET_LINEAR_MAX, WRITE_SET_LINEAR_MAX + 1, 4 * WRITE_SET_LINEAR_MAX]
        {
            let names: Vec<String> = (1..n).map(|i| format!("k{i}")).collect();
            let mut keys: Vec<&[u8]> = names.iter().map(|k| k.as_bytes()).collect();
            keys.push(&member);
            store.idx_bracket_enter().expect("the guard is free");
            let bracket = store.idx_bracket_begin(&keys, None).expect("headroom");
            assert!(store.idx.bracket_open());
            for key in &keys {
                let hash = store.hash_key(key);
                let hook = store.idx_mut().death_hook_wanted(hash, key);
                assert_eq!(hook, DeathHook::Covered, "noted key covered (n = {n})");
            }
            let before = store.idx.counters_fold().cover_alias;
            let hash = store.hash_key(&alias);
            let hook = store.idx_mut().death_hook_wanted(hash, &alias);
            assert_eq!(hook, DeathHook::All, "an alias of a noted key is hooked (n = {n})");
            assert_eq!(store.idx.counters_fold().cover_alias, before + 1);
            store.idx_bracket_commit(bracket);
            store.idx_bracket_exit();
            assert!(!store.idx.bracket_open(), "a bracket ends in its commit-half");
        }
    }

    /// ADR-0227 D10: a pathological wildcard
    /// document grows the bracket scratch to its match set; the store
    /// shrinks it back at bracket close and attributes what it keeps in
    /// `doc_scratch_bytes` — never an unbounded, invisible retention.
    #[test]
    fn bracket_scratch_is_bounded_in_retention_and_attributed() {
        use super::imp::SCRATCH_RETAINED_MAX;
        use crate::index_key::IndexKeyType;
        use crate::index_registry::IndexId;
        use crate::store::StoreConfig;
        use inf_foundation::time::Nanos;
        let mut issuer = InstanceIssuer::new();
        let mut keyspace_store = crate::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        store.idx_mut().install(
            (IndexId(1), 1, IndexKeyType::Utf8),
            program("$.tags[*]").as_bytes(),
            false,
            &mut issuer,
            &Default::default(),
        );
        store.idx_mut().set_converged(IndexId(1));
        let now = Nanos(1_000_000_000);
        let tags: Vec<String> = (0..20_000).map(|i| format!("\"t{i:05}\"")).collect();
        let json = format!(r#"{{"tags":[{}]}}"#, tags.join(","));
        let idoc = inf_doc::JsonParser::new().parse(json.as_bytes()).expect("valid doc");
        let key: &[u8] = b"doc:big";
        store.idx_bracket_enter().expect("the guard is free");
        let bracket = store.idx_bracket_begin(&[key], None).expect("headroom");
        store
            .json_set(
                key,
                &inf_doc::CanonicalDoc::validate(&idoc).expect("canonical fixture"),
                Default::default(),
                now,
            )
            .expect("set");
        store.idx_bracket_commit(bracket);
        store.idx_bracket_exit();
        assert_eq!(store.idx.tree(IndexId(1)).map(|t| t.len()), Some(20_000));
        let retained = store.idx.scratch_bytes();
        assert!(retained <= SCRATCH_RETAINED_MAX, "retained {retained} B of bracket scratch");
        assert_eq!(
            store.report().doc_scratch_bytes,
            store.docs.report().scratch_bytes + retained,
            "the index scratch is attributed in doc_scratch_bytes (L5)"
        );
    }

    /// ADR-0227 D10's write-set row bounds the table — descriptors plus
    /// the copied keys — at 64 KiB together. 512 absent 255-byte keys
    /// fit under each half's old cap and kept 77,824 B between them.
    #[test]
    fn write_set_table_retention_is_one_combined_bound() {
        use super::SCRATCH_RETAIN_BYTES;
        let mut issuer = InstanceIssuer::new();
        let mut keyspace_store = crate::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        store.idx_mut().install(
            (IndexId(1), 1, IndexKeyType::I64),
            program("$.n").as_bytes(),
            false,
            &mut issuer,
            &Default::default(),
        );
        store.idx_mut().set_converged(IndexId(1));
        let names: Vec<Vec<u8>> = (0..512u32).map(|i| format!("{i:0>255}").into_bytes()).collect();
        let keys: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
        store.idx_bracket_enter().expect("the guard is free");
        let bracket = store.idx_bracket_begin(&keys, None).expect("headroom");
        assert!(
            store.idx.write_set_retained() > SCRATCH_RETAIN_BYTES,
            "the bracket reached past it"
        );
        for key in &keys {
            assert!(!store.del(key, NOW), "absent");
        }
        store.idx_bracket_commit(bracket);
        store.idx_bracket_exit();
        let kept = store.idx.write_set_retained();
        assert!(kept <= SCRATCH_RETAIN_BYTES, "write-set table retained {kept} B");
        assert_retained_within_bound(&store, "after a wide DEL");
        // A set inside the bound keeps its capacity: no realloc per bracket.
        store.idx_bracket_enter().expect("the guard is free");
        let bracket = store.idx_bracket_begin(&keys[..128], None).expect("headroom");
        store.idx_bracket_commit(bracket);
        store.idx_bracket_exit();
        let warm = store.idx.write_set_retained();
        store.idx_bracket_enter().expect("the guard is free");
        let bracket = store.idx_bracket_begin(&keys[..128], None).expect("headroom");
        store.idx_bracket_commit(bracket);
        store.idx_bracket_exit();
        assert_eq!(store.idx.write_set_retained(), warm);
    }

    const TAGS: IndexId = IndexId(1);
    const BIG: &[u8] = b"doc:big";

    /// A store with a `utf8` wildcard index and one 20,000-tag document
    /// — ≈ 0.5 MiB of scratch for whoever evaluates it, eight times the
    /// retention bound. `indexed`: through a bracket (the tree holds it)
    /// or seeded bare (a pre-declaration document, backfill's input).
    fn big_doc_store(indexed: bool) -> crate::Keyspace {
        let mut issuer = InstanceIssuer::new();
        let mut keyspace_store = crate::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let install = |store: &mut crate::StoreMut<'_>, issuer: &mut InstanceIssuer| {
            let tags = program("$.tags[*]");
            let trees = Default::default();
            store.idx_mut().install(
                (TAGS, 1, IndexKeyType::Utf8),
                tags.as_bytes(),
                false,
                issuer,
                &trees,
            );
        };
        // An indexed store takes a document write only in a bracket; a bare
        // seed is a document written before the declaration.
        if indexed {
            install(&mut store, &mut issuer);
            store.idx_mut().set_converged(TAGS);
        }
        let tags: Vec<String> = (0..20_000).map(|i| format!("\"t{i:05}\"")).collect();
        let json = format!(r#"{{"tags":[{}]}}"#, tags.join(","));
        let idoc = inf_doc::JsonParser::new().parse(json.as_bytes()).expect("valid doc");
        let bracket = indexed.then(|| {
            store.idx_bracket_enter().expect("the guard is free");
            store.idx_bracket_begin(&[BIG], None).expect("headroom")
        });
        store
            .json_set(
                BIG,
                &inf_doc::CanonicalDoc::validate(&idoc).expect("canonical fixture"),
                Default::default(),
                NOW,
            )
            .expect("set");
        if let Some(bracket) = bracket {
            store.idx_bracket_commit(bracket);
            store.idx_bracket_exit();
        } else {
            install(&mut store, &mut issuer);
        }
        keyspace_store
    }

    /// One slice of the walk `token` with no budget but the units'.
    fn walk_whole(store: &mut crate::StoreMut<'_>, token: crate::index_maint::WalkToken) {
        let unbounded = crate::BackfillBudget { max_docs: u32::MAX, max_steps: u32::MAX };
        let mut left = crate::index_backfill::TickLeft::new(unbounded);
        store.idx_backfill_slice(token, &mut Default::default(), &mut left, NOW);
    }

    fn assert_retained_within_bound(store: &CellStore, what: &str) {
        let retained = store.idx.scratch_bytes();
        assert!(retained <= SCRATCH_RETAINED_MAX, "{what}: retained {retained} B of scratch");
    }

    /// ADR-0227 D10 on the death side: the hook and the backfill insert
    /// release their buffers on **every** exit. Shrinking a buffer that
    /// still holds the document's keys is a no-op — a vector never
    /// shrinks below its length — so one large death pinned its whole
    /// scratch until the next one.
    #[test]
    fn death_scratch_is_released_after_a_large_death_and_a_large_backfill() {
        let mut keyspace = big_doc_store(true);
        let mut store = keyspace.db_mut(0);
        assert!(store.del(BIG, NOW), "an unbracketed death runs the hook");
        assert_eq!(store.idx.tree(TAGS).map(|t| t.len()), Some(0));
        assert_retained_within_bound(&store, "death hook");

        let mut keyspace = big_doc_store(false);
        let mut store = keyspace.db_mut(0);
        let crate::index_maint::WalkBegin::Began(token) = store.idx_mut().begin_walk(TAGS) else {
            panic!("queued")
        };
        walk_whole(&mut store, token);
        assert_eq!(store.idx.tree(TAGS).map(|t| t.len()), Some(20_000));
        assert_retained_within_bound(&store, "backfill");
    }

    /// The same bound on the exits that refuse: a planted scratch
    /// refusal at the first, the middle and the **last** growth site of
    /// the evaluation — the last fails with nearly all of the document's
    /// keys buffered — and the planted backfill trip, which fails after
    /// every one of them is.
    #[test]
    fn death_scratch_is_released_when_the_evaluation_is_refused() {
        use inf_foundation::fault::{self, FaultSpec};
        let evaluate = |store: &mut crate::StoreMut<'_>, backfill: bool| {
            if backfill {
                let crate::index_maint::WalkBegin::Began(token) = store.idx_mut().begin_walk(TAGS)
                else {
                    panic!("queued")
                };
                walk_whole(store, token);
            } else {
                assert!(store.del(BIG, NOW), "an unbracketed death runs the hook");
            }
        };
        for backfill in [false, true] {
            // Count the growth sites with a plant that never fires.
            let mut keyspace = big_doc_store(!backfill);
            let mut store = keyspace.db_mut(0);
            fault::arm(crate::fault::IDX_SCRATCH_REFUSE, FaultSpec::Nth(u64::MAX));
            evaluate(&mut store, backfill);
            let sites = fault::occurrences(crate::fault::IDX_SCRATCH_REFUSE);
            fault::disarm_all();
            assert!(sites >= 20, "≈ 0.5 MiB grown by doubling: {sites} sites");
            for nth in [1, sites / 2, sites] {
                let mut keyspace = big_doc_store(!backfill);
                let mut store = keyspace.db_mut(0);
                fault::arm(crate::fault::IDX_SCRATCH_REFUSE, FaultSpec::Nth(nth));
                evaluate(&mut store, backfill);
                let fired = fault::fired(crate::fault::IDX_SCRATCH_REFUSE);
                fault::disarm_all();
                assert_eq!(fired, 1, "site {nth} of {sites}");
                assert_eq!(store.idx.is_vetoed(TAGS), Some(true), "a death cannot refuse");
                assert_retained_within_bound(&store, "refused evaluation");
            }
        }
        let mut keyspace = big_doc_store(false);
        let mut store = keyspace.db_mut(0);
        fault::arm(crate::fault::IDX_BACKFILL_TRIP, FaultSpec::Always);
        evaluate(&mut store, true);
        fault::disarm_all();
        assert_eq!(store.idx.is_vetoed(TAGS), Some(true), "the plant is live");
        assert_retained_within_bound(&store, "backfill trip");
    }

    /// A death hook inside an open bracket (the gate's eviction) closes
    /// the death side **only**: the bracket's `new`-side reservation is
    /// capacity the commit-half owns (ADR-0227 D10). Shrinking it there
    /// made a key that reaches no funnel grow scratch after the pre-half
    /// — here refused, so the index would degrade.
    #[test]
    fn a_death_inside_an_open_bracket_leaves_the_brackets_reservation() {
        use inf_foundation::fault::{self, FaultSpec};
        let mut keyspace = big_doc_store(true);
        let mut store = keyspace.db_mut(0);
        let victim: &[u8] = b"doc:victim";
        let idoc = inf_doc::JsonParser::new().parse(br#"{"tags":["v"]}"#).expect("valid doc");
        store.idx_bracket_enter().expect("the guard is free");
        let bracket = store.idx_bracket_begin(&[victim], None).expect("headroom");
        store
            .json_set(
                victim,
                &inf_doc::CanonicalDoc::validate(&idoc).expect("canonical fixture"),
                Default::default(),
                NOW,
            )
            .expect("set");
        store.idx_bracket_commit(bracket);
        store.idx_bracket_exit();

        store.idx_bracket_enter().expect("the guard is free");
        let bracket =
            store.idx_bracket_begin(&[BIG], None).expect("the pre-half reserves |old| for `new`");
        let hash = store.hash_key(victim);
        let (addr, len) = store.resolve(victim, NOW).expect("the victim is live");
        let _ = store.evict_record(hash, addr, len);
        fault::arm(crate::fault::IDX_SCRATCH_REFUSE, FaultSpec::Always);
        store.idx_bracket_commit(bracket);
        store.idx_bracket_exit();
        let fired = fault::fired(crate::fault::IDX_SCRATCH_REFUSE);
        fault::disarm_all();
        assert_eq!(fired, 0, "the commit-half re-evaluated into scratch it already owned");
        assert_eq!(store.idx.is_vetoed(TAGS), Some(false));
        assert_eq!(store.idx.tree(TAGS).map(|t| t.len()), Some(20_000), "the victim's key left");
        assert_retained_within_bound(&store, "bracket close");
    }

    /// A tree whose heap can name no chunk more refuses an admit's need as a
    /// limit, not as memory (ADR-0227 D14): `ReserveIds`, which no retry
    /// passes until the index shrinks or is rebuilt. The document and both
    /// trees' chunks are as before. The control: a write whose inserts reach
    /// only the other tree is admitted.
    #[test]
    fn a_heap_that_can_name_no_chunk_refuses_the_need_as_a_limit() {
        use super::IdxMaintRefusal;
        use crate::store::OpError;
        let (number, text) = (IndexId(1), IndexId(2));
        let mut issuer = InstanceIssuer::new();
        let mut keyspace_store = crate::Keyspace::new(
            StoreConfig::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let trees = Default::default();
        let (v, s) = (program("$.v"), program("$.s"));
        store.idx_mut().install(
            (number, 1, IndexKeyType::I64),
            v.as_bytes(),
            false,
            &mut issuer,
            &trees,
        );
        store.idx_mut().set_converged(number);
        store.idx_mut().install(
            (text, 2, IndexKeyType::Utf8),
            s.as_bytes(),
            false,
            &mut issuer,
            &trees,
        );
        store.idx_mut().set_converged(text);
        store.idx_mut().tree_mut(text).expect("attached").plant_heap_full();
        let memory =
            |store: &CellStore| [number, text].map(|id| store.idx.tree(id).map(|t| t.memory()));
        let before = memory(&store);
        let set = |store: &mut crate::StoreMut<'_>, key: &[u8], json: &[u8]| {
            let idoc = inf_doc::JsonParser::new().parse(json).expect("valid doc");
            let doc = inf_doc::CanonicalDoc::validate(&idoc).expect("canonical fixture");
            store.idx_bracket_enter().expect("the guard is free");
            let bracket = store.idx_bracket_begin(&[key], None).expect("the pre-half admits");
            let written = store.json_set(key, &doc, Default::default(), NOW).map(drop);
            store.idx_bracket_commit(bracket);
            store.idx_bracket_exit();
            written
        };
        let refused = set(&mut store, b"k", br#"{"v":7,"s":"a string past a node's bytes"}"#);
        assert_eq!(refused, Err(OpError::IndexMaintenance(IdxMaintRefusal::ReserveIds)));
        // The other tree's two pools keep the room of their table's first
        // growth, and a second refusal adds none.
        let table = u64::from(crate::limits::TABLE_HEADERS_MIN) * size_of::<Vec<u8>>() as u64;
        let [Some(empty), Some(full)] = before else { panic!("both trees are attached") };
        let left = [
            Some(crate::OrderedMapMemory { leaf_bytes: table, internal_bytes: table, ..empty }),
            Some(full),
        ];
        assert_eq!(memory(&store), left, "what the admit took is back");
        let refused = set(&mut store, b"k", br#"{"v":7,"s":"a string past a node's bytes"}"#);
        assert_eq!(refused, Err(OpError::IndexMaintenance(IdxMaintRefusal::ReserveIds)));
        assert_eq!(memory(&store), left, "a second refusal adds nothing");
        assert!(store.json_get(b"k", NOW).expect("no type error").is_none());
        let admitted = set(&mut store, b"n", br#"{"v":8}"#);
        assert_eq!(admitted, Ok(()), "the control: no insert reaches the full heap");
        assert_eq!(store.idx.tree(number).map(|t| t.len()), Some(1));
        assert_eq!(store.idx.is_vetoed(text), Some(false), "a refusal degrades nothing");
    }
}
