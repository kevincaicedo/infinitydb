//! The bracket's token and what it answers (ADR-0139 A1.1, ADR-0072 D7.1):
//! the refusal a begin or an admit returns, the rebuild a lost bracket asks
//! and the strictness a pass runs under.

/// Why the bracket refused the command, before any effect of it (ADR-0072
/// D7.1: nothing changed). The store returns the cause; the server maps it
/// to its refusal class and renders the reply (ADR-0172 D2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IdxMaintRefusal {
    /// The allocator refused what an admit's trees must own (a chunk, a page
    /// on its path, the heap's heads) or the bracket's scratch
    /// (`idx_reserve_refuse`, `idx_backing_refuse`, `idx_scratch_refuse`).
    /// Retryable: memory can come back (ADR-0139 A1.4).
    ReserveMemory,
    /// A tree's node ids, or its heap's chunks, cannot hold the need: no
    /// retry succeeds until the index is rebuilt or shrinks (A1.4;
    /// `idx_heap_full`).
    ReserveIds,
    /// The pre-image's evaluation, or at the admit the post-image's or its
    /// bound, overflowed the entry, match or key-bytes caps.
    EntryFlood,
    /// The write set names more keys than `WRITE_SET_KEYS_MAX`: no retry
    /// succeeds. A request's argv caps keep every client's write within it.
    WriteSetKeys,
    /// A begin while the cell's guard is held: one bracket a cell at a
    /// time (ADR-0139 A1.1). A defect of the plane, never of the input.
    NoBracket,
    /// The bracket meets an index a lost bracket closed, and that index's
    /// rebuild walks by itself: retrying succeeds once the walk ends on this
    /// cell (ADR-0139 A1.4's fifth row).
    RebuildWindowWalking,
    /// The same, where the rebuild cannot walk by itself: its walk is parked,
    /// or its rebuild is asked with no program yet to run it. Retrying cannot
    /// succeed until a rebuild runs (A1.4's sixth row).
    RebuildWindowStopped,
}

/// The rebuild a lost bracket asks for one index on this cell (ADR-0139
/// A1.1 step 3; ADR-0216 D6). Apart from the window: the rebuild's apply
/// clears the request, and the end of the walk it starts clears the window.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RebuildRequest {
    /// Nothing is asked.
    None,
    /// A loss closed the index here; whether it asks is the catalog's to
    /// say, which the keyspace reads at the same guard's exit.
    Owed,
    /// The replica read `Ready` at the loss, or a degrade vetoed the
    /// converged tree (ADR-0216 D6): the node-wide `Rebuild` delta (a new
    /// generation) is asked for, every cell re-walking.
    Asked,
    /// The loss parked this cell's walk of an index whose replica is not
    /// `Ready`: the cell's next tick requeues it at its generation, its walk
    /// waiting for its turn (ADR-0216 D5; ADR-0227 D21 rules 8, 9).
    Restart,
}

/// Assertion strictness for one maintenance pass (ADR-0072 D5: op
/// semantics are identical — only the found/fresh debug checks differ).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MaintMode {
    /// Live path and rebuild-from-scratch.
    Strict,
    /// S06 sidecar tail-replay: remove-may-miss / insert-may-exist.
    CatchUp,
}

/// One begun index bracket (ADR-0139 A1.1): `idx_bracket_begin` returns it
/// and only `idx_bracket_commit` takes it, so the write set is noted and
/// hashed once, at the begin. Neither `Copy` nor `Clone`. Rust makes it
/// affine, not linear: a token dropped on some branch compiles, so a
/// bracket's span is also held by the cell's guard, whose exit finds a mark
/// that no commit cleared. A drop without its commit is a debug assertion.
#[cfg(feature = "doc")]
#[must_use = "a bracket ends only in its commit"]
#[derive(Debug)]
pub struct IndexBracket {
    /// The begin set its store's open mark: the store had a live index.
    opened: bool,
}

#[cfg(feature = "doc")]
impl IndexBracket {
    /// The token of a begin that set its store's open mark.
    pub(super) fn opened() -> IndexBracket {
        IndexBracket { opened: true }
    }

    /// The token of a begin on a store with no live index: no mark set.
    pub(crate) fn unopened() -> IndexBracket {
        IndexBracket { opened: false }
    }

    /// Ends the token's life at its commit: the commit is the bracket's end.
    pub(crate) fn into_opened(self) -> bool {
        let opened = self.opened;
        core::mem::forget(self);
        opened
    }
}

#[cfg(feature = "doc")]
impl Drop for IndexBracket {
    fn drop(&mut self) {
        // A token lost while a panic unwinds is the panic's to report.
        debug_assert!(
            std::thread::panicking(),
            "an index bracket's token was dropped without its commit"
        );
    }
}
