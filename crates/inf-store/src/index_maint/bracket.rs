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
    /// rebuild runs by itself: its walk, its restart owed, or its rebuild
    /// asked or in flight, which the cell's own program runs. Retrying
    /// succeeds once the walk ends on this cell (ADR-0139 A1.4's fifth row).
    RebuildWindowWalking,
    /// The same, where the rebuild cannot run by itself: its walk is parked
    /// by a degrade or a mark, or its rebuild is stuck on a spent generation
    /// counter. Retrying cannot succeed until an operator's `REBUILD` or
    /// `DROP` (A1.4's sixth row).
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
    /// generation) is asked for, every cell re-walking. No program runs it
    /// yet: the cell's MAINTAIN starts one when its slot is free and its
    /// retry delay over.
    Asked,
    /// The cell's own program runs this request, under the `idx-rebuild`
    /// task's one slot: written only with that slot's permit granted, and
    /// left by the program's end or by what clears every request.
    InFlight,
    /// The program found the node's generation counter spent: no retry
    /// clears it, so no program follows until an operator's `DROP`.
    Stuck,
    /// The loss parked this cell's walk of an index whose replica is not
    /// `Ready`: the cell's next tick requeues it at its generation, its walk
    /// waiting for its turn (ADR-0216 D5; ADR-0227 D21 rules 8, 9).
    Restart,
}

/// The request a cell's MAINTAIN started its own program for: owned
/// identities, which the program holds across its suspensions and rechecks
/// the request by (ADR-0216 D6).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RebuildStart {
    /// The index's namespace.
    pub ns: crate::NsId,
    /// The index.
    pub id: crate::IndexId,
    /// The generation the program was started for.
    pub generation: u64,
}

/// A cell's own program's end that writes its request: an apply clears the
/// request itself, and an overtaken program writes nothing.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RebuildUnapplied {
    /// A validate leg or the writer refused: the request is asked again.
    Refused,
    /// The node's generation counter is spent: the request is stuck.
    Spent,
    /// The request moved before the delta was sent: nothing to write.
    Overtaken,
}

/// Where the cell's own program rechecks its request (ADR-0216 D6): under
/// the node's DDL ticket, before it reserves a generation, and at the send,
/// after its validate fan answered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RebuildRecheck {
    /// The ticket is taken.
    Ticket,
    /// The validate fan answered; the delta is not sent yet.
    Send,
}

/// The phase of a store's indexes in a boot (ADR-0250 D6), one value a
/// store. An op's found and fresh checks read the tree's state and not this:
/// they are armed over a converged tree alone, and no boot replays over one.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum IndexReplay {
    /// No replay: a record applied opens no bracket, and a command's is its own.
    #[default]
    Off,
    /// Before the checkpoint's footer: no tree is a holder yet, so a record
    /// opens no bracket.
    Images,
    /// The log's tail over a loaded tree: a record is bracketed, a removal
    /// may miss and an insert may find its pair.
    Tail,
}

#[cfg(feature = "doc")]
impl IndexReplay {
    /// Whether a replayed record maintains the trees.
    pub(crate) fn brackets(self) -> bool {
        match self {
            IndexReplay::Tail => true,
            IndexReplay::Off | IndexReplay::Images => false,
        }
    }

    /// Whether the death hook notes the ref of a document its bracket does
    /// not cover (ADR-0250 D9).
    pub(crate) fn notes(self) -> bool {
        match self {
            // The plants: a death in the phase is noted by nobody.
            IndexReplay::Images => !cfg!(inf_canary_reconcile_death_unnoted),
            IndexReplay::Tail => !cfg!(inf_canary_reconcile_tail_unnoted),
            IndexReplay::Off => false,
        }
    }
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
